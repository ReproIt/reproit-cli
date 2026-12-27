//! The `.env` files in the folder of the app. A loader in the app (dotenv, Next.js,
//! pydantic-settings) leaves a variable that is set already, so replay reads the files first.
//! Values never go to a log or a message.

use std::io::Read;
use std::path::Path;

const MAX_FILES: usize = 32;
const MAX_BYTES: u64 = 1024 * 1024;
/// Files that no app loads.
const TEMPLATES: &[&str] = &[".example", ".sample", ".template", ".dist"];

/// The variables in `.env.local`, `.env`, and then each other `.env.*` file of `dir`.
#[must_use]
pub fn read(dir: &Path) -> Vec<(String, String)> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name == ".env" || name.starts_with(".env."))
        .filter(|name| !TEMPLATES.iter().any(|end| name.ends_with(end)))
        .collect();
    names.sort_by_key(|name| (name != ".env.local", name.clone()));
    let mut all = Vec::new();
    for (i, name) in names.iter().enumerate() {
        let path = dir.join(name);
        // A named pipe would block.
        if !path.is_file() {
            continue;
        }
        let mut bytes = Vec::new();
        let file = std::fs::File::open(&path);
        let read = file.and_then(|file| file.take(MAX_BYTES + 1).read_to_end(&mut bytes));
        if i >= MAX_FILES || read.map_or(true, |len| len as u64 > MAX_BYTES) {
            eprintln!(
                "reproit: replay cannot read {name} (at most {MAX_FILES} files of 1 MiB), so a \
                 queue server that only this file names stays reachable"
            );
            continue;
        }
        all.extend(parse(&String::from_utf8_lossy(&bytes)));
    }
    all
}

/// The assignments of one file. Quotes can span lines. References to variables stay as they are.
#[must_use]
pub fn parse(text: &str) -> Vec<(String, String)> {
    let mut rest = text.trim_start_matches('\u{feff}');
    let mut vars = Vec::new();
    while !rest.is_empty() {
        let (line, after) = rest.split_once('\n').unwrap_or((rest, ""));
        let start = rest;
        rest = after;
        let Some(at) = line.find(['=', ':']) else { continue };
        let name = line[..at].trim();
        let name = name.strip_prefix("export ").unwrap_or(name).trim();
        let word = |c: char| c.is_ascii_alphanumeric() || "_.-".contains(c);
        if name.is_empty() || !name.chars().all(word) {
            continue;
        }
        let value = line[at + 1..].trim();
        let quote = value.chars().next().filter(|c| "\"'`".contains(*c));
        let quoted = quote.and_then(|quote| {
            let open = at + 1 + start[at + 1..].find(quote)? + 1;
            let len = start[open..].find(quote)?;
            Some((&start[open..open + len], &start[open + len + 1..]))
        });
        let value = if let Some((value, after)) = quoted {
            rest = after.split_once('\n').map_or("", |(_, next)| next);
            value
        } else {
            let comment = value.find(" #").or_else(|| value.find("\t#"));
            value[..comment.unwrap_or(value.len())].trim_end()
        };
        vars.push((name.to_owned(), value.to_owned()));
    }
    vars
}
