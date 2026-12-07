//! `reproit::log::Layer` in the app's `tracing` subscriber, so an error log
//! makes a failure capture also when the app answers 200 (decision 235), and
//! `reproit::log::Mask` as the writer of its fmt output, so its log lines are
//! masked (decision 257).

use super::{CliError, Path, Regex, read_source, rust_files};
use crate::commands::init::has_feature;

const LAYER: &str = ".with(reproit::log::Layer)";
const MASK: &str = ".with_writer(|| reproit::log::Mask(std::io::stdout()))";
/// The fmt builders and layer that get the writer. One with its own writer
/// keeps it: the README says how to wrap it.
const FMT_FORMS: &str =
    r"\bfmt\(\)|\b(fmt::Subscriber|FmtSubscriber)::builder\(\)|\bfmt::layer\(\)";
/// The starts of the subscriber forms that init edits.
const FORMS: &str = concat!(
    r"\bregistry\(\)|\bfmt\(\)|\b(fmt::Subscriber|FmtSubscriber)::builder\(\)",
    r"|\bfmt::(try_)?init\(\)|\bsubscriber::set_global_default\("
);
/// `fmt::init()` as a builder. It reads `RUST_LOG` as `fmt::init()` does: with
/// an `EnvFilter` when the app turns on `env-filter`, else as `Targets`.
const FMT_ENV: &str =
    "fmt().with_env_filter(tracing_subscriber::EnvFilter::from_default_env()).finish()";
const FMT_TARGETS: &str = "fmt().with_max_level(tracing_subscriber::filter::LevelFilter::TRACE)\
    .finish().with(std::env::var(\"RUST_LOG\").ok().and_then(|v| v.parse().ok()).unwrap_or_else(\
    || tracing_subscriber::filter::Targets::new().with_default(\
    tracing_subscriber::filter::LevelFilter::INFO)))";

/// Adds the layer to the first subscriber in `src` that has one of `FORMS`.
/// False when no file has one.
pub(super) fn add(
    copy: &Path,
    manifest: &str,
    edit: &mut impl FnMut(&str, Option<String>) -> Result<(), CliError>,
) -> Result<bool, CliError> {
    let env_filter = has_feature(manifest, "tracing-subscriber", "env-filter");
    for rel in rust_files(&copy.join("src"), "src")? {
        let text = read_source(&copy.join(&rel))?;
        let done = text.contains("reproit::log::Layer");
        let layered = (!done).then(|| with_layer(&text, env_filter)).flatten();
        if done || layered.is_some() {
            let masked = with_mask(layered.as_deref().unwrap_or(&text));
            return edit(&rel.to_string_lossy(), masked.or(layered)).map(|()| true);
        }
    }
    Ok(false)
}

/// `text` with the layer in its first subscriber of `FORMS`, and with the
/// traits that the edit calls in scope.
fn with_layer(text: &str, env_filter: bool) -> Option<String> {
    let edit = |found: regex::Match<'_>| {
        let (start, form) = (found.start(), found.as_str());
        if let Some(init) = form.strip_prefix("fmt::").filter(|f| f.ends_with("init()")) {
            let fmt = if env_filter { FMT_ENV } else { FMT_TARGETS };
            return Some((start, found.end(), format!("{fmt}{LAYER}.{init}"), true));
        }
        if form.ends_with('(') {
            // The layer goes on the argument, before a trailing comma.
            let mut depth = 1_usize;
            let close = found.end()
                + text[found.end()..].find(|c| {
                    depth = depth + usize::from(c == '(') - usize::from(c == ')');
                    depth == 0
                })?;
            let argument = text[found.end()..close].trim_end().trim_end_matches(',');
            let at = found.end() + argument.trim_end().len();
            return Some((at, at, LAYER.to_owned(), false));
        }
        // A chain up to `.init()` or `.try_init()` in the same statement.
        let statement = text[start..].split(';').next().unwrap_or_default();
        let ends = [".init()", ".try_init()"].map(|end| statement.find(end));
        let at = start + ends.into_iter().flatten().min()?;
        let built = form == "registry()" || text[..at].trim_end().ends_with(".finish()");
        let finish = if built { "" } else { ".finish()" };
        // The line break and indent before `.init()` repeat after the layer.
        let space = &text[text[..at].trim_end().len()..at];
        Some((at, at, format!("{finish}{LAYER}{space}"), true))
    };
    let (start, end, new, inits) = Regex::new(FORMS).ok()?.find_iter(text).find_map(edit)?;
    let text = format!("{}{new}{}", &text[..start], &text[end..]);
    // `.with` needs `SubscriberExt`, and `.init()` needs `SubscriberInitExt`.
    let has = |name| text.contains(name);
    if has("prelude::*") || has("SubscriberExt") && (!inits || has("SubscriberInitExt")) {
        return Some(text);
    }
    let header = text.split_inclusive('\n').take_while(|line| {
        let line = line.trim();
        line.is_empty() || line.starts_with("//") || line.starts_with("#!")
    });
    let (head, tail) = text.split_at(header.map(str::len).sum::<usize>());
    Some(format!("{head}use tracing_subscriber::prelude::*;\n{tail}"))
}

