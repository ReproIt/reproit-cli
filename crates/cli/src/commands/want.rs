//! `reproit want <request-id>`: asks the running instances for a past
//! request that no rule flagged, by the request ID the app logs. It writes
//! `wanted/<request-id>.json` to the sink and waits, at most 2 minutes, for
//! an instance whose journal still holds the request to upload it (see
//! `reproit_engine::wanted`). Then it deletes the entry.

use std::process::ExitCode;
use std::time::{Duration, Instant};

use reproit_engine::sink::Store;
use reproit_engine::wanted::{self, Entry};
use reproit_record::CaptureId;
use reproit_record::limits::{WANT_WAIT, WANT_WAIT_MIN};
use serde::Serialize;

use crate::commands::{print, prune};
use crate::config::Project;
use crate::error::CliError;

/// The end of `reproit want --help`.
pub const EXIT_CODES: &str = "Exit codes: 0 when an instance uploaded the request and the \
capture is in the sink. 1 when no instance uploaded it before the wait ended: the request left \
the journal of every running instance, or its instance stopped. 2 on an error, such as a \
request ID or a --wait value that is not valid, or a sink that cannot be read. A script can \
use the capture only after exit code 0.";

/// How often `want` reads the entry while it waits.
const POLL: Duration = Duration::from_millis(500);

#[derive(clap::Args, Debug, serde::Deserialize)]
pub struct Args {
    /// The request ID header value of the request.
    pub request_id: String,
    /// Seconds to wait for an instance, 10 to 120.
    #[arg(long, default_value_t = WANT_WAIT.as_secs())]
    #[serde(default = "wait_default")]
    pub wait: u64,
}

fn wait_default() -> u64 {
    WANT_WAIT.as_secs()
}

#[derive(Debug, Serialize)]
pub struct Answer {
    pub request_id: String,
    /// The capture, or none when no instance had the request.
    pub capture: Option<CaptureId>,
    pub waited_ms: u64,
}

pub fn run(args: &Args, json: bool) -> Result<ExitCode, CliError> {
    let answer = want(&Project::find()?, args)?;
    let _ = print(json, &answer, |answer| {
        let (id, seconds) = (&answer.request_id, answer.waited_ms / 1000);
        match &answer.capture {
            Some(capture) => println!(
                "request {id}: capture {capture}. Replay it with `reproit check {capture}`."
            ),
            None => println!(
                "no instance had request {id} after {seconds} s: it left the journal ring of \
                 every running instance, or its instance stopped"
            ),
        }
    });
    Ok(ExitCode::from(u8::from(answer.capture.is_none())))
}

pub fn want(project: &Project, args: &Args) -> Result<Answer, CliError> {
    let (request_id, wait_seconds) = (args.request_id.as_str(), args.wait);
    let key = wanted::key(request_id).map_err(CliError::Usage)?;
    let wait = wait_time(wait_seconds)?;
    let store = project.store()?;
    let entry = Entry {
        request_id: request_id.to_owned(),
        requested_at_ms: prune::now_ms(),
        capture: None,
    };
    let json = serde_json::to_vec(&entry).unwrap_or_default();
    store.put(&key, &json)?;
    let started = Instant::now();
    let found = answered(&store, &key, started + wait);
    // The entry goes in every case, so instances stop looking.
    let deleted = store.delete(&key);
    let capture = found?;
    deleted?;
    Ok(Answer {
        request_id: request_id.to_owned(),
        capture,
        waited_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}

fn wait_time(seconds: u64) -> Result<Duration, CliError> {
    let wait = Duration::from_secs(seconds);
    let (least, most) = (WANT_WAIT_MIN.as_secs(), WANT_WAIT.as_secs());
    let invalid = || CliError::Usage(format!("--wait must be {least} to {most} seconds"));
    let valid = (WANT_WAIT_MIN..=WANT_WAIT).contains(&wait);
    valid.then_some(wait).ok_or_else(invalid)
}

/// The capture that answers the entry, once it is in the sink.
fn answered(store: &Store, key: &str, deadline: Instant) -> Result<Option<CaptureId>, CliError> {
    loop {
        let bytes = store.get(key)?;
        let entry = bytes.and_then(|bytes| serde_json::from_slice::<Entry>(&bytes).ok());
        if let Some(capture) = entry.and_then(|entry| entry.capture)
            && store.get(&format!("captures/{capture}.json"))?.is_some()
        {
            return Ok(Some(capture));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(None);
        }
        std::thread::sleep(POLL.min(left));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wait_holds_its_bounds() {
        assert!(wait_time(0).is_err());
        assert!(wait_time(WANT_WAIT_MIN.as_secs() - 1).is_err());
        assert_eq!(wait_time(WANT_WAIT_MIN.as_secs()).unwrap(), WANT_WAIT_MIN);
        assert_eq!(wait_time(WANT_WAIT.as_secs()).unwrap(), WANT_WAIT);
        assert!(wait_time(WANT_WAIT.as_secs() + 1).is_err());
    }

    #[test]
    fn an_answer_counts_only_when_its_capture_is_stored() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::Local(dir.path().to_path_buf());
        let key = wanted::key("req-1").unwrap();
        let answer = Entry {
            request_id: "req-1".into(),
            requested_at_ms: 1,
            capture: Some(CaptureId::try_from("s-1".to_owned()).unwrap()),
        };
        store
            .put(&key, &serde_json::to_vec(&answer).unwrap())
            .unwrap();
        let started = Instant::now();
        let soon = started + Duration::from_millis(600);
        assert_eq!(answered(&store, &key, soon).unwrap(), None);
        assert!(started.elapsed() >= Duration::from_millis(600));
        store.put("captures/s-1.json", b"{}").unwrap();
        let found = answered(&store, &key, Instant::now() + Duration::from_secs(1)).unwrap();
        assert_eq!(found.unwrap().as_str(), "s-1");
    }
}
