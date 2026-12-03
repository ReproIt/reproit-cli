//! The function of an app frame, for the error group (decision 178). Rust
//! gives a panic, `fail`, and a log event only a file and a line, and the
//! line moves with any edit above it. The function comes from a backtrace of
//! the current thread: the frame at the same file and line names it.
//!
//! A build with no line tables (the release default) has no file or line
//! in its backtrace. The function is then empty, and the group falls back to
//! the file. `debug = "line-tables-only"` in `[profile.release]` gives it.
//!
//! A backtrace costs about a millisecond, so the name is kept per site, for
//! at most `SITES` sites. A site always has the same function in one build.

use std::backtrace::Backtrace;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

/// Sites whose function is kept. When full, all are forgotten.
const SITES: usize = 1_024;
/// A longer name is cut, so a generic type cannot make a key unbounded.
const FUNCTION_CHARS: usize = 200;

type Site = (String, u32);

static NAMES: LazyLock<Mutex<HashMap<Site, String>>> = LazyLock::new(Mutex::default);

/// The function that holds `file:line` on the current thread's stack, or an
/// empty string when the backtrace does not name it.
pub(crate) fn function_at(file: &str, line: u32) -> String {
    let site = (file.to_owned(), line);
    if let Some(name) = NAMES
        .lock()
        .ok()
        .and_then(|names| names.get(&site).cloned())
    {
        return name;
    }
    let name = find(&Backtrace::force_capture().to_string(), file, line);
    if let Ok(mut names) = NAMES.lock() {
        remember(&mut names, site, name.clone());
    }
    name
}

fn remember(names: &mut HashMap<Site, String>, site: Site, name: String) {
    if names.len() >= SITES {
        names.clear();
    }
    names.insert(site, name);
}

/// The symbol of the first frame of `trace` (the text of a std backtrace)
/// at `file:line`.
fn find(trace: &str, file: &str, line: u32) -> String {
    let mut symbol = None;
    for text in trace.lines().map(str::trim) {
        if let Some(location) = text.strip_prefix("at ") {
            if let Some(name) = symbol
                && same_place(location, file, line)
            {
                return clean(name);
            }
        } else if let Some((index, name)) = text.split_once(": ")
            && !index.is_empty()
            && index.bytes().all(|b| b.is_ascii_digit())
        {
            symbol = Some(name);
        }
    }
    String::new()
}

/// `location` is `path:line:column`. The backtrace prints a path relative to
/// the working directory, and `file!()` one relative to the workspace, so
/// either may end with the other.
fn same_place(location: &str, file: &str, line: u32) -> bool {
    let mut parts = location.rsplitn(3, ':');
    let (Some(_column), Some(at), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    if at.parse::<u32>().ok() != Some(line) {
        return false;
    }
    let path = path.replace('\\', "/");
    let file = file.replace('\\', "/");
    let (path, file) = (path.trim_start_matches("./"), file.trim_start_matches("./"));
    let ends = |long: &str, short: &str| long == short || long.ends_with(&format!("/{short}"));
    ends(path, file) || ends(file, path)
}

/// The symbol without its hash and closure parts, so an async handler and
/// its body name the same function.
fn clean(symbol: &str) -> String {
    let mut name = symbol;
    if let Some((head, hash)) = name.rsplit_once("::h")
        && hash.len() == 16
        && hash.bytes().all(|b| b.is_ascii_hexdigit())
    {
        name = head;
    }
    // `{{closure}}` in the legacy form, `{closure#0}` in the v0 form.
    while let Some((head, last)) = name.rsplit_once("::")
        && last.starts_with('{')
        && last.ends_with('}')
    {
        name = head;
    }
    name.chars().take(FUNCTION_CHARS).collect()
}

#[cfg(test)]
mod tests {
    use reproit_record::ErrorIdentity;

    use super::*;

    /// The same error in one function, before and after an edit above it.
    #[inline(never)]
    fn place_order() -> [(u32, String); 2] {
        let first = (line!(), function_at(file!(), line!()));
        // The edit above the error.
        let moved = (line!(), function_at(file!(), line!()));
        [first, moved]
    }

    #[test]
    fn a_moved_line_keeps_the_function_and_the_group() {
        let identities = place_order().map(|(line, function)| ErrorIdentity {
            error_type: "panic".into(),
            frame: format!("{}:{line}", file!()),
            function,
            route: "POST /orders".into(),
            message: String::new(),
        });
        let [first, moved] = &identities;
        assert!(
            first.function.ends_with("function::tests::place_order"),
            "{first:?}"
        );
        assert_eq!(first.function, moved.function);
        assert_ne!(first.frame, moved.frame);
        assert_eq!(first.key(), moved.key());
        assert_eq!(function_at("src/nowhere.rs", 1), "");
    }

    #[test]
    fn a_trace_is_read_by_file_and_line() {
        let trace = "   0: std::backtrace::Backtrace::force_capture\n\
                     \x20            at /rustc/abc/library/std/src/backtrace.rs:331:13\n\
                     \x20  1: todo::routes::create::{{closure}}::{{closure}}::h0123456789abcdef\n\
                     \x20            at ./src/routes.rs:93:9\n\
                     \x20  2: todo::main\n\
                     \x20            at ./src/main.rs:5:1\n\
                     \x20  3: <todo::Jobs>::run::{closure#0}::{closure#1}\n\
                     \x20            at ./src/jobs.rs:7:3\n";
        let at = |file: &str, line: u32| find(trace, file, line);
        assert_eq!(at("src/routes.rs", 93), "todo::routes::create");
        assert_eq!(
            at("examples/todo/src/routes.rs", 93),
            "todo::routes::create"
        );
        assert_eq!(at("C:\\app\\src\\main.rs", 5), "todo::main");
        assert_eq!(at("src/jobs.rs", 7), "<todo::Jobs>::run");
        assert_eq!(at("src/routes.rs", 94), "");
        assert_eq!(at("outes.rs", 93), "");
        assert_eq!(at("", 93), "");
    }

    #[test]
    fn a_long_name_is_cut() {
        let long = format!("a::{}", "b".repeat(FUNCTION_CHARS * 2));
        assert_eq!(clean(&long).chars().count(), FUNCTION_CHARS);
        assert_eq!(clean("x::y"), "x::y");
        assert_eq!(clean("x::h12"), "x::h12");
    }

    #[test]
    fn the_site_cache_is_bounded() {
        let mut names = HashMap::new();
        for line in 0..u32::try_from(SITES).unwrap() {
            remember(&mut names, ("a.rs".into(), line), String::new());
        }
        assert_eq!(names.len(), SITES);
        remember(&mut names, ("a.rs".into(), u32::MAX), "f".into());
        assert_eq!(names.len(), 1);
    }
}
