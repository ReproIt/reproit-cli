//! The folders that Node.js and Python load code from, for a sandbox that grants reads by folder.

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

/// The real folders that the Python environment of `program` loads code from, in the Windows
/// layout: the environment, its base interpreter (`home`, which uv names by a link), and each
/// folder that a `.pth` file names (an editable install). Other `.pth` lines name no folder.
pub fn python_roots(program: &Path) -> Option<Vec<PathBuf>> {
    let venv = program.parent()?.parent()?;
    let config = fs::read_to_string(venv.join("pyvenv.cfg")).ok()?;
    let mut pairs = config.lines().filter_map(|line| line.split_once('='));
    let (_, home) = pairs.find(|(key, _)| key.trim() == "home")?;
    let site = venv.join("Lib").join("site-packages");
    let mut dirs = vec![venv.to_path_buf(), PathBuf::from(home.trim())];
    for entry in fs::read_dir(&site).into_iter().flatten().flatten() {
        if entry.path().extension().is_some_and(|ext| ext == "pth") {
            let text = fs::read_to_string(entry.path()).unwrap_or_default();
            dirs.extend(text.lines().map(|line| site.join(line.trim())));
        }
    }
    Some(dirs.iter().flat_map(fs::canonicalize).collect())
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
