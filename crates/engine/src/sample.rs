//! `[record] sample` chooses at the start of each request whether it records
//! in full. A request that is not sampled journals only its ID and method, so
//! a crash still gives a capture. Its failure gives an incomplete capture and
//! boosts its route to record in full until a full failure capture or
//! `SAMPLE_BOOST` ends, so the next failure there replays. A failure is
//! captured once per identity per interval. A success is captured only when
//! its path is new, within a budget per route and status per interval.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

use reproit_record::config::SampleRate;
use reproit_record::limits::{
    BOOSTED_ROUTES, FAILURE_INTERVAL, SAMPLE_BOOST, SUCCESS_BUDGET, SUCCESS_INTERVAL,
    SUCCESS_PATHS, TEXT_CHARS,
};
use reproit_record::{Body, CaptureId, ErrorIdentity, Input, Operation, OperationId, Outcome};

use crate::buffer::{Recorder, elapsed_us};

/// When full, the oldest windows are forgotten, which can only allow an
/// extra capture, never block the app.
const TRACKED_KEYS: usize = 4_096;

pub const NOT_SAMPLED: &str =
    "the request was not sampled ([record] sample), so its calls were not recorded";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Captured {
    Full,
    NotSampled,
}

#[derive(Default)]
pub struct Sampler {
    failures: HashMap<String, (Instant, Captured)>,
    /// The window start of a route and status, and the budget it used.
    successes: HashMap<(String, u16), (Instant, u32)>,
    paths: HashSet<u64>,
    /// Routes that record every request in full, and when that ends.
    boosts: HashMap<String, Instant>,
}

/// `shapes` holds the call shapes in order, one per line (`Call::shape`).
pub fn path_digest(route: &str, status: u16, shapes: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    (route, status, shapes).hash(&mut hasher);
    hasher.finish()
}

impl Sampler {
    /// A recent incomplete capture of an unsampled request does not stop a
    /// full one.
    pub fn allow_failure(&mut self, identity_key: &str, now: Instant) -> bool {
        self.allow(identity_key, now, Captured::Full)
    }

    pub fn allow_unsampled_failure(&mut self, identity_key: &str, now: Instant) -> bool {
        self.allow(identity_key, now, Captured::NotSampled)
    }

    fn allow(&mut self, identity_key: &str, now: Instant, captured: Captured) -> bool {
        let recent = |last: &Instant| now.duration_since(*last) < FAILURE_INTERVAL;
        let blocks = |(last, earlier): &(Instant, Captured)| {
            recent(last) && (*earlier == Captured::Full || captured == Captured::NotSampled)
        };
        if self.failures.get(identity_key).is_some_and(blocks) {
            return false;
        }
        if self.failures.len() >= TRACKED_KEYS {
            self.failures.retain(|_, (last, _)| recent(last));
        }
        self.failures
            .insert(identity_key.to_owned(), (now, captured));
        true
    }

    /// `path` is a `path_digest`.
    pub fn allow_success(&mut self, route: &str, status: u16, path: u64, now: Instant) -> bool {
        if self.paths.contains(&path) {
            return false;
        }
        if self.successes.len() >= TRACKED_KEYS {
            let recent = |started: &Instant| now.duration_since(*started) < SUCCESS_INTERVAL;
            self.successes.retain(|_, (started, _)| recent(started));
        }
        let key = (route.to_owned(), status);
        let (started, used) = self.successes.entry(key).or_insert((now, 0));
        if now.duration_since(*started) >= SUCCESS_INTERVAL {
            (*started, *used) = (now, 0);
        }
        if *used >= SUCCESS_BUDGET {
            return false;
        }
        *used += 1;
        if self.paths.len() >= SUCCESS_PATHS {
            self.paths.clear();
        }
        self.paths.insert(path);
        true
    }

