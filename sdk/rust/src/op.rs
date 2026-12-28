use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::Value;

tokio::task_local! {
    pub(crate) static OP: Arc<Op>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Record,
    Replay,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Ticks {
    clock: VecDeque<f64>,
    rand: VecDeque<f64>,
    uuid: VecDeque<String>,
    env: BTreeMap<String, Option<String>>,
    #[serde(skip_serializing_if = "VecDeque::is_empty")]
    pub auth: VecDeque<Value>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub values: BTreeMap<String, VecDeque<Value>>,
}

#[derive(Default)]
pub(crate) struct State {
    pub seen: Ticks,
    play: Option<Ticks>,
    last_clock: Option<f64>,
    rng: u64,
    pub reason: Option<String>,
    /// Set in replay when the app read a value that was not recorded.
    pub unrecorded: Option<String>,
}

pub(crate) struct Op {
    pub id: String,
    pub trace: String,
    state: Mutex<State>,
}

impl Op {
    pub fn new(id: String, trace: String, play: Option<Ticks>) -> Self {
        // FNV-1a of the op ID: the fallbacks for an exhausted list repeat on every replay.
        let rng = id.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        });
        Self { id, trace, state: Mutex::new(State { play, rng, ..State::default() }) }
    }

    pub fn with<T>(f: impl FnOnce(&Self) -> T) -> Option<T> {
        OP.try_with(|op| f(op)).ok()
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl State {
    pub fn replay_auth(&mut self) -> Option<Value> {
        self.play.as_mut().map(|play| play.auth.pop_front().unwrap_or_default())
    }

    pub fn is_replay(&self) -> bool {
        self.play.is_some()
    }

    /// The next recorded value of `name` in replay, if one is left.
    pub fn next_value(&mut self, name: &str) -> Option<Value> {
        self.play.as_mut()?.values.get_mut(name)?.pop_front()
    }

    pub fn clock(&mut self, real: impl Fn() -> f64) -> f64 {
        let Some(play) = &mut self.play else { return record(&mut self.seen.clock, real()) };
        // A spent clock holds its last value. One never recorded reads the real clock.
        let value = play.clock.pop_front().or(self.last_clock).unwrap_or_else(real);
        self.last_clock = Some(value);
        value
    }

    pub fn rand(&mut self, real: impl Fn() -> f64) -> f64 {
        let Some(play) = &mut self.play else { return record(&mut self.seen.rand, real()) };
        play.rand.pop_front().unwrap_or_else(|| unit_f64(next(&mut self.rng)))
    }

    pub fn uuid(&mut self, real: impl Fn() -> String) -> String {
        let Some(play) = &mut self.play else { return record(&mut self.seen.uuid, real()) };
        play.uuid.pop_front().unwrap_or_else(|| {
            let (hi, lo) = (next(&mut self.rng), next(&mut self.rng));
            format_uuid((u128::from(hi) << 64 | u128::from(lo)).to_be_bytes())
        })
    }

    pub fn env(&mut self, name: &str, real: impl FnOnce() -> Option<String>) -> Option<String> {
        match &self.play {
            Some(play) if play.env.contains_key(name) => play.env[name].clone(),
            Some(_) => real(),
            None => {
                let value = real();
                self.seen.env.insert(name.to_owned(), value.clone());
                value
            }
        }
    }
}

fn record<T: Clone>(list: &mut VecDeque<T>, value: T) -> T {
    list.push_back(value.clone());
    value
}

fn next(rng: &mut u64) -> u64 {
    *rng = rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *rng;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

pub(crate) fn os_bytes<const N: usize>() -> Option<[u8; N]> {
    let mut buf = [0_u8; N];
    getrandom::fill(&mut buf).ok()?;
    Some(buf)
}

/// A new op ID (16 hex characters) or trace ID (32) from the OS random source.
pub(crate) fn new_id(len: usize) -> Option<String> {
    os_bytes().map(|b| format!("{:032x}", u128::from_be_bytes(b))[..len].to_owned())
}

/// An op or trace ID from outside: 1 to 64 characters of `[A-Za-z0-9_-]`.
pub(crate) fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}

/// Fills the mantissa of a float in `[1, 2)`, which gives `[0, 1)` without a lossy cast.
fn unit_f64(bits: u64) -> f64 {
    f64::from_bits(0x3ff0_0000_0000_0000 | (bits >> 12)) - 1.0
}

pub(crate) fn real_f64() -> f64 {
    unit_f64(u64::from_le_bytes(os_bytes().unwrap_or_default()))
}

pub(crate) fn real_uuid() -> String {
    format_uuid(os_bytes().unwrap_or_default())
}

fn format_uuid(mut b: [u8; 16]) -> String {
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = format!("{:032x}", u128::from_be_bytes(b));
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}
