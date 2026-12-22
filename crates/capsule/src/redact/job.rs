//! Redaction of job metadata, which has the shape of headers and the field names of JSON.

use super::{Pass, is_blocked_field};

impl Pass<'_> {
    /// Replaces the whole value of each entry whose name is a blocked field, such as `apiKey`.
    /// Blocked header names stay for the header rules.
    pub(super) fn metadata(&mut self, pairs: &mut [(String, String)]) {
        for (name, value) in pairs.iter_mut().filter(|(_, value)| !value.is_empty()) {
            let header = self.redactor.headers.contains(&name.to_ascii_lowercase());
            if !header && is_blocked_field(&self.redactor.fields, name) {
                *value = self.token(value);
            }
        }
    }
}