    /// Returns the number of routes that record in full.
    pub fn boost(&mut self, route: &str, now: Instant) -> usize {
        self.boosts.retain(|_, until| now < *until);
        let route: String = route.chars().take(TEXT_CHARS).collect();
        if self.boosts.len() >= BOOSTED_ROUTES && !self.boosts.contains_key(&route) {
            // The route whose boost ends first gives its place.
            let first = self.boosts.iter().min_by_key(|(_, until)| **until);
            if let Some(first) = first.map(|(route, _)| route.clone()) {
                self.boosts.remove(&first);
            }
        }
        self.boosts.insert(route, now + SAMPLE_BOOST);
        self.boosts.len()
    }

    pub fn end_boost(&mut self, route: &str) -> usize {
        self.boosts.remove(route);
        self.boosts.len()
    }

    /// Whether `name` is on a boosted route, and the number of such routes.
    pub fn boosted(&mut self, name: &str, now: Instant) -> (bool, usize) {
        self.boosts.retain(|_, until| now < *until);
        let on = self.boosts.keys().any(|route| on_route(route, name));
        (on, self.boosts.len())
    }
}

/// True when `name` (`GET /todos/5`) is `route` or matches its template with
/// `:id`, `{id}`, `*rest`, or `{*rest}` segments. Express knows the template
/// only at the end of a request, so at its start it gives the path.
fn on_route(route: &str, name: &str) -> bool {
    if route == name {
        return true;
    }
    let (Some((route_method, template)), Some((method, path))) =
        (route.split_once(' '), name.split_once(' '))
    else {
        return false;
    };
    if route_method != method {
        return false;
    }
    let mut segments = path.split('/');
    for part in template.split('/') {
        if part.starts_with('*') || part.starts_with("{*") {
            return segments.next().is_some_and(|segment| !segment.is_empty());
        }
        let Some(segment) = segments.next() else {
            return false;
        };
        let parameter = part.starts_with(':') || (part.starts_with('{') && part.ends_with('}'));
        if !(part == segment || (parameter && !segment.is_empty())) {
            return false;
        }
    }
    segments.next().is_none()
}

/// `SplitMix64` over one atomic, seeded from the OS: the sample needs an even
/// spread, not a secret. Without OS randomness the seed is zero.
struct Coin(AtomicU64);

impl Coin {
    fn new() -> Coin {
        let mut seed = [0_u8; 8];
        let _ = getrandom::fill(&mut seed);
        Coin(AtomicU64::new(u64::from_le_bytes(seed)))
    }

