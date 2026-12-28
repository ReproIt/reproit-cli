//! One redaction of one capture. The first pass finds the secrets. The second one replaces them.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use reproit_record::{Body, Capture, Effect, HttpRequest, JOB_METHOD, Reply};
use serde_json::Value;

use super::cookie::{blocked_header, cookie_field, is_cookie_field};
use super::encoded::encodings;
use super::fields::{blocked_fields, is_blocked_field, mask_pairs};
use super::known::Known;
use super::parts::{call_headers, messages, strings_mut};
use super::placeholder::placeholder;
use super::scan::Reader;
use super::spread::MIN_SPREAD;
use super::text::is_secret_name;
use super::{FIELDS, MASK, Redactor};
use crate::wire::compressed::{Decoded, MAX_CAPTURE_DECODED_BYTES, decode};
use crate::wire::http::{BodyKind, body_kind, percent_decode};
use crate::wire::json::{Raw, Scalar, edit_scalars, edit_values, requote};

/// One redaction of one capture: the key, the secrets found so far, and those to spread.
pub(super) struct Pass<'a> {
    pub(super) redactor: &'a Redactor,
    key: [u8; 32],
    /// The first pass finds the secrets and leaves each text as it is.
    pub(super) collecting: bool,
    pub(super) found: BTreeSet<String>,
    /// The placeholders given out, which a later rule must not take for a secret.
    issued: BTreeSet<String>,
    /// An encoded secret and its decoded form, which share one placeholder.
    pub(super) alias: BTreeMap<String, String>,
    /// Secrets inside a text that holds JSON, which stay there. The app can use that text as it is,
    /// so a rewrite would break replay. Only the texts that leave the sealed bytes lose them.
    pub(super) inner: BTreeSet<String>,
    pub(super) known: Known,
    /// A compressed body could not be read, so some of its secrets are not known.
    pub(super) unreadable: bool,
}

impl<'a> Pass<'a> {
    pub(super) fn new(redactor: &'a Redactor, key: [u8; 32], issued: BTreeSet<String>) -> Self {
        Self {
            redactor,
            key,
            collecting: true,
            found: BTreeSet::new(),
            issued,
            alias: BTreeMap::new(),
            inner: BTreeSet::new(),
            known: Known::default(),
            unreadable: false,
        }
    }
}

