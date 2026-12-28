//! The type name of an error in an exported file.

use super::scrubber::Scrubber;

/// Error types of the language runtimes. They are public words, never data of a user.
const RUNTIME_ERRORS: [&str; 16] = [
    "Error",
    "TypeError",
    "RangeError",
    "ReferenceError",
    "SyntaxError",
    "AssertionError",
    "ValueError",
    "KeyError",
    "AttributeError",
    "IndexError",
    "RuntimeError",
    "ZeroDivisionError",
    "java.lang.IllegalStateException",
    "java.lang.NullPointerException",
    "System.InvalidOperationException",
    "System.NullReferenceException",
];

impl Scrubber {
    /// The type name of an error. With its namespace, such as `System.TimeoutException`, it has
    /// the shape of a host name, and a replay of another type is another failure.
    pub fn error_kind(&mut self, kind: &str) -> String {
        let parts: Vec<&str> = kind.split(['.', '+']).collect();
        let class = parts.last().is_some_and(|p| p.ends_with("Exception") || p.ends_with("Error"));
        // A type name comes from the code: `TypeError`, `app.Work$Failure`, `runtime.errorString`.
        // Another error of another type is another failure, so the file keeps the type.
        let names: Vec<&str> =
            kind.trim_start_matches('*').split(['.', '+', '$']).filter(|p| !p.is_empty()).collect();
        // `PSQLException` has the capitals of an ID, and its ending says that it is a class.
        let is_part = |at: usize, part: &str| {
            let suffixed = class && at + 1 == names.len();
            self.is_name(part) || suffixed && self.is_name(&part.to_ascii_lowercase())
        };
        let code = !names.is_empty() && names.iter().enumerate().all(|(at, p)| is_part(at, p));
        let typed = names.last().is_some_and(|p| p.bytes().any(|b| b.is_ascii_uppercase()));
        let dotted = names.len() > 1 && typed;
        // A value of the capture stays a value, whatever its shape.
        // An app often answers with the type name, so a name of the runtime stays also then.
        let data = !RUNTIME_ERRORS.contains(&kind) && self.texts.contains(&kind.to_lowercase());
        if code && (class || dotted) && !data {
            return kind.to_owned();
        }
        self.name(kind)
    }
}