    fn next(&self) -> u64 {
        const GAMMA: u64 = 0x9E37_79B9_7F4A_7C15;
        let state = self.0.fetch_add(GAMMA, Ordering::Relaxed);
        let mut z = state.wrapping_add(GAMMA);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

pub(crate) struct Sampling {
    rate: SampleRate,
    coin: Coin,
    /// The number of boosted routes. While it is zero, a decision takes no lock.
    boosted: AtomicUsize,
}

impl Sampling {
    pub(crate) fn new(rate: SampleRate) -> Sampling {
        Sampling {
            rate,
            coin: Coin::new(),
            boosted: AtomicUsize::new(0),
        }
    }
}

/// An uppercase token, or `OTHER`: a token holds no personal data.
fn method_token(method: &str) -> &str {
    let token = (1..=16).contains(&method.len()) && method.bytes().all(|b| b.is_ascii_uppercase());
    if token { method } else { "OTHER" }
}

impl Recorder {
    /// Whether an inbound request records in full. `name` is the route
    /// template in Rust, the method and path in Node.js. Asked once, before
    /// any hook runs.
    pub fn sample(&self, name: &str) -> bool {
        let sampling = &self.sampling;
        if sampling.rate.is_all() {
            return true;
        }
        if sampling.boosted.load(Ordering::Relaxed) > 0
            && let Ok(mut sampler) = self.sampler.lock()
        {
            let (on, count) = sampler.boosted(name, Instant::now());
            sampling.boosted.store(count, Ordering::Relaxed);
            if on {
                return true;
            }
        }
        sampling.rate.admits(sampling.coin.next())
    }

    pub(crate) fn end_boost(&self, sampler: &mut Sampler, route: &str) {
        let count = sampler.end_boost(route);
        self.sampling.boosted.store(count, Ordering::Relaxed);
    }

    /// The record holds only the ID and the method, which hold no personal
    /// data, so it skips redaction.
    pub fn begin_unsampled(&self, id: &OperationId, method: &str) {
        let Some(journal) = self.journal() else {
            return;
        };
        let (method, at_us) = (method_token(method), elapsed_us());
        let input = format!(
            r#"{{"kind":"http","input":{{"method":"{method}","path":"","headers":[],"body":{{"encoding":"empty"}}}}}}"#
        );
        let json = format!(
            r#"{{"t":"begin","id":"{id}","name":"{method}","parent":null,"input":{input},"at_us":{at_us},"unsampled":true}}"#
        );
        journal.write_json(json.as_bytes());
    }

    /// A success writes only its end record. A failure journals its error,
    /// redacted, and is captured as incomplete when `allow_unsampled` allows.
    /// `failed` gives the final name and the input, only for a failure.
    pub fn end_unsampled(
        &self,
        id: &OperationId,
        status: u16,
        error: Option<ErrorIdentity>,
        failed: impl FnOnce() -> (String, Input),
    ) -> Option<CaptureId> {
        let at_us = elapsed_us();
        if status < 500 && error.is_none() {
            if let Some(journal) = self.journal() {
                let json = format!(
                    r#"{{"t":"end","id":"{id}","status":{status},"error":null,"at_us":{at_us}}}"#
                );
                journal.write_json(json.as_bytes());
            }
            return None;
        }
        self.journal_write(|| crate::journal::Record::End {
            id: id.clone(),
            status,
            error: error.clone(),
            at_us: Some(at_us),
        });
        let (name, input) = failed();
        if !self.allow_unsampled(&name, status, error.as_ref()) {
            return None;
        }
        let target = Operation {
            id: id.clone(),
            name,
            parent: None,
            input,
            effects: vec![],
            outcome: Outcome::new(status, vec![], Body::Empty, error),
            span: None,
        };
        let (_, startup) = self.startup();
        let reason = Some(NOT_SAMPLED.to_owned());
        self.submit(self.assemble(startup?, vec![], target, reason)?, false)
    }

    /// Within the rate limit of its error identity. When allowed, the route
    /// records every request in full from now on. The Node.js SDK asks this,
    /// then sends the capture itself.
    pub fn allow_unsampled(&self, name: &str, status: u16, error: Option<&ErrorIdentity>) -> bool {
        if status < 500 && error.is_none() {
            return false;
        }
        let key = error.map_or_else(|| format!("{name}:{status}"), ErrorIdentity::key);
        let now = Instant::now();
        let Ok(mut sampler) = self.sampler.lock() else {
            return false;
        };
        if !sampler.allow_unsampled_failure(&key, now) {
            return false;
        }
        let count = sampler.boost(name, now);
        self.sampling.boosted.store(count, Ordering::Relaxed);
        true
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use reproit_record::{Label, Replayability, Revision};
    use serde_json::Value;

    use super::*;
    use crate::buffer::RecordSettings;
    use crate::redact::Redactor;
    use crate::sink::{SPOOL_RETRY, Store, Uploader};
    use crate::test_support::{http_input, keys, opened};

    #[test]
    fn one_failure_per_identity_per_interval() {
        let mut sampler = Sampler::default();
        let start = Instant::now();
        assert!(sampler.allow_failure("a", start));
        assert!(
            !sampler.allow_failure(
                "a",
                (start + FAILURE_INTERVAL)
                    .checked_sub(Duration::from_millis(1))
                    .unwrap()
            )
        );
        assert!(sampler.allow_failure("b", start));
        assert!(sampler.allow_failure("a", start + FAILURE_INTERVAL));
    }

    #[test]
    fn a_full_capture_may_follow_an_incomplete_one_but_not_the_reverse() {
        let mut sampler = Sampler::default();
        let start = Instant::now();
        let later = start + FAILURE_INTERVAL / 2;
        assert!(sampler.allow_unsampled_failure("a", start));
        assert!(!sampler.allow_unsampled_failure("a", later));
        assert!(sampler.allow_failure("a", later));
        assert!(!sampler.allow_failure("a", later));
        assert!(!sampler.allow_unsampled_failure("a", later));
        let next = later + FAILURE_INTERVAL;
        assert!(sampler.allow_unsampled_failure("a", next));
    }

    #[test]
    fn success_budget_holds_at_boundary_and_resets() {
        let mut sampler = Sampler::default();
        let start = Instant::now();
        let path = |n: u64| path_digest("GET /todos", 200, &n.to_string());
        for n in 0..u64::from(SUCCESS_BUDGET) {
            assert!(sampler.allow_success("GET /todos", 200, path(n), start));
        }
        assert!(!sampler.allow_success("GET /todos", 200, path(99), start));
        assert!(sampler.allow_success("GET /todos", 201, path(100), start));
        assert!(sampler.allow_success("GET /todos", 200, path(99), start + SUCCESS_INTERVAL));
    }

    #[test]
    fn a_repeated_path_is_captured_once_and_a_new_one_again() {
        let mut sampler = Sampler::default();
        let start = Instant::now();
        let list = path_digest("GET /todos", 200, "database SELECT 1");
        assert!(sampler.allow_success("GET /todos", 200, list, start));
        let later = start + SUCCESS_INTERVAL * 5;
        assert!(!sampler.allow_success("GET /todos", 200, list, later));
        let other = path_digest("GET /todos", 200, "database SELECT 1\ncache GET");
        assert!(sampler.allow_success("GET /todos", 200, other, later));
    }

    #[test]
    fn remembered_paths_stay_bounded() {
        let mut sampler = Sampler::default();
        let start = Instant::now();
        for index in 0..=SUCCESS_PATHS {
            let later = start + SUCCESS_INTERVAL * u32::try_from(index).unwrap();
            let path = path_digest("GET /x", 200, &index.to_string());
            assert!(sampler.allow_success("GET /x", 200, path, later));
            assert!(sampler.paths.len() <= SUCCESS_PATHS);
        }
        // The set was full at the last insert and was cleared first.
        assert_eq!(sampler.paths.len(), 1);
    }

    #[test]
    fn tracked_keys_stay_bounded() {
        let mut sampler = Sampler::default();
        let start = Instant::now();
        for index in 0..TRACKED_KEYS * 2 {
            let later = start + FAILURE_INTERVAL * u32::try_from(index).unwrap();
            sampler.allow_failure(&index.to_string(), later);
        }
        assert!(sampler.failures.len() <= TRACKED_KEYS);
    }

    #[test]
    fn a_route_template_matches_the_names_on_it() {
        for (route, name) in [
            ("GET /todos/:id", "GET /todos/5"),
            ("GET /todos/{id}", "GET /todos/5"),
            (
                "GET /todos/:id/attachments/:aid",
                "GET /todos/5/attachments/9",
            ),
            ("GET /files/*path", "GET /files/a/b"),
            ("GET /files/{*path}", "GET /files/a"),
            ("GET /todos", "GET /todos"),
        ] {
            assert!(on_route(route, name), "{route} {name}");
        }
        for (route, name) in [
            ("GET /todos/:id", "POST /todos/5"),
            ("GET /todos/:id", "GET /todos"),
            ("GET /todos/:id", "GET /todos/"),
            ("GET /todos/:id", "GET /todos/5/x"),
            ("GET /todos/{id}", "GET /tasks/5"),
            ("GET /files/*path", "GET /files/"),
            ("GET /todos", "GET"),
        ] {
            assert!(!on_route(route, name), "{route} {name}");
        }
    }

    #[test]
    fn boosts_end_at_their_time_and_stay_bounded() {
        let mut sampler = Sampler::default();
        let start = Instant::now();
        assert_eq!(sampler.boost("GET /a/:id", start), 1);
        assert_eq!(sampler.boosted("GET /a/1", start), (true, 1));
        let last = (start + SAMPLE_BOOST).checked_sub(Duration::from_millis(1));
        assert!(sampler.boosted("GET /a/1", last.unwrap()).0);
        assert_eq!(
            sampler.boosted("GET /a/1", start + SAMPLE_BOOST),
            (false, 0)
        );
        for index in 0..BOOSTED_ROUTES + 5 {
            let at = start + Duration::from_millis(u64::try_from(index).unwrap());
            assert!(sampler.boost(&format!("GET /r{index}"), at) <= BOOSTED_ROUTES);
        }
        assert_eq!(sampler.boosts.len(), BOOSTED_ROUTES);
        // The routes boosted first gave their places.
        assert!(!sampler.boosts.contains_key("GET /r0"));
        assert_eq!(sampler.end_boost("GET /r10"), BOOSTED_ROUTES - 1);
        let long = format!("GET /{}", "x".repeat(TEXT_CHARS * 2));
        sampler.boost(&long, start);
        assert!(
            sampler
                .boosts
                .keys()
                .all(|route| route.chars().count() <= TEXT_CHARS)
        );
    }

    fn recorder(dir: &std::path::Path, rate: f64) -> Recorder {
        let settings = RecordSettings {
            revision: Revision::try_from("abcdef0".to_owned()).unwrap(),
            runtime: "test".into(),
            sdk_version: "0".into(),
            fault: None,
        };
        let uploader = Uploader::start(
            Store::Local(dir.to_path_buf()),
            dir.join("spool"),
            SPOOL_RETRY,
            false,
            Some(keys().0.clone()),
        );
        let redact = reproit_record::config::Redact::default();
        let mut recorder = Recorder::new(settings, Redactor::new(redact), uploader);
        recorder.sampling = Sampling::new(SampleRate::try_from(rate).unwrap());
        let startup = OperationId::startup();
        recorder.begin(startup.clone(), "startup".into(), None, Input::Startup {});
        recorder.end(&startup, Outcome::new(200, vec![], Body::Empty, None));
        recorder
    }

    fn id(text: &str) -> OperationId {
        OperationId::try_from(text.to_owned()).unwrap()
    }

    fn sampled(recorder: &Recorder, name: &str, count: usize) -> usize {
        (0..count).filter(|_| recorder.sample(name)).count()
    }

    #[test]
    fn the_sample_holds_at_its_bounds_and_between() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            sampled(&recorder(dir.path(), 1.0), "GET /a", 10_000),
            10_000
        );
        assert_eq!(sampled(&recorder(dir.path(), 0.0), "GET /a", 10_000), 0);
        let quarter = sampled(&recorder(dir.path(), 0.25), "GET /a", 100_000);
        assert!((24_000..=26_000).contains(&quarter), "{quarter}");
    }

    fn wait_for_capture(dir: &std::path::Path, id: &CaptureId) -> reproit_record::Capture {
        let path = dir.join(format!("captures/{id}.json"));
        for _ in 0..300 {
            if let Ok(bytes) = std::fs::read(&path) {
                return opened(&bytes);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("{} was not written", path.display());
    }

    /// At sample 0.0 no request records in full, and a failure is still
    /// captured. Its route then records in full until a full failure capture.
    #[test]
    fn a_failure_is_always_captured_and_its_route_then_records_in_full() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = recorder(dir.path(), 0.0);
        assert!(!recorder.sample("GET /todos/5"));
        let success = recorder.end_unsampled(&id("h1"), 200, None, || unreachable!());
        assert!(success.is_none());
        let input = || {
            (
                "GET /todos/:id".to_owned(),
                http_input("GET", "/todos/5", Value::Null),
            )
        };
        let failure = recorder.end_unsampled(&id("h2"), 500, None, input);
        let capture = wait_for_capture(dir.path(), &failure.expect("the failure is captured"));
        assert_eq!(capture.label, Label::Failure);
        let reason = Replayability::Incomplete {
            reason: NOT_SAMPLED.into(),
        };
        assert_eq!(capture.replayability, reason);
        assert_eq!(capture.target.name, "GET /todos/:id");
        assert_eq!(capture.prefix.len(), 0);
        // The same failure within the interval gives no second incomplete
        // capture.
        assert!(
            recorder
                .end_unsampled(&id("h3"), 500, None, input)
                .is_none()
        );
        // The route records in full now, also for another ID.
        assert!(recorder.sample("GET /todos/7"));
        assert!(!recorder.sample("GET /other"));
        // A full capture of the same failure follows, and ends the boost.
        recorder.begin(id("h4"), "GET /todos/:id".into(), None, input().1);
        let full = recorder.end(&id("h4"), Outcome::new(500, vec![], Body::Empty, None));
        let full = wait_for_capture(dir.path(), &full.expect("a full capture follows"));
        assert_eq!(full.replayability, Replayability::Complete);
        assert_eq!(sampled(&recorder, "GET /todos/7", 1_000), 0);
    }

    #[test]
    fn a_request_that_is_not_sampled_journals_only_its_id_and_method() {
        let dir = tempfile::tempdir().unwrap();
        let mut recorder = recorder(dir.path(), 0.0);
        let meta = crate::journal::Meta {
            revision: "abcdef0".into(),
            ..Default::default()
        };
        let key = crate::journal::seal::JournalKey::random().unwrap();
        let seal = Some(&crate::test_support::keys().0);
        let journal = crate::journal::Journal::create(dir.path(), &meta, 8 << 20, &key, seal);
        let journal = journal.unwrap();
        recorder.journal = std::sync::OnceLock::from(journal);
        let startup = OperationId::startup();
        recorder.begin(startup.clone(), "startup".into(), None, Input::Startup {});
        recorder.end(&startup, Outcome::new(200, vec![], Body::Empty, None));
        recorder.begin_unsampled(&id("h1"), "GET");
        recorder.end_unsampled(&id("h1"), 200, None, || unreachable!());
        recorder.begin_unsampled(&id("h2"), "get /a@b.io");
        let bytes = recorder.journal().unwrap().view().unwrap();
        let recovered = crate::journal::read(&bytes, Some(&key)).unwrap();
        // The finished request is not in the prefix: replay has nothing of it.
        assert!(recovered.finished.ops.is_empty());
        let [crashed] = &recovered.unfinished[..] else {
            panic!("one unfinished request");
        };
        assert_eq!(crashed.incomplete.as_deref(), Some(NOT_SAMPLED));
        assert_eq!(crashed.operation.name, "OTHER");
        assert!(!bytes.windows(6).any(|w| w == b"a@b.io"));
        // When the key is gone, the next start sends a sealed crash object,
        // and the CLI marks it incomplete from the sealed begin record.
        let objects = crate::journal::sealed_crash::objects(&bytes, &recorder).unwrap();
        let [(_, object)] = &objects[..] else {
            panic!("one sealed crash");
        };
        let private = &crate::test_support::keys().1;
        let capture = crate::journal::sealed_crash::open(object, private);
        let capture = capture.unwrap().unwrap();
        assert_eq!(capture.target.id.as_str(), "h2");
        assert_eq!(
            capture.replayability,
            Replayability::Incomplete {
                reason: NOT_SAMPLED.to_owned()
            }
        );
    }
}
