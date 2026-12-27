//! The script of one seed: the capture, what the app does with the replayed request, and how
//! much of its answer goes out. `Plan::expected` is the verdict that this must give.

use reproit_cli::replay::Verdict;
use reproit_record::{
    Body, Call, Capture, CaptureStatus, Effect, ErrorIdentity, HttpResponse, Kind, Outcome, Reply,
};

use crate::answer::Answer;
use crate::common::failed_capture;
use crate::dst::Rng;

/// A call that no capture holds.
pub const UNRECORDED: &str = "/unrecorded";

pub struct Plan {
    pub capture: Capture,
    /// Calls that the app makes at startup, and in the request.
    pub boot: Vec<Call>,
    pub calls: Vec<Call>,
    pub reads_queue: bool,
    /// The outcome that the shim sends, if it sends one.
    pub end: Option<Outcome>,
    pub end_first: bool,
    pub answer: Answer,
    /// Another service of a trace makes the request, so replay sees no answer. `Some(false)`: the
    /// service never does.
    pub hop: Option<bool>,
    pub diff: bool,
}

impl std::fmt::Display for Plan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let capture = &self.capture;
        let paths = |calls: &[Call]| calls.iter().map(|c| path(c).to_owned()).collect::<Vec<_>>();
        let recorded: Vec<Call> = capture.effects.iter().map(|e| e.call.clone()).collect();
        writeln!(f, "{} {:?} {:?}", capture.request.method, capture.kind, capture.status)?;
        writeln!(f, "recorded {:?}, response {:?}", paths(&recorded), capture.outcome.response)?;
        writeln!(f, "startup calls {:?}, calls {:?}", paths(&self.boot), paths(&self.calls))?;
        writeln!(f, "end {:?}, before the answer: {}", self.end, self.end_first)?;
        writeln!(f, "hop {:?}, reads a queue: {}", self.hop, self.reads_queue)?;
        write!(f, "{}", self.answer)
    }
}

pub fn path(call: &Call) -> &str {
    let Call::Http { url, .. } = call else { unreachable!("the plan holds HTTP calls only") };
    url.strip_prefix("http://api.test").unwrap()
}

fn call(method: &str, path: &str) -> Call {
    let (method, url) = (method.to_owned(), format!("http://api.test{path}"));
    Call::Http { method, url, headers: vec![], body: Body::default() }
}

fn effects(rng: &mut Rng, name: &str, count: usize) -> Vec<Effect> {
    let effect = |i| {
        let method = if rng.chance(50) { "GET" } else { "POST" };
        let (headers, trailers) = (vec![], vec![]);
        let reply = Reply::Http { status: 200, headers, body: Body::default(), trailers };
        Effect::new(call(method, &format!("/{name}{i}")), reply)
    };
    (0..count).map(effect).collect()
}

fn text(text: &str) -> Body {
    Body::Text(text.to_owned())
}

fn response(status: u16, body: &str) -> HttpResponse {
    HttpResponse { status, headers: vec![], body: text(body) }
}

/// What the shim says about a request that the client did or did not see end.
fn end(rng: &mut Rng, status: u16) -> Option<Outcome> {
    let error = ErrorIdentity { kind: "Boom".into(), message: "it broke".into(), frame: None };
    let mut outcome = Outcome::new(status, rng.chance(15).then_some(error));
    if rng.chance(10) {
        outcome.capture_reason = Some("wrong".into());
    }
    if rng.chance(50) {
        outcome.response = Some(response(status, if rng.chance(80) { "same" } else { "other" }));
    }
    rng.chance(70).then_some(outcome)
}

