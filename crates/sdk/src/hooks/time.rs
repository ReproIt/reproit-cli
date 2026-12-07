//! Clock and timers. Replaces `SystemTime::now`, `Instant::now`,
//! `chrono::Utc::now`, and `tokio::time::{sleep, timeout, interval}`.
//!
//! In replay the clock returns the recorded time and timers fire at once, in
//! the order they fired when recorded.

use std::future::Future;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reproit_engine::timers::VirtualTimers;
use reproit_record::Call;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::mode::{self, HookError};

/// The wall clock.
pub fn now() -> SystemTime {
    let call = || Call::Clock {
        source: "wall".into(),
    };
    if mode::outside_operation_in_replay() {
        return SystemTime::now();
    }
    let live = || Ok(json!(nanos_since(SystemTime::now(), UNIX_EPOCH)));
    match mode::effect_sync(call, live) {
        Ok(value) => UNIX_EPOCH + Duration::from_nanos(as_u64(&value)),
        Err(error) => fatal(&error),
    }
}

/// The wall clock as a `chrono` UTC time.
pub fn utc() -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::<chrono::Utc>::from(now())
}

/// A monotonic instant. Use it instead of `std::time::Instant`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Instant {
    nanos: u64,
}

static ANCHOR: LazyLock<std::time::Instant> = LazyLock::new(std::time::Instant::now);

impl Instant {
    pub fn now() -> Instant {
        let live_nanos = || {
            let elapsed = ANCHOR.elapsed().as_nanos();
            u64::try_from(elapsed).unwrap_or(u64::MAX)
        };
        if mode::outside_operation_in_replay() {
            return Instant {
                nanos: live_nanos(),
            };
        }
        let call = || Call::Clock {
            source: "monotonic".into(),
        };
        match mode::effect_sync(call, || Ok(json!(live_nanos()))) {
            Ok(value) => Instant {
                nanos: as_u64(&value),
            },
            Err(error) => fatal(&error),
        }
    }

    pub fn duration_since(&self, earlier: Instant) -> Duration {
        Duration::from_nanos(self.nanos.saturating_sub(earlier.nanos))
    }

    pub fn elapsed(&self) -> Duration {
        Instant::now().duration_since(*self)
    }
}

/// Waits for `duration`. In replay it returns at once.
pub async fn sleep(duration: Duration) {
    let call = || timer_call(duration);
    if mode::outside_operation_in_replay() {
        tokio::time::sleep(duration).await;
        return;
    }
    if let Some(found) = mode::replay_lookup(&call()) {
        match found {
            // A sleep that never ended when recorded (its future was dropped)
            // does not end in replay either.
            // A sleep pending at the crash never ends either (decision 240).
            Ok(None) => std::future::pending().await,
            Ok(Some((_, value))) if value["fired"] == json!(false) => std::future::pending().await,
            Ok(Some((position, _))) => fire_in_order(position).await,
            Err(error) => fatal(&error),
        }
        return;
    }
    let live = || async {
        tokio::time::sleep(duration).await;
        Ok(json!({ "fired": true }))
    };
    if let Err(error) = mode::effect(call, live).await {
        fatal(&error);
    }
}

/// The deadline passed before the future completed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("deadline has elapsed")]
pub struct Elapsed;

/// Runs `future` with a deadline. In replay the recorded result decides:
/// when the deadline passed in record mode, the future does not run.
pub async fn timeout<F: Future>(duration: Duration, future: F) -> Result<F::Output, Elapsed> {
    let call = || timer_call(duration);
    if !mode::outside_operation_in_replay()
        && let Some(found) = mode::replay_lookup(&call())
    {
        return match found {
            Ok(Some((_, result))) if result["elapsed"] == json!(true) => Err(Elapsed),
            // Pending at the crash (decision 240): the future decides, as it waited.
            Ok(_) => Ok(future.await),
            Err(error) => fatal(&error),
        };
    }
    let mut output = None;
    let live = || async {
        match tokio::time::timeout(duration, future).await {
            Ok(value) => {
                output = Some(value);
                Ok(json!({ "elapsed": false }))
            }
            Err(_) => Ok(json!({ "elapsed": true })),
        }
    };
    match mode::effect(call, live).await {
        Ok(_) => output.ok_or(Elapsed),
        Err(error) => fatal(&error),
    }
}

/// A timer that ticks every `period`.
pub struct Interval {
    period: Duration,
    first: bool,
}

pub fn interval(period: Duration) -> Interval {
    Interval {
        period,
        first: true,
    }
}

impl Interval {
    /// The first tick completes at once, like `tokio::time::interval`.
    pub async fn tick(&mut self) {
        if std::mem::take(&mut self.first) {
            return;
        }
        sleep(self.period).await;
    }
}

static PENDING: LazyLock<Mutex<VirtualTimers<oneshot::Sender<()>>>> =
    LazyLock::new(|| Mutex::new(VirtualTimers::default()));

/// Timers that are pending together fire in recorded order: each one waits
/// one scheduler turn, so the others can join, then all are released.
async fn fire_in_order(position: u32) {
    let Some(context) = mode::current() else {
        return;
    };
    let (sender, receiver) = oneshot::channel();
    if let Ok(mut pending) = PENDING.lock() {
        pending.push(context.id.clone(), position, sender);
    }
    tokio::task::yield_now().await;
    if let Ok(mut pending) = PENDING.lock() {
        while let Some(timer) = pending.pop_next() {
            let _ = timer.send(());
        }
    }
    let _ = receiver.await;
}

fn nanos_since(time: SystemTime, earlier: SystemTime) -> u64 {
    time.duration_since(earlier).map_or(0, |elapsed| {
        u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
    })
}

fn timer_call(duration: Duration) -> Call {
    let delay_ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
    Call::Timer { delay_ms }
}

fn as_u64(value: &Value) -> u64 {
    value.as_u64().unwrap_or_default()
}

fn fatal(error: &HookError) -> ! {
    match error {
        HookError::Diverged(reason) => mode::diverged(reason),
        HookError::Failed(value) => mode::diverged(&format!("clock or timer failed: {value}")),
    }
}
