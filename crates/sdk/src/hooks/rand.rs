//! Randomness. Replaces `rand::thread_rng`, `OsRng`, `getrandom`, and
//! `Uuid::new_v4`. In replay each call returns the recorded bytes.

use reproit_record::Call;
use serde_json::json;

use crate::mode::{self, HookError};

/// Fills `dest` with random bytes.
pub fn fill(dest: &mut [u8]) {
    draw(dest, "reproit::rand::fill");
}

/// `api` names the caller, so `keep` can say which random value a check needs.
fn draw(dest: &mut [u8], api: &str) {
    if mode::outside_operation_in_replay() {
        live_fill(dest);
        return;
    }
    let call = || Call::Random {
        bytes: u32::try_from(dest.len()).unwrap_or(u32::MAX),
        api: Some(api.to_owned()),
    };
    let live = || {
        let mut bytes = vec![0_u8; dest.len()];
        live_fill(&mut bytes);
        Ok(json!(hex::encode(bytes)))
    };
    let decoded = match mode::effect_sync(call, live) {
        Ok(value) => hex::decode(value.as_str().unwrap_or_default()).ok(),
        Err(HookError::Diverged(reason)) => mode::diverged(&reason),
        Err(HookError::Failed(value)) => mode::diverged(&format!("random failed: {value}")),
    };
    match decoded {
        Some(bytes) if bytes.len() == dest.len() => dest.copy_from_slice(&bytes),
        _ => mode::diverged("random: the recorded length differs"),
    }
}

/// A random `u64`.
pub fn u64() -> u64 {
    let mut bytes = [0_u8; 8];
    draw(&mut bytes, "reproit::rand::u64");
    u64::from_le_bytes(bytes)
}

/// A random version 4 UUID.
pub fn new_v4() -> uuid::Uuid {
    let mut bytes = [0_u8; 16];
    draw(&mut bytes, "reproit::uuid::new_v4");
    uuid::Builder::from_random_bytes(bytes).into_uuid()
}

fn live_fill(dest: &mut [u8]) {
    // The OS source is the same one `OsRng` uses. It fails only when the OS
    // has no randomness, and then nothing else can work either.
    getrandom::fill(dest).expect("the OS random source failed");
}
