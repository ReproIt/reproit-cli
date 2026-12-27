//! The random schedule of one seed: overlapping ops of several app processes, their calls, and
//! when each reply arrives. Times are virtual milliseconds.

use std::fmt;

use reproit_record::{
    Body, Call as Sent, Effect, ErrorIdentity, HttpResponse, Outcome, PgStep, Reply, SkipReason,
};

use crate::dst::Rng;

/// Starts, calls, and replies are on this grid. Every other event has its own offset, so that two
/// events whose order the engine does not define never share an instant.
const GRID: u64 = 20;
const END_OFFSET: u64 = 3;
/// The engine polls each 10 ms after a crash, so this offset keeps the polls off the grid.
const CRASH_OFFSET: u64 = 5;
const SIGNAL_OFFSET: u64 = 7;
/// Boot calls start before this time, and all requests but health probes after it.
const BOOT_MS: u64 = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Request,
    /// The shim sent `skip`.
    Skipped(SkipReason),
    /// A path of `ignore_paths`.
    Ignored,
}

#[derive(Clone, Debug)]
pub struct Op {
    pub role: Role,
    pub process: usize,
    /// `None`: the process ends with the op open.
    pub outcome: Option<Outcome>,
}

/// How a call ends for the proxy, which tells the recorder one of these.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Done {
    Recorded,
    /// The server skipped the call.
    Released,
    /// The app gave the call up.
    Unanswered,
    /// The proxy could not record it.
    Lost,
}

#[derive(Clone, Debug)]
pub struct Call {
    /// The op whose code made the call. `None` is the startup code of the app.
    pub by: Option<usize>,
    pub tagged: bool,
    /// Holds a marker that only this call has, in the call or in the reply.
    pub effect: Effect,
    pub is_prepare: bool,
    pub done: Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Start(usize),
    Call(usize),
    Done(usize),
    End(usize),
    /// The shim connection of the process closes.
    Crash(usize),
    /// `reproit proxy` passed a stop signal on.
    StopSignal,
    /// A connection of nobody in particular stopped being recorded.
    LostAll,
}

pub struct Plan {
    pub ops: Vec<Op>,
    pub calls: Vec<Call>,
    /// In the order in which they happen.
    pub events: Vec<(u64, Event)>,
    pub max_effects: usize,
    pub sampling: bool,
}

/// One line per op and event, short enough to read in a failed run.
impl fmt::Display for Plan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "at most {} effects, sampling: {}", self.max_effects, self.sampling)?;
        for (id, op) in self.ops.iter().enumerate() {
            let end = op.outcome.as_ref().map(|o| (o.status, o.is_failure(), o.response.is_some()));
            writeln!(f, "op{id}: {:?} in process {}, end {end:?}", op.role, op.process)?;
        }
        for (at, event) in &self.events {
            write!(f, "{at:>5} {event:?}")?;
            if let Event::Call(id) | Event::Done(id) = event {
                let call = &self.calls[*id];
                write!(f, " {} tagged: {}, {:?}", marker(call.by, *id), call.tagged, call.done)?;
            }
            writeln!(f)?;
        }
        Ok(())
    }
}

impl Plan {
    pub fn new(rng: &mut Rng) -> Self {
        let mut plan = Self {
            ops: Vec::new(),
            calls: Vec::new(),
            events: Vec::new(),
            max_effects: if rng.chance(15) { rng.between(1, 6) } else { 2_000 },
            sampling: rng.chance(50),
        };
        // Per seed, so that some seeds overlap in full and some lose nothing to ambiguity.
        let untagged = *rng.pick(&[0, 0, 5, 30, 100]);
        let spread = *rng.pick(&[1, 10, 50, 400]);
        let crash_at: Vec<Option<u64>> = (0..rng.between(1, 3))
            .map(|_| rng.chance(25).then(|| grid(rng, 6, 60) + CRASH_OFFSET))
            .collect();
        for _ in 0..rng.below(4) {
            let at = grid(rng, 0, 4);
            plan.call(rng, None, false, at);
        }
        for _ in 0..rng.between(1, 16) {
            plan.op(rng, untagged, spread, &crash_at);
        }
        for (process, at) in crash_at.iter().enumerate() {
            plan.events.extend(at.map(|at| (at, Event::Crash(process))));
        }
        if rng.chance(8) {
            plan.events.push((grid(rng, 6, 60) + SIGNAL_OFFSET, Event::StopSignal));
        }
        if rng.chance(8) {
            plan.events.push((grid(rng, 6, 60) + SIGNAL_OFFSET, Event::LostAll));
        }
        // Cause and effect are at least one grid step apart, so any order in one instant is real.
        rng.shuffle(&mut plan.events);
        plan.events.sort_by_key(|(at, _)| *at);
        plan
    }

