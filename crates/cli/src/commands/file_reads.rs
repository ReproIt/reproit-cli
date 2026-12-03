//! File reads in app code, for `reproit init --check`. No SDK records a file
//! read, so a value that the app reads from a file (a mounted secret, a
//! config file) is not in the capture. Replay then reads the file of the
//! replay machine, or fails when it is not there. The scan is a line search,
//! not a parse: it finds the common calls and their imports, and it is
//! bounded by the file count, the file size, and the number of findings.

use std::path::{Path, PathBuf};

use serde::Serialize;

/// More files than a large service has outside its dependencies.
const MAX_FILES: usize = 5_000;
/// A source file larger than this is generated or bundled code.
const MAX_FILE_BYTES: u64 = 1 << 20;
const MAX_DEPTH: usize = 16;
/// After this many, the report gives only the count.
pub const MAX_FINDINGS: usize = 50;
pub const ADVICE: [&str; 2] = [
    "Replay does not record file reads. It reads the file on the replay machine, or fails.",
    "Read secrets and config from environment variables, or ship the file with the app.",
];

/// Directories with no app code, or with test code only.
const SKIPPED_DIRS: &[&str] = &[
    "node_modules",
    "target",
    "dist",
    "build",
    "coverage",
    "test",
    "tests",
    "__tests__",
    "spec",
    "benches",
    "fixtures",
];
const NODE_EXTENSIONS: &[&str] = &["js", "mjs", "cjs", "ts", "mts", "cts", "jsx", "tsx"];
/// Node.js read calls. Each must be followed by `(` or be in an import.
const NODE_READS: &[&str] = &[
    "readFileSync",
    "readFile",
    "createReadStream",
    "readdirSync",
    "readdir",
    "openSync",
];
const NODE_MODULES: &[&str] = &["\"fs\"", "'fs'", "\"fs/promises\"", "'fs/promises'"];
/// Rust reads. `fs::read` also covers `read_to_string` and `read_dir`, in
/// `std::fs` and `tokio::fs`, as a call or in a `use`.
const RUST_READS: &[&str] = &["fs::read", "File::open("];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Language {
    Node,
    Rust,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct FileRead {
    /// The path from the project directory, with `/`.
    pub file: String,
    pub line: usize,
    /// The call or import that reads a file.
    pub call: String,
}

#[derive(Debug, Default, Serialize)]
pub struct Scan {
    pub reads: Vec<FileRead>,
    /// Reads found after `MAX_FINDINGS`.
    pub more: usize,
    /// The scan stopped at `MAX_FILES`.
    pub truncated: bool,
}

/// Finds file reads in the app source under `dir`, outside test code.
pub fn scan(dir: &Path) -> Scan {
    let language = if dir.join("Cargo.toml").is_file() {
        Language::Rust
    } else {
        Language::Node
    };
    let mut scan = Scan::default();
    let files = source_files(dir, language, &mut scan.truncated);
    for path in files {
        let Some(text) = read_small(&path) else {
            continue;
        };
        let file = path.strip_prefix(dir).unwrap_or(&path);
        let file = file.to_string_lossy().replace('\\', "/");
        for (line, call) in reads_in(&text, language) {
            if scan.reads.len() < MAX_FINDINGS {
                let file = file.clone();
                scan.reads.push(FileRead { file, line, call });
            } else {
                scan.more += 1;
            }
        }
    }
    scan
}

/// The source files of `language` under `dir`, sorted, without symlinks,
/// hidden directories, and the directories in `SKIPPED_DIRS`.
fn source_files(dir: &Path, language: Language, truncated: &mut bool) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), 0)];
    while let Some((current, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries.into_iter().rev() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() && depth < MAX_DEPTH && !skipped_dir(&name) {
                stack.push((entry.path(), depth + 1));
            } else if kind.is_file() && is_app_source(&name, language) {
                if files.len() == MAX_FILES {
                    *truncated = true;
                    files.sort();
                    return files;
                }
                files.push(entry.path());
            }
        }
    }
    files.sort();
    files
}

fn skipped_dir(name: &str) -> bool {
    name.starts_with('.') || SKIPPED_DIRS.contains(&name)
}

fn is_app_source(name: &str, language: Language) -> bool {
    let Some((stem, extension)) = name.rsplit_once('.') else {
        return false;
    };
    match language {
        // A build script reads files at build time, not in the app.
        Language::Rust => extension == "rs" && name != "build.rs",
        Language::Node => {
            let test = [".test", ".spec", ".d"]
                .iter()
                .any(|end| stem.ends_with(end));
            NODE_EXTENSIONS.contains(&extension) && !test
        }
    }
}

