//! Environment. Replaces `std::env::var`.
//!
//! Record mode returns the real value, and the capture stores its mask. Replay
//! returns the mask, so an unhooked call never has a real host, password, or
//! token.

use std::env::VarError;

use reproit_record::Call;
use serde_json::json;

use crate::mode::{self, HookError};

pub fn var(name: &str) -> Result<String, VarError> {
    let call = || Call::Env { name: name.into() };
    let live = || match std::env::var(name) {
        Ok(value) => Ok(json!({ "value": value })),
        Err(VarError::NotPresent) => Err(json!("not_present")),
        Err(VarError::NotUnicode(_)) => Err(json!("not_unicode")),
    };
    match mode::effect_sync(call, live) {
        Ok(value) => Ok(value["value"].as_str().unwrap_or_default().to_owned()),
        Err(HookError::Failed(_)) => Err(VarError::NotPresent),
        Err(HookError::Diverged(reason)) => mode::diverged(&reason),
    }
}