/// `text` with `MASK` after its first fmt builder or layer, unless the text
/// has it or the statement sets its own writer.
fn with_mask(text: &str) -> Option<String> {
    if text.contains("reproit::log::Mask") {
        return None;
    }
    let found = Regex::new(FMT_FORMS).ok()?.find(text)?;
    let statement = text[found.end()..].split(';').next().unwrap_or_default();
    if statement.contains(".with_writer(") {
        return None;
    }
    let at = found.end();
    Some(format!("{}{MASK}{}", &text[..at], &text[at..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRELUDE: &str = "use tracing_subscriber::prelude::*;\n";

    fn main_with(body: &str) -> String {
        format!("use std::io;\n\nfn main() {{\n    reproit::init!();\n    {body}\n}}\n")
    }

    /// Trial 19: the app set up `fmt()` with no layer, so its error logs
    /// made no failure capture.
    #[test]
    fn the_fmt_builder_of_trial_19_gets_the_layer_and_the_prelude() {
        let out = with_layer(&main_with("tracing_subscriber::fmt().init();"), false);
        let layered = "tracing_subscriber::fmt().finish().with(reproit::log::Layer).init();";
        assert_eq!(out.unwrap(), format!("{PRELUDE}{}", main_with(layered)));
    }

    #[test]
    fn a_builder_with_options_keeps_them_and_its_lines() {
        let text = "fn main() {\n    tracing_subscriber::fmt()\n        .with_target(false)\n        \
                    .try_init()\n        .ok();\n}\n";
        let out = with_layer(text, false).unwrap();
        let layered = ".with_target(false)\n        .finish().with(reproit::log::Layer)\n        \
                       .try_init()\n";
        assert!(out.starts_with(PRELUDE) && out.contains(layered), "{out}");
        // A builder that ends in `finish()` gets no second one.
        let finished = "fn f() { tracing_subscriber::fmt::Subscriber::builder().finish().init(); }";
        let out = with_layer(finished, false).unwrap();
        assert!(
            out.contains("builder().finish().with(reproit::log::Layer).init()"),
            "{out}"
        );
    }

    /// `fmt::init()` reads `RUST_LOG`, and its replacement does too.
    #[test]
    fn fmt_init_becomes_a_builder_that_reads_rust_log() {
        let text = main_with("tracing_subscriber::fmt::init();");
        let out = with_layer(&text, true).unwrap();
        let layered = format!("tracing_subscriber::{FMT_ENV}{LAYER}.init();");
        assert_eq!(out, format!("{PRELUDE}{}", main_with(&layered)));
        let text = main_with("let _ = tracing_subscriber::fmt::try_init();");
        let out = with_layer(&text, false).unwrap();
        let layered = format!("_ = tracing_subscriber::{FMT_TARGETS}{LAYER}.try_init();");
        assert!(out.contains(&layered), "{out}");
    }

    /// The registry form has its imports: init adds none.
    #[test]
    fn a_registry_chain_gets_the_layer_before_init() {
        let imports = "use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};\n";
        let text = format!("{imports}fn main() {{ registry().with(fmt::layer()).init(); }}\n");
        let layered = ".with(fmt::layer()).with(reproit::log::Layer).init();";
        let out = with_layer(&text, false).unwrap();
        assert_eq!(out, text.replace(".with(fmt::layer()).init();", layered));
    }

    /// `set_global_default` needs only `SubscriberExt`. The prelude goes after
    /// the inner doc and attributes.
    #[test]
    fn the_subscriber_of_set_global_default_gets_the_layer() {
        let text = "//! App.\n#![forbid(unsafe_code)]\n\nuse std::io;\nfn main() {\n    let s = \
                    FmtSubscriber::builder().finish();\n    \
                    tracing::subscriber::set_global_default(\n        s,\n    )\n    .unwrap();\n}\n";
        let out = with_layer(text, false).unwrap();
        let header = "//! App.\n#![forbid(unsafe_code)]\n\n";
        assert!(
            out.starts_with(&format!("{header}{PRELUDE}use std::io;")),
            "{out}"
        );
        assert!(
            out.contains("(\n        s.with(reproit::log::Layer),\n    )"),
            "{out}"
        );
        let explicit = format!("use tracing_subscriber::layer::SubscriberExt;\n{text}");
        assert!(!with_layer(&explicit, false).unwrap().contains(PRELUDE));
    }

    #[test]
    fn other_forms_and_files_with_the_layer_are_left_alone() {
        let dispatch = "fn main() { tracing::dispatcher::set_global_default(d).unwrap(); }";
        assert_eq!(with_layer(dispatch, false), None);
        assert_eq!(
            with_layer("fn f() { let s = fmt().finish(); }", false),
            None
        );
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        let main = format!("fn main() {{ fmt(){MASK}.with(reproit::log::Layer).init(); }}\n");
        std::fs::write(dir.path().join("src/main.rs"), main).unwrap();
        let mut edits = Vec::new();
        // A call with no text writes nothing.
        let mut edit = |_: &str, text: Option<String>| {
            edits.extend(text);
            Ok(())
        };
        assert!(add(dir.path(), "", &mut edit).unwrap());
        assert_eq!(edits, Vec::<String>::new());
    }

    /// Decision 257: the fmt output gets the writer that masks each line, also
    /// in a file that has the layer from an earlier init.
    #[test]
    fn the_fmt_output_gets_the_mask_writer_unless_it_has_its_own() {
        let layered = with_layer(&main_with("tracing_subscriber::fmt().init();"), false);
        let out = with_mask(&layered.unwrap()).unwrap();
        let line =
            format!("tracing_subscriber::fmt(){MASK}.finish().with(reproit::log::Layer).init();");
        assert!(out.contains(&line), "{out}");
        let registry =
            "fn main() { registry().with(fmt::layer()).with(reproit::log::Layer).init(); }";
        let out = with_mask(registry).unwrap();
        assert!(out.contains(&format!(".with(fmt::layer(){MASK})")), "{out}");
        let own = "fn main() { fmt().with_writer(std::io::stderr).finish().init(); }";
        assert_eq!(with_mask(own), None);
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        let main = "fn main() { fmt().with(reproit::log::Layer).init(); }\n";
        std::fs::write(dir.path().join("src/main.rs"), main).unwrap();
        let mut edits = Vec::new();
        let mut edit = |_: &str, text: Option<String>| {
            edits.extend(text);
            Ok(())
        };
        assert!(add(dir.path(), "", &mut edit).unwrap());
        let masked = format!("fn main() {{ fmt(){MASK}.with(reproit::log::Layer).init(); }}\n");
        assert_eq!(edits, [masked]);
    }
}