impl Plan {
    pub fn new(rng: &mut Rng) -> Self {
        let mut capture = failed_capture(1_797_166_490_000, None);
        (*rng.pick(&["GET", "GET", "POST", "HEAD"])).clone_into(&mut capture.request.method);
        match rng.below(10) {
            0..5 => {}
            5 | 6 => {
                capture.status = CaptureStatus::ProcessCrashed;
                capture.outcome = Outcome::process_crashed();
            }
            _ => {
                capture.kind = Kind::Success;
                capture.outcome = Outcome::new(200, None);
                capture.outcome.response = rng.chance(60).then(|| response(200, "same"));
            }
        }
        let (boot, count) = (rng.below(3), rng.below(5));
        capture.boot = effects(rng, "boot", boot);
        capture.effects = effects(rng, "c", count);
        let answer = Answer::new(rng, &capture.request.method);
        let all = |effects: &[Effect]| effects.iter().map(|e| e.call.clone()).collect::<Vec<_>>();
        let (mut boot, mut calls) = (all(&capture.boot), all(&capture.effects));
        if rng.chance(30) {
            calls.retain(|_| rng.chance(50));
        }
        if rng.chance(8) {
            calls.push(call("GET", UNRECORDED));
        }
        if rng.chance(4) {
            boot.push(call("POST", UNRECORDED));
        }
        // An older SDK says 200 for a request whose answer was cut.
        let status = if answer.is_whole() { answer.status } else { *rng.pick(&[200, 200, 500]) };
        Self {
            boot,
            calls,
            reads_queue: rng.chance(5),
            end: end(rng, status),
            end_first: rng.chance(50),
            answer,
            hop: rng.chance(10).then(|| rng.chance(80)),
            diff: rng.chance(20),
            capture,
        }
    }

    /// True when the replayed request has no whole answer, or a service of a trace never ended
    /// its request. Then no verdict may pass.
    pub fn never_answered(&self) -> bool {
        match self.hop {
            Some(called) => called && self.end.is_none(),
            None => !self.answer.is_whole(),
        }
    }

    /// The outcome by which the run is judged. `Err`: replay cannot judge it.
    fn outcome(&self) -> Result<Option<Outcome>, ()> {
        let no_answer = Ok(Some(Outcome::new(500, None)));
        match self.hop {
            Some(false) => return Ok(None),
            Some(true) if self.end.is_some() => return Ok(self.end.clone()),
            None if self.answer.is_whole() => {
                let status = || Outcome::new(self.answer.status, None);
                return Ok(Some(self.end.clone().unwrap_or_else(status)));
            }
            _ => {}
        }
        let crash = self.capture.status == CaptureStatus::ProcessCrashed;
        match &self.end {
            Some(end) if end.is_failure() => Ok(Some(end.clone())),
            _ if crash => no_answer,
            _ => Err(()),
        }
    }

    /// The rows of "Results and exit codes" in docs/protocol.md. `None` is an error, exit 2.
    pub fn expected(&self) -> Option<Verdict> {
        let called = self.hop != Some(false);
        let misses = |calls: &[Call]| calls.iter().any(|call| path(call) == UNRECORDED);
        if misses(&self.boot) || (called && misses(&self.calls)) {
            return Some(Verdict::Diverged);
        }
        let Some(outcome) = self.outcome().ok()? else { return Some(Verdict::NotCalled) };
        let success = self.capture.kind == Kind::Success;
        let answered_2xx = (200..300).contains(&outcome.status);
        let needs_2xx = success || self.capture.status == CaptureStatus::ProcessCrashed;
        if outcome.is_failure() || (needs_2xx && !answered_2xx) {
            return Some(if success { Verdict::Regression } else { Verdict::StillFails });
        }
        let recorded = &self.capture.effects;
        let before_the_bug = !recorded.is_empty() && self.calls.is_empty() && self.hop.is_none();
        if self.reads_queue || (!success && before_the_bug && outcome.status < 400) {
            return None;
        }
        if !success {
            return Some(Verdict::Fixed);
        }
        // `--diff` compares the status and the writes also when no response was recorded.
        let was = &self.capture.outcome.response;
        if was.is_none() && !self.diff {
            return Some(Verdict::Pass);
        }
        let missing = |e: &&Effect| e.call.is_write() && !self.calls.contains(&e.call);
        let same = outcome.status == self.capture.outcome.status
            && was.as_ref().zip(outcome.response).is_none_or(|(was, now)| was.body == now.body)
            && recorded.iter().find(missing).is_none();
        Some(if same { Verdict::Pass } else { Verdict::Regression })
    }
}
