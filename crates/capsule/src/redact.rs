//! Record-time redaction of secrets, before a capture is sealed. Each distinct secret becomes a
//! placeholder `tok_<16 hex>`: an HMAC of the secret under a random key that exists only while
//! one capture is redacted, so no live token is stored and no placeholder can be reversed.
//!
//! Secrets come from what replay gives the app: the inbound request, HTTP replies, and recorded
//! values (blocked headers, blocked JSON fields, and secret patterns). Each such secret gets the
//! same placeholder everywhere in the capture, also inside the keyed fields of outbound HTTP,
//! Postgres, MySQL, and Redis calls, and the call keys are computed again. A session or API-key
//! lookup that the app makes with the token it got then replays with the placeholder it gets.
//! Secrets that the app reads from its own config stay exact in keyed fields, because replay
//! sends them again.
//! Blocked headers of outbound HTTP calls and broker publishes (NATS, AMQP, Kafka) are never in
//! a key and always get a placeholder. Publish payloads are treated as HTTP call bodies.
//! Database, cache, MongoDB, and broker reply wire bytes and `b64` bodies stay exact: encryption
//! covers them. Broker handshakes (NATS `CONNECT`, AMQP `Connection.StartOk`, Kafka SASL) are
//! never recorded, so their credentials never reach a capture.
//!
//! A placeholder cannot pass real verification. An app that checks a JWT or token in process
//! wraps the check in the shim's verify-auth hook, which records only the claims. Without it the
//! app may answer 401 in replay, and replay then refuses a `fixed` verdict (see
//! `masked_inbound`). `[redact] inbound = false` keeps the inbound request exact.
//! gRPC and protobuf bodies are never searched or rewritten, only their headers.

use std::collections::BTreeSet;

use reproit_record::{Capture, HttpRequest};

mod compressed;
mod cookie;
mod encoded;
mod fields;
mod hide;
mod job;
mod known;
mod link;
mod masked;
mod parts;
mod pass;
mod placeholder;
mod portable;
mod protobuf;
mod scan;
mod shown;
mod spread;
mod text;

pub use crate::wire::compressed::{Decoded, is_compressed, unpack};
pub use compressed::{UNREADABLE, has_compressed, has_unreadable};
use fields::{blocked_fields, counts_tokens, describes_token, is_blocked_field};
pub use hide::Hider;
pub use known::Known;
pub use link::link;
pub use masked::{masked_beyond_credentials, masked_fields};
use parts::strings_mut;
use pass::Pass;
pub(crate) use placeholder::stable_hash;
pub use placeholder::{is_redacted, masked_inbound};
pub use portable::placeholder_ranges;

/// The strings of the gRPC and protobuf messages of `capture`, which no printed text may repeat.
#[must_use]
pub fn message_strings(capture: &Capture) -> BTreeSet<String> {
    protobuf::strings(capture).found
}
use scan::Reader;
use spread::{MIN_SPREAD, mask_short};
use text::Patterns;

const MASK: &str = "[REDACTED]";
const HEADERS: &[&str] = &[
    "authorization",
    "cookie",
    "set-cookie",
    "proxy-authorization",
    "x-api-key",
    "x-auth-token",
    "x-csrf-token",
    "x-amz-security-token",
];

const FIELDS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "apikey",
    "accesskey",
    "privatekey",
    "credential",
    "authorization",
    "cardnumber",
    "cvv",
    "ssn",
];

/// Removes secrets from a capture.
#[derive(Clone, Debug)]
pub struct Redactor {
    headers: Vec<String>,
    fields: Vec<String>,
    patterns: Patterns,
    inbound: bool,
}

fn field_form(name: &str) -> String {
    name.chars().filter(|c| !matches!(c, '-' | '_' | '.')).flat_map(char::to_lowercase).collect()
}

impl Redactor {
    /// # Panics
    /// Never: the built-in patterns are fixed and valid.
    #[must_use]
    pub fn new(extra_headers: &[String], extra_fields: &[String]) -> Self {
        let headers = HEADERS.iter().map(|h| (*h).to_owned());
        let headers = headers.chain(extra_headers.iter().map(|h| h.to_ascii_lowercase()));
        let fields = FIELDS.iter().map(|f| (*f).to_owned());
        let fields = fields.chain(extra_fields.iter().map(|f| field_form(f)));
        Self {
            headers: headers.collect(),
            fields: fields.filter(|f| !f.is_empty()).collect(),
            patterns: Patterns::new(),
            inbound: true,
        }
    }

    /// Leaves the inbound request exact (`[redact] inbound = false`). Encryption still covers it.
    #[must_use]
    pub fn keep_inbound(mut self) -> Self {
        self.inbound = false;
        self
    }

    /// Replaces the secrets of `capture` with placeholders under a new random key.
    ///
    /// # Panics
    /// When the OS random source fails.
    pub fn redact(&self, capture: &mut Capture) {
        let key = crate::try_random().expect("the OS random source failed");
        self.redact_with_key(capture, key);
    }

    /// Like [`Self::redact`] under a key the caller drew, for a caller that must not panic.
    pub fn redact_with_key(&self, capture: &mut Capture, key: [u8; 32]) {
        self.run(capture, key, BTreeSet::new());
    }