impl Pass<'_> {
    pub(super) fn request(&mut self, req: &mut HttpRequest) {
        if req.method == JOB_METHOD {
            self.metadata(&mut req.headers);
        }
        self.http(&mut req.headers, &mut req.body);
        self.query(&mut req.target);
        self.free(&mut req.target);
    }

    /// The response, and what replay gives the app besides the request: HTTP replies and
    /// recorded values.
    pub(super) fn received(&mut self, capture: &mut Capture) {
        if let Some(response) = &mut capture.outcome.response {
            self.http(&mut response.headers, &mut response.body);
        }
        let effects = capture.effects.iter_mut().chain(&mut capture.boot);
        for effect in effects.chain(&mut capture.support) {
            if let Reply::Http { headers, body, trailers, .. } = &mut effect.reply {
                self.http(headers, body);
                self.headers(trailers);
            }
        }
        capture.ticks.values.values_mut().flatten().for_each(|value| self.value(value));
    }

    /// The claims that `verify_auth` returned. The app compares them, and a name such as
    /// `authTokenType` does not say that its value is a secret, so a value under a blocked name
    /// stays in the claims. It still leaves every other part of the capture and every output.
    /// A secret pattern, and a field that the user configured, are replaced in the claims too.
    pub(super) fn claims(&mut self, claims: &mut [Value]) {
        let redactor = self.redactor;
        let users = &redactor.fields[FIELDS.len()..];
        for claim in claims {
            blocked_fields(users, claim, &mut |secret| self.token(secret));
            strings_mut(claim, &mut |text| self.free(text));
            if self.collecting {
                self.json(&mut claim.clone());
            }
        }
    }

    /// The secrets to spread, without `left`.
    pub(super) fn known_without(&mut self, left: &BTreeSet<String>) -> Known {
        let found = self.found.difference(left).filter(|s| s.len() >= MIN_SPREAD);
        let forms = self.with_encodings(found.cloned().collect());
        Known::new(self.tokens(forms))
    }

    /// Finds the secrets inside compressed bodies. The bytes stay as they are, so these secrets
    /// are `inner` ones: only the texts that leave the sealed bytes lose them.
    pub(super) fn compressed(&mut self, capture: &Capture) {
        let mut budget = MAX_CAPTURE_DECODED_BYTES;
        for (headers, body) in messages(capture) {
            let kind = body_kind(headers);
            match decode(headers, body, &mut budget) {
                Decoded::Bytes(bytes) if kind != BodyKind::Opaque => {
                    let text = String::from_utf8_lossy(&bytes).into_owned();
                    let mut reader = Pass::new(self.redactor, self.key, self.issued.clone());
                    reader.body(&mut Body::Text(text), kind == BodyKind::Form);
                    self.inner.append(&mut reader.found);
                    self.inner.append(&mut reader.inner);
                    self.alias.append(&mut reader.alias);
                }
                Decoded::Unreadable => self.unreadable = true,
                Decoded::Bytes(_) | Decoded::Plain => {}
            }
        }
    }

    pub(super) fn token(&mut self, secret: &str) -> String {
        if self.issued.contains(secret) {
            return secret.to_owned();
        }
        self.found.insert(secret.to_owned());
        if self.collecting {
            return secret.to_owned();
        }
        let token = placeholder(&self.key, secret);
        self.issued.insert(token.clone());
        token
    }

    /// The placeholder of a query or form value. The app decodes it, so the decoded value is the
    /// secret that later calls hold.
    fn pair_token(&mut self, raw: &str) -> String {
        self.encoded_token(raw, percent_decode(raw, true))
    }

    fn encoded_token(&mut self, raw: &str, secret: String) -> String {
        if secret == raw || self.issued.contains(raw) {
            return self.token(raw);
        }
        // The rule that found it first knows best what a `+` means.
        if self.collecting && self.alias.contains_key(raw) {
            return raw.to_owned();
        }
        let token = self.token(&secret);
        self.found.insert(raw.to_owned());
        self.alias.insert(raw.to_owned(), secret);
        if self.collecting { raw.to_owned() } else { token }
    }

    fn pairs(&mut self, text: &str) -> String {
        let fields = &self.redactor.fields;
        mask_pairs(fields, text, |raw| self.pair_token(raw))
    }

    fn query(&mut self, target: &mut String) {
        if let Some((path, query)) = target.split_once('?') {
            *target = format!("{path}?{}", self.pairs(query));
        }
    }

    fn headers(&mut self, headers: &mut [(String, String)]) {
        for (name, value) in headers {
            let name = name.to_ascii_lowercase();
            if self.redactor.headers.contains(&name) {
                *value = blocked_header(&name, value, &mut |secret| self.token(secret));
            } else {
                self.free(value);
            }
        }
    }

    /// Edits a JSON body in place, because an app can forward it as it is.
    fn body(&mut self, body: &mut Body, form: bool) {
        let Body::Text(text) = body else { return };
        if serde_json::from_str::<Value>(text).is_err() {
            // A JSON body under a form content type, as `curl -d` sends it, is JSON below.
            if form {
                *text = self.pairs(text);
            }
        } else if let Some(edited) = edit_values(text, |place, raw| self.field(place.field()?, raw))
        {
            *text = edited;
        }
        self.free(text);
    }

    /// The placeholder of a blocked field of a JSON body, as [`blocked_fields`] gives it.
    fn field(&mut self, name: &str, raw: &Raw) -> Option<String> {
        let fields = &self.redactor.fields;
        let cookie = is_cookie_field(name);
        if !cookie && !is_blocked_field(fields, name) {
            return None;
        }
        let raw = raw.text();
        let value: Value = serde_json::from_str(raw).ok()?;
        if cookie {
            return self.cookies(name, raw, value);
        }
        let mut one = Value::Object([(name.to_owned(), value)].into_iter().collect());
        self.json(&mut one).then(|| requote(raw, one[name].as_str().unwrap_or_default()))
    }

    /// A cookie field is a text, or a list or an object that keeps its layout.
    fn cookies(&mut self, field: &str, raw: &str, mut value: Value) -> Option<String> {
        if value.is_string() {
            return cookie_field(field, &mut value, &mut |s| self.token(s))
                .then(|| requote(raw, value.as_str().unwrap_or_default()));
        }
        edit_values(raw, |place, raw| {
            // Names go through the walk too, and only a value is a cookie.
            if raw.first() != b'"' || place.is_name {
                return None;
            }
            let mut value: Value = serde_json::from_str(raw.text()).ok()?;
            if place.field().is_none() {
                return cookie_field(field, &mut value, &mut |s| self.token(s))
                    .then(|| requote(raw.text(), value.as_str().unwrap_or_default()));
            }
            let text = value.as_str().filter(|text| !text.is_empty())?;
            Some(requote(raw.text(), &self.token(text)))
        })
    }

    fn json(&mut self, value: &mut Value) -> bool {
        let redactor = self.redactor;
        blocked_fields(&redactor.fields, value, &mut |secret| self.token(secret))
    }

    fn value(&mut self, value: &mut Value) {
        self.json(value);
        strings_mut(value, &mut |text| self.free(text));
    }

    pub(super) fn free(&mut self, text: &mut String) {
        let redactor = self.redactor;
        let edited = edit_scalars(text, |name, scalar| {
            let Scalar::Text(before) = scalar else { return None };
            let mut value = before.to_owned();
            if !value.is_empty() && name.is_some_and(|name| is_secret_name(&redactor.fields, name))
            {
                return Some(self.token(&value));
            }
            self.free(&mut value);
            (value != before).then_some(value)
        });
        if let Some(edited) = edited {
            // What the edit leaves: numbers and lists under a blocked name.
            if let Ok(mut inner) = serde_json::from_str::<Value>(&edited) {
                blocked_fields(&redactor.fields, &mut inner, &mut |secret| {
                    if !self.issued.contains(secret) {
                        self.inner.insert(secret.to_owned());
                    }
                    MASK.to_owned()
                });
            }
            *text = edited;
            return;
        }
        redactor.patterns.replace(&redactor.fields, text, Reader::App, |raw| {
            // In a URL, a `+` of a token stays or is encoded. It is never a space.
            self.encoded_token(raw, percent_decode(raw, false))
        });
    }

    /// `secrets` with the forms that an app or a driver writes in a URL or in JSON.
    pub(super) fn with_encodings(&mut self, mut secrets: BTreeSet<String>) -> BTreeSet<String> {
        for secret in secrets.clone() {
            // The forms of an encoded secret come from its decoded form.
            let known = self.alias.contains_key(&secret);
            for form in encodings(&secret).into_iter().filter(|_| !known) {
                if secrets.insert(form.clone()) {
                    self.alias.insert(form, secret.clone());
                }
            }
        }
        secrets
    }

    pub(super) fn spread_all(&mut self, secrets: BTreeSet<String>) {
        let issued: Vec<String> = secrets.iter().map(|s| self.placeholder(s)).collect();
        self.issued.extend(issued);
        let forms = self.with_encodings(secrets);
        self.known = Known::new(self.tokens(forms));
    }

    fn tokens(&self, forms: BTreeSet<String>) -> HashMap<String, String> {
        forms.into_iter().map(|form| (form.clone(), self.placeholder(&form))).collect()
    }

    /// The secrets, also short ones, that the exact parts of the redacted `capture` still hold.
    pub(super) fn kept(&mut self, capture: &mut Capture) -> BTreeMap<String, String> {
        let forms = self.with_encodings(self.found.clone());
        let known = Known::every(self.tokens(forms.clone()));
        let plain = |form| self.alias.get(form).map_or(form, String::as_str);
        known.kept(capture, plain, forms.iter())
    }

    /// The placeholder of a secret, or of the decoded form of an encoded one.
    fn placeholder(&self, secret: &str) -> String {
        placeholder(&self.key, self.alias.get(secret).map_or(secret, String::as_str))
    }

    pub(super) fn spread_http(&self, headers: &mut [(String, String)], body: &mut Body) {
        let kind = body_kind(headers);
        for (_, value) in headers {
            self.known.text(value);
        }
        if kind != BodyKind::Opaque {
            self.known.body(body);
        }
    }

    fn http(&mut self, headers: &mut [(String, String)], body: &mut Body) {
        let kind = body_kind(headers);
        self.headers(headers);
        if kind != BodyKind::Opaque {
            self.body(body, kind == BodyKind::Form);
        }
    }

    /// Spreads into every text field of the effect, places blocked outbound HTTP headers, and
    /// computes the key again, since a keyed field may now hold a placeholder.
    pub(super) fn effect(&mut self, effect: &mut Effect) {
        for headers in call_headers(&mut effect.call) {
            self.headers(headers);
            for (_, value) in headers.iter_mut() {
                self.known.text(value);
            }
        }
        self.known.call(&mut effect.call);
        if let Reply::Http { headers, body, trailers, .. } = &mut effect.reply {
            self.spread_http(headers, body);
            for (_, value) in trailers {
                self.known.text(value);
            }
        }
        effect.key = effect.call.key();
    }
}
