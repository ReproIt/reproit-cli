//! Decision 230: the README Rust blocks compile as doctests of this crate
//! (`Readmes` in `src/lib.rs`). Rustdoc skips a block marked `ignore` or
//! tagged with another language, so this test checks that each Rust block is
//! compiled and that the README has one.

use std::path::Path;

/// The info string of each fenced code block in `text`.
fn fences(text: &str) -> Vec<String> {
    let (mut infos, mut open) = (Vec::new(), false);
    for line in text.lines().map(str::trim_start) {
        if let Some(info) = line.strip_prefix("```") {
            if !open {
                infos.push(info.trim().to_owned());
            }
            open = !open;
        }
    }
    assert!(!open, "a code block has no end");
    infos
}

#[test]
fn every_readme_rust_block_is_compiled() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut rust = 0;
    for readme in ["README.md", "examples/README.md"] {
        let text = std::fs::read_to_string(root.join(readme)).unwrap();
        for info in fences(&text) {
            let language = info.split([',', ' ']).next().unwrap_or_default();
            assert!(
                !language.is_empty(),
                "{readme}: a code block has no language"
            );
            if language.eq_ignore_ascii_case("rust") || language == "rs" {
                assert!(
                    matches!(info.as_str(), "rust" | "rust,no_run"),
                    "{readme}: the block ```{info} is not compiled. Use rust or rust,no_run"
                );
                rust += 1;
            }
        }
    }
    assert!(rust > 0, "the README shows no Rust code");
}