    /// Returns the secrets that it found.
    fn run(
        &self,
        capture: &mut Capture,
        key: [u8; 32],
        issued: BTreeSet<String>,
    ) -> BTreeSet<String> {
        // A job goes through the rules of a request.
        capture.merge_job();
        // A shown capture was redacted before. The secrets that it kept are secrets here too.
        let kept_before = std::mem::take(&mut capture.kept_secrets);
        let mut pass = Pass::new(self, key, issued);
        pass.found.extend(kept_before.into_keys());
        // First only find the secrets. All texts then lose them in the same order, so a text that
        // the app got and sent on is the same in both places, also when two secrets overlap.
        // A kept inbound request is searched too, so that its secrets leave the outcome.
        let mut copy = capture.clone();
        pass.request(&mut copy.request);
        // Secrets of a kept request stay exact in effects, since replay sends them again.
        let kept = (!self.inbound).then(|| (inbound_text(&capture.request), pass.found.clone()));
        pass.received(&mut copy);
        let others = pass.found.clone();
        pass.claims(&mut copy.ticks.auth);
        // Secrets that only a claim name gave away stay in the claims.
        let claim_only = pass.found.difference(&others).cloned().collect();
        pass.compressed(capture);
        pass.collecting = false;
        let kept_out = |s: &str| kept.as_ref().is_some_and(|(t, f)| t.contains(s) || f.contains(s));
        // An app gets a short secret decoded, where it stays, so its longer encoded form stays too.
        let short = |s: &str| pass.alias.get(s).is_some_and(|s| s.len() < MIN_SPREAD);
        let found = pass.found.iter().filter(|s| s.len() >= MIN_SPREAD && !short(s));
        let found = found.filter(|s| !kept_out(s)).cloned().collect();
        pass.spread_all(found);
        if self.inbound {
            let req = &mut capture.request;
            pass.spread_http(&mut req.headers, &mut req.body);
            pass.known.text(&mut req.target);
            pass.request(req);
        }
        if let Some(response) = &mut capture.outcome.response {
            pass.spread_http(&mut response.headers, &mut response.body);
        }
        let effects = capture.effects.iter_mut().chain(&mut capture.boot);
        effects.chain(&mut capture.support).for_each(|effect| pass.effect(effect));
        let values = capture.ticks.values.values_mut().flatten();
        values.for_each(|value| pass.known.value(value));
        let known = pass.known_without(&claim_only);
        capture.ticks.auth.iter_mut().for_each(|value| known.value(value));
        pass.received(capture);
        pass.claims(&mut capture.ticks.auth);
        capture.kept_secrets = pass.kept(capture);
        self.leaving_text(&mut pass, capture);
        capture.split_job();
        pass.found
    }

    /// The error text and the assert reason reach Cloud and notices in clear.
    fn leaving_text(&self, pass: &mut Pass, capture: &mut Capture) {
        pass.found.append(&mut pass.inner);
        // Strings of protobuf messages leave only these texts, so a replay still compares with
        // the values that it got.
        let messages = protobuf::strings(capture);
        pass.unreadable |= messages.unreadable;
        let mut spread = messages.found;
        spread.extend(pass.found.iter().cloned());
        pass.spread_all(spread);
        let (error, reason) = (capture.outcome.error.as_mut(), &mut capture.outcome.capture_reason);
        let error = error.into_iter().flat_map(|e| [Some(&mut e.message), e.frame.as_mut()]);
        for text in error.flatten().chain(reason.as_mut()) {
            pass.known.text(text);
            pass.free(text);
        }
        // A frame is a place in the code and part of the fingerprint, so a short match is chance.
        let message = capture.outcome.error.as_mut().map(|e| &mut e.message);
        let texts = message.into_iter().chain(&mut capture.outcome.capture_reason);
        let found = pass.with_encodings(pass.found.clone());
        texts.for_each(|text| {
            // First, because a short secret can match a part of the hex by chance.
            self.patterns.mask_hex(&self.fields, text);
            mask_short(&found, text);
        });
        if pass.unreadable {
            mask_outcome(capture);
        }
    }

    /// Masks, in the error and the assert reason, the secrets of the compressed and protobuf
    /// bodies of a capture that an earlier version recorded without reading them. It changes nothing
    /// else.
    pub fn mask_unsearched(&self, capture: &mut Capture) {
        if !has_compressed(capture) && !protobuf::has_messages(capture) {
            return;
        }
        // With no random key no placeholder can be made, so the texts go whole.
        let Some(key) = crate::try_random() else {
            mask_outcome(capture);
            return;
        };
        let mut pass = Pass::new(self, key, BTreeSet::new());
        pass.compressed(capture);
        pass.collecting = false;
        pass.spread_all(pass.inner.clone());
        self.leaving_text(&mut pass, capture);
    }

    /// Masks the secrets of a free text that is only read, for example in a failure notice.
    pub fn text(&self, text: &mut String) {
        self.patterns.replace(&self.fields, text, Reader::Person, |_| MASK.to_owned());
        self.patterns.mask_read_only(&self.fields, text);
    }
}

/// Masks the error message and the assert reason whole.
fn mask_outcome(capture: &mut Capture) {
    let outcome = &mut capture.outcome;
    let message = outcome.error.as_mut().map(|e| &mut e.message);
    let texts = message.into_iter().chain(&mut outcome.capture_reason);
    texts.for_each(|text| UNREADABLE.clone_into(text));
}

fn inbound_text(req: &HttpRequest) -> String {
    let headers = req.headers.iter().map(|(_, v)| v.as_str());
    let body = req.body.as_text().unwrap_or_default();
    headers.chain([req.target.as_str(), body]).collect::<Vec<_>>().join("\n")
}
