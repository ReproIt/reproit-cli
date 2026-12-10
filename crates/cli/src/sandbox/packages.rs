//! The folders that Node.js loads packages from, for a sandbox that grants reads by folder.

use std::path::{Path, PathBuf};
use std::{fs, io};

/// Each `node_modules` from `root` up to the filesystem root (a workspace app
/// uses the one at the repository root), and the real folder of each link in
/// them and in their `@scope` folders (pnpm, npm workspaces). A dangling link
/// is skipped: nothing can be read through it.
pub fn package_roots(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut roots = Vec::new();
    for dir in root.ancestors() {
        if let Some(modules) = real_dir(&dir.join("node_modules"))? {
            links(&modules, true, &mut roots)?;
            roots.push(modules);
        }
    }
    roots.sort();
    roots.dedup();
    Ok(roots)
}

fn links(modules: &Path, scopes: bool, roots: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(modules)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            roots.extend(real_dir(&entry.path())?);
        } else if scopes && kind.is_dir() && entry.file_name().to_string_lossy().starts_with('@') {
            links(&entry.path(), false, roots)?;
        }
    }
    Ok(())
}

/// The real folder at `path`, or `None` when no folder is there.
fn real_dir(path: &Path) -> io::Result<Option<PathBuf>> {
    match fs::canonicalize(path) {
        Ok(real) => Ok(real.is_dir().then_some(real)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests;