/// The text of a file up to `MAX_FILE_BYTES`. A larger file or one that is
/// not UTF-8 is skipped.
fn read_small(path: &Path) -> Option<String> {
    let size = std::fs::metadata(path).ok()?.len();
    if size > MAX_FILE_BYTES {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

/// Each line (from 1) with a file read, and the call it found. A Rust file
/// ends at its `#[cfg(test)]` module, as the test module comes last.
fn reads_in(text: &str, language: Language) -> Vec<(usize, String)> {
    let mut found = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let code = line.trim_start();
        if code.starts_with("//") || code.starts_with('*') || code.starts_with("/*") {
            continue;
        }
        if language == Language::Rust && code.starts_with("#[cfg(test)]") {
            break;
        }
        let call = match language {
            Language::Rust => RUST_READS
                .iter()
                .find(|read| code.contains(**read))
                .copied(),
            Language::Node => node_read(code),
        };
        if let Some(call) = call {
            found.push((index + 1, call.trim_end_matches('(').to_owned()));
        }
    }
    found
}

/// A Node.js read call on the line, as `name(`, or a read name in an import
/// or `require` of `fs` or `fs/promises`, also with the `node:` prefix.
fn node_read(line: &str) -> Option<&'static str> {
    let line = line.replace("node:", "");
    let imports_fs = NODE_MODULES.iter().any(|module| line.contains(module));
    NODE_READS.iter().copied().find(|name| {
        line.match_indices(name).any(|(at, _)| {
            let before = line[..at].chars().next_back();
            let after = line[at + name.len()..].chars().next();
            let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
            !word(before) && !word(after) && (after == Some('(') || imports_fs)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, text: &str) {
        std::fs::create_dir_all(dir.join(name).parent().unwrap()).unwrap();
        std::fs::write(dir.join(name), text).unwrap();
    }

    fn found(scan: &Scan) -> Vec<String> {
        let line = |r: &FileRead| format!("{}:{} {}", r.file, r.line, r.call);
        scan.reads.iter().map(line).collect()
    }

    #[test]
    fn node_reads_and_their_imports_are_found_outside_tests() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "package.json", "{}");
        let server = "import { readFileSync } from \"node:fs\";\n\
            const key = readFileSync('/run/secrets/merchant_key', 'utf8');\n\
            // readFileSync('/commented')\n\
            const a = fs.readFile(path, cb);\n\
            const b = await fsp.readFile(path);\n\
            const s = fs.createReadStream(path);\n\
            const { readdir } = require('fs/promises');\n\
            const c = myreadFile(path);\n\
            const d = config.readFileSyncLater;\n\
            const e = readFile;\n";
        write(dir.path(), "src/server.js", server);
        write(dir.path(), "src/server.test.ts", "readFileSync('x');\n");
        write(dir.path(), "test/helper.ts", "readFileSync('x');\n");
        write(
            dir.path(),
            "node_modules/pg/index.js",
            "readFileSync('x');\n",
        );
        write(dir.path(), ".cache/a.js", "readFileSync('x');\n");
        write(
            dir.path(),
            "src/types.d.ts",
            "readFileSync(path: string): string;\n",
        );
        let scan = scan(dir.path());
        assert_eq!(
            found(&scan),
            [
                "src/server.js:1 readFileSync",
                "src/server.js:2 readFileSync",
                "src/server.js:4 readFile",
                "src/server.js:5 readFile",
                "src/server.js:6 createReadStream",
                "src/server.js:7 readdir",
            ]
        );
        assert_eq!((scan.more, scan.truncated), (0, false));
    }

    #[test]
    fn rust_reads_are_found_outside_build_scripts_and_test_modules() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "Cargo.toml", "[package]\nname = \"app\"\n");
        let main = "use std::fs::read_to_string;\n\
            fn main() {\n\
            let key = std::fs::read_to_string(\"/run/secrets/key\").unwrap();\n\
            let file = File::open(path)?;\n\
            let data = tokio::fs::read(path).await?;\n\
            std::fs::write(path, data)?;\n\
            }\n\
            #[cfg(test)]\n\
            mod tests { fn t() { std::fs::read(\"x\").unwrap(); } }\n";
        write(dir.path(), "src/main.rs", main);
        write(
            dir.path(),
            "build.rs",
            "fn main() { std::fs::read(\"x\"); }\n",
        );
        write(dir.path(), "tests/it.rs", "std::fs::read(\"x\");\n");
        write(
            dir.path(),
            "target/debug/build/out.rs",
            "std::fs::read(\"x\");\n",
        );
        // A Rust project is scanned for Rust only.
        write(dir.path(), "web/app.js", "readFileSync('x');\n");
        assert_eq!(
            found(&scan(dir.path())),
            [
                "src/main.rs:1 fs::read",
                "src/main.rs:3 fs::read",
                "src/main.rs:4 File::open",
                "src/main.rs:5 fs::read",
            ]
        );
    }

    #[test]
    fn the_scan_is_bounded_by_findings_file_size_and_file_count() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "package.json", "{}");
        let many = "readFileSync('x');\n".repeat(MAX_FINDINGS + 7);
        write(dir.path(), "a.js", &many);
        let mut large = "readFileSync('x');\n".to_owned();
        large.push_str(&" ".repeat(usize::try_from(MAX_FILE_BYTES).unwrap()));
        write(dir.path(), "b.js", &large);
        let scan = scan(dir.path());
        assert_eq!((scan.reads.len(), scan.more), (MAX_FINDINGS, 7));
        assert!(scan.reads.iter().all(|read| read.file == "a.js"));
        // At the file count limit the scan stops and says so.
        for index in 0..=MAX_FILES {
            write(dir.path(), &format!("many/{index}.js"), "");
        }
        let mut truncated = false;
        let files = source_files(dir.path(), Language::Node, &mut truncated);
        assert_eq!((files.len(), truncated), (MAX_FILES, true));
        let mut truncated = false;
        std::fs::remove_file(dir.path().join("many/0.js")).unwrap();
        std::fs::remove_file(dir.path().join("a.js")).unwrap();
        std::fs::remove_file(dir.path().join("b.js")).unwrap();
        let files = source_files(dir.path(), Language::Node, &mut truncated);
        assert_eq!((files.len(), truncated), (MAX_FILES, false));
    }
}
