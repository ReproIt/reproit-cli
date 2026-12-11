use super::*;

/// A folder link: a junction on Windows, as npm and pnpm make there, and a
/// symbolic link elsewhere.
pub fn link_dir(target: &Path, link: &Path) {
    #[cfg(windows)]
    {
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
}

fn real(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap()
}

/// pnpm and a linked `node_modules`: the real folders of the links count,
/// also in a scope, and a dangling link is skipped.
#[test]
fn linked_packages_give_their_real_folders() {
    let dir = tempfile::tempdir().unwrap();
    let (store, project) = (dir.path().join("store"), dir.path().join("project"));
    for package in ["a", "b"] {
        fs::create_dir_all(store.join(package)).unwrap();
    }
    fs::create_dir_all(project.join("node_modules").join("@scope")).unwrap();
    let modules = project.join("node_modules");
    link_dir(&store.join("a"), &modules.join("a"));
    link_dir(&store.join("b"), &modules.join("@scope").join("b"));
    link_dir(&dir.path().join("gone"), &modules.join("gone"));
    let found = package_roots(&project).unwrap();
    for expected in [
        real(&modules),
        real(&store.join("a")),
        real(&store.join("b")),
    ] {
        assert!(found.contains(&expected), "{expected:?} not in {found:?}");
    }
    assert!(
        !found.iter().any(|path| path.ends_with("gone")),
        "{found:?}"
    );

    let whole = dir.path().join("whole");
    fs::create_dir(&whole).unwrap();
    link_dir(&store, &whole.join("node_modules"));
    assert!(package_roots(&whole).unwrap().contains(&real(&store)));
}

/// A workspace app in a subfolder loads the packages that the repository
/// root holds, with no link.
#[test]
fn a_hoisted_parent_node_modules_counts() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let app = repo.join("apps").join("web");
    fs::create_dir_all(repo.join("node_modules").join("pkg")).unwrap();
    fs::create_dir_all(&app).unwrap();
    let found = package_roots(&app).unwrap();
    assert!(
        found.contains(&real(&repo.join("node_modules"))),
        "{found:?}"
    );
    // A file named node_modules holds no packages.
    fs::write(app.join("node_modules"), "").unwrap();
    assert_eq!(package_roots(&app).unwrap(), found);
}

/// A uv environment names its base interpreter in `pyvenv.cfg`, and the
/// sandbox must grant that folder too. A program outside an environment
/// gives no folder.
#[test]
fn a_virtual_environment_gives_its_base_interpreter() {
    let dir = tempfile::tempdir().unwrap();
    let venv = dir.path().join(".venv");
    fs::create_dir_all(venv.join("Scripts")).unwrap();
    let home = dir.path().join("uv").join("cpython-3.13");
    let config = format!(
        "implementation = CPython\nhome = {}\nuv = 0.9.0\n",
        home.display()
    );
    fs::write(venv.join("pyvenv.cfg"), config).unwrap();
    let program = venv.join("Scripts").join("python.exe");
    assert_eq!(venv_home(&program), Some(home));
    assert_eq!(venv_home(&dir.path().join("node").join("node.exe")), None);
    fs::write(venv.join("pyvenv.cfg"), "version_info = 3.13\n").unwrap();
    assert_eq!(
        venv_home(&program),
        None,
        "a config with no home names no folder"
    );
}