    fn op(&mut self, rng: &mut Rng, untagged: usize, spread: usize, crash_at: &[Option<u64>]) {
        let id = self.ops.len();
        let role = match rng.below(100) {
            0..80 => Role::Request,
            80..85 => Role::Skipped(SkipReason::TooLarge),
            85..90 => Role::Skipped(SkipReason::Unreadable),
            _ => Role::Ignored,
        };
        // A health probe can come while the app still boots.
        let first = if role == Role::Ignored { 0 } else { BOOT_MS / GRID + 1 };
        let start = grid(rng, 0, spread) + first * GRID;
        let mut end = start + grid(rng, 1, 30) + END_OFFSET;
        let process = rng.below(crash_at.len());
        let mut outcome = Some(outcome(rng));
        match crash_at[process] {
            // A process starts nothing after it ended, so this op is of a process that lives on.
            Some(crash) if crash > start => {
                if crash < end {
                    (end, outcome) = (crash, None);
                }
                self.ops.push(Op { role, process, outcome });
            }
            _ => self.ops.push(Op { role, process: usize::MAX, outcome }),
        }
        self.events.push((start, Event::Start(id)));
        if self.ops[id].outcome.is_some() {
            self.events.push((end, Event::End(id)));
        }
        let steps = (end - start) / GRID;
        for _ in 0..rng.below(6) {
            if steps > 0 {
                let at = start + grid(rng, 1, usize::try_from(steps).unwrap());
                let tagged = !rng.chance(untagged);
                self.call(rng, Some(id), tagged, at);
            }
        }
        // Code of the op that still runs after its end. The docs give an untagged one to the op
        // that is alone in flight then, so only a tagged one has a sure owner.
        if rng.chance(10) && self.ops[id].outcome.is_some() {
            let at = end - END_OFFSET + grid(rng, 1, 50);
            self.call(rng, Some(id), true, at);
        }
    }

    fn call(&mut self, rng: &mut Rng, by: Option<usize>, tagged: bool, at: u64) {
        let id = self.calls.len();
        let done = match rng.below(100) {
            0..88 => Done::Recorded,
            88..92 => Done::Released,
            92..96 => Done::Unanswered,
            _ => Done::Lost,
        };
        let (effect, is_prepare) = effect(rng, by, id);
        self.calls.push(Call { by, tagged, effect, is_prepare, done });
        self.events.push((at, Event::Call(id)));
        // Fast, about the wait of the engine for a late reply, or never.
        let after = match rng.below(100) {
            0..60 => grid(rng, 1, 8),
            60..94 => grid(rng, 9, 80),
            _ => return,
        };
        self.events.push((at + after, Event::Done(id)));
    }
}

fn grid(rng: &mut Rng, low: usize, high: usize) -> u64 {
    u64::try_from(rng.between(low, high)).unwrap() * GRID
}

pub fn marker(by: Option<usize>, call: usize) -> String {
    by.map_or(format!("boot-c{call}-"), |op| format!("op{op}-c{call}-"))
}

fn outcome(rng: &mut Rng) -> Outcome {
    let error = ErrorIdentity { kind: "Boom".into(), message: "it broke".into(), frame: None };
    match rng.below(10) {
        0..4 => Outcome::new(*rng.pick(&[500, 503, 599]), None),
        4 | 5 => Outcome::new(200, Some(error)),
        6 => Outcome { capture_reason: Some("wrong".into()), ..Outcome::new(200, None) },
        7 => Outcome::new(*rng.pick(&[200, 302, 404, 499]), None),
        _ => {
            let status = *rng.pick(&[200, 200, 201, 404]);
            let response = HttpResponse { status, headers: vec![], body: text("fine") };
            Outcome { response: Some(response), ..Outcome::new(status, None) }
        }
    }
}

fn text(text: &str) -> Body {
    Body::Text(text.to_owned())
}

/// A call and its reply, and if the call only prepares a statement.
fn effect(rng: &mut Rng, by: Option<usize>, id: usize) -> (Effect, bool) {
    let mark = marker(by, id);
    let step = |sql: String, params: Vec<Option<Body>>, execute| Sent::Postgres {
        steps: vec![PgStep { sql, params, execute, ..PgStep::default() }],
    };
    let wire = text(&format!("reply {mark}"));
    // A startup call that only prepares goes into every capture, which the suite does not need.
    let (call, reply) = match rng.below(if by.is_some() { 8 } else { 6 }) {
        0 => {
            let args = ["SET", "k", &mark].map(text).to_vec();
            (Sent::Redis { args }, Reply::Redis { wire })
        }
        1 => {
            let (method, url) = ("POST".to_owned(), format!("http://api.test/{mark}"));
            let call = Sent::Http { method, url, headers: vec![], body: text(&mark) };
            (call, Reply::Http { status: 200, headers: vec![], body: wire, trailers: vec![] })
        }
        2 => {
            let sql = "INSERT INTO t VALUES ($1)".to_owned();
            (step(sql, vec![Some(text(&mark))], true), Reply::Postgres { wire })
        }
        3 => {
            let sql = format!("CREATE TABLE \"{mark}\" (id int)");
            (step(sql, vec![], true), Reply::Postgres { wire })
        }
        4 => {
            let sql = format!("SELECT '{mark}'");
            (Sent::Mysql { sql, params: vec![], execute: true }, Reply::Mysql { wire })
        }
        5 => {
            let (subject, payload) = ("jobs".to_owned(), text(&mark));
            let call = Sent::Nats { subject, headers: vec![], payload, request: true };
            (call, Reply::Nats { wire })
        }
        // A poll: every call of the op is the same, and only the replies differ.
        6 => {
            let args = ["GET", &format!("poll-op{}-", by.unwrap_or_default())].map(text).to_vec();
            (Sent::Redis { args }, Reply::Redis { wire })
        }
        _ => {
            let call = step(format!("SELECT '{mark}'"), vec![], false);
            return (Effect::new(call, Reply::Postgres { wire }), true);
        }
    };
    (Effect::new(call, reply), false)
}
