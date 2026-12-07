//! Key custody (decisions 236 and 250). `init` never prints a seal private
//! key or the mask key. It writes them to files in the user config folder
//! that only the user can read. The CLI reads `REPROIT_PRIVATE_KEY` first,
//! then the private key file.

use std::fs::{File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use reproit_engine::sink::seal::{Opener, PRIVATE_KEY, PUBLIC_KEY};
use sha2::{Digest as _, Sha256};

use crate::error::CliError;

/// `reproit/keys` in the user config folder of the OS.
pub fn folder() -> Result<PathBuf, CliError> {
    let var = |name| Some(PathBuf::from(std::env::var_os(name)?));
    let var = |name| var(name).filter(|path: &PathBuf| path.is_absolute());
    let base = if cfg!(windows) {
        var("APPDATA")
    } else if cfg!(target_os = "macos") {
        var("HOME").map(|home| home.join("Library/Application Support"))
    } else {
        var("XDG_CONFIG_HOME").or_else(|| var("HOME").map(|home| home.join(".config")))
    };
    let none = || CliError::Usage("no user config folder: set HOME (APPDATA on Windows)".into());
    Ok(base.ok_or_else(none)?.join("reproit").join("keys"))
}

/// The end of a key file name: 12 hex digits of the SHA-256 of the public
/// key, so a moved or cloned project finds its file.
fn suffix(public_key: &str) -> String {
    format!("-{}.key", &hex::encode(Sha256::digest(public_key))[..12])
}

/// Where the private keys are, and how CI gets them. Never the keys.
pub fn note(file: &Path) -> String {
    let file = file.display();
    format!(
        "The private keys that open the captures are in a file that only you can read:\n{file}\n\
         reproit reads them there. For CI, copy the file into the secret {PRIVATE_KEY}:\n\
         gh secret set {PRIVATE_KEY} < '{file}'\nNever commit it or give it to the server."
    )
}

/// Where the mask key is, and how the server gets it. Never the key. The last
/// line is `REPROIT_REDACT_KEY_FILE=<path>`, which a script can export.
pub fn mask_note(file: &Path) -> String {
    let file = file.display();
    format!(
        "The mask key REPROIT_REDACT_KEY is in a file that only you can read. The app records \
         only with it, and `reproit remove --subject` needs it. Copy the file into the server's \
         secret store, and never print it. For example:\n\
         gh secret set REPROIT_REDACT_KEY < '{file}'\n\
         kubectl create secret generic reproit --from-file=redact-key='{file}'\n\
         docker secret create reproit_redact_key '{file}'\n\
         The app reads REPROIT_REDACT_KEY, or the file that REPROIT_REDACT_KEY_FILE names, such \
         as a mounted secret. Never commit it. On this machine, set:\n\
         REPROIT_REDACT_KEY_FILE={file}"
    )
}

/// The key file of `public_key` in `folder`. It reads at most 10,000 entries.
pub fn find(folder: &Path, public_key: &str) -> Option<PathBuf> {
    let (suffix, entries) = (suffix(public_key), std::fs::read_dir(folder).ok()?);
    let named = |path: &PathBuf| path.to_str().is_some_and(|path| path.ends_with(&suffix));
    let mut paths = entries.take(10_000).flatten().map(|entry| entry.path());
    paths.find(named)
}

/// At most 64 KiB: 16 keys take about 2 KiB.
pub fn read(path: &Path) -> Result<String, CliError> {
    let mut text = String::new();
    let file = File::open(path).and_then(|file| file.take(1 << 16).read_to_string(&mut text));
    file.map_err(|e| CliError::io(path.display(), &e))?;
    Ok(text)
}

/// `REPROIT_PRIVATE_KEY` when it is set, else the key file of `public_key`.
pub fn keys(public_key: Option<&str>) -> Result<Option<String>, CliError> {
    let env = std::env::var(PRIVATE_KEY).unwrap_or_default();
    if !env.trim().is_empty() {
        return Ok(Some(env));
    }
    let file = public_key.and_then(|key| find(&folder().ok()?, key));
    file.map(|file| read(&file)).transpose()
}

pub fn opener(public_key: Option<&str>) -> Result<Opener, CliError> {
    let folder = folder().map_or("the user config folder".into(), |f| f.display().to_string());
    let missing = || {
        CliError::Sink(format!(
            "{PRIVATE_KEY} is not set, and {folder} has no key file for the {PUBLIC_KEY}. \
             Captures in the sink are sealed: run in the project that `reproit init` made \
             the key for, or set {PRIVATE_KEY}"
        ))
    };
    let keys = keys(public_key)?.ok_or_else(missing)?;
    Ok(Opener::parse(Some(&keys))?)
}

/// Writes `keys` (newest first) to a new key file for `public_key` in
/// `folder`, named for the folder `dir`. Only the user can read it, from its
/// creation on. It never replaces a file.
pub fn save(folder: &Path, dir: &Path, public_key: &str, keys: &str) -> Result<PathBuf, CliError> {
    Opener::parse(Some(keys))?;
    let dir = std::fs::canonicalize(dir).unwrap_or_default();
    let name = dir.file_name().unwrap_or_default().to_string_lossy();
    let other = |c: char| !c.is_ascii_alphanumeric() && !"._".contains(c);
    let name = name.replace(other, "-");
    let name: String = name.trim_matches(['-', '.']).chars().take(64).collect();
    let path = folder.join(format!("{name}{}", suffix(public_key)));
    private_folder(folder).map_err(|e| CliError::io(folder.display(), &e))?;
    write_private(&path, format!("{}\n", keys.trim()).as_bytes())?;
    Ok(path)
}

/// The mask key file beside the private key file `key_file`. Its name never
/// ends in `-<hash>.key`, so `find` never takes it for a private key file.
pub fn mask_key_path(key_file: &Path) -> PathBuf {
    key_file.with_extension("redact-key")
}

/// The mask key file of `public_key` in `folder`, when it exists.
pub fn find_mask_key(folder: &Path, public_key: &str) -> Option<PathBuf> {
    let path = mask_key_path(&find(folder, public_key)?);
    path.is_file().then_some(path)
}

/// Writes the mask key to a new file beside `key_file`, with no line end,
/// so `gh secret set` and a mounted secret get the same bytes. The folder is
/// private already: `save` made `key_file` in it.
pub fn save_mask_key(key_file: &Path, key: &str) -> Result<PathBuf, CliError> {
    let path = mask_key_path(key_file);
    write_private(&path, key.as_bytes())?;
    Ok(path)
}

/// Writes `bytes` to a new file at `path` that only the user can read, from
/// its creation on. It never replaces a file. When the write fails, the file
/// is removed.
fn write_private(path: &Path, bytes: &[u8]) -> Result<(), CliError> {
    let io = |e: std::io::Error| CliError::io(path.display(), &e);
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.write(true).create_new(true);
    let mut file = options.open(path).map_err(io)?;
    let written = user_only(path, "F").and_then(|()| file.write_all(bytes));
    if let Err(error) = written.and_then(|()| file.sync_all()) {
        drop(file);
        // The write error is the one to report. No config names this key yet.
        let _ = std::fs::remove_file(path);
        return Err(io(error));
    }
    Ok(())
}

#[cfg(unix)]
fn private_folder(folder: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true).mode(0o700).create(folder)?;
    std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700))
}

/// Unix: the file has mode 0600 from its creation.
#[cfg(unix)]
#[expect(clippy::unnecessary_wraps, reason = "the Windows version can fail")]
fn user_only(_: &Path, _: &str) -> std::io::Result<()> {
    Ok(())
}

/// The folder passes its user-only entry to each new file, so a new file is
/// never open to others.
#[cfg(windows)]
fn private_folder(folder: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(folder)?;
    user_only(folder, "(OI)(CI)F")
}

/// Replaces the DACL of `path` with one entry, protected from inheritance:
/// `rights` for the SID of this process, which `whoami` reads from the
/// process token. Both programs come from System32, never from PATH.
#[cfg(windows)]
fn user_only(path: &Path, rights: &str) -> std::io::Result<()> {
    use std::process::{Command, Stdio};
    let failed = |what: String| std::io::Error::other(what);
    let root = std::env::var_os("SystemRoot").ok_or_else(|| failed("no SystemRoot".into()))?;
    let system = Path::new(&root).join("System32");
    let mut whoami = Command::new(system.join("whoami.exe"));
    let output = whoami.args(["/user", "/fo", "csv", "/nh"]).output()?;
    let user = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let sid = user.rsplit(',').next().unwrap_or_default();
    let sid = sid.trim_matches('"');
    let digits = sid.strip_prefix("S-1-").unwrap_or_default();
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
        return Err(failed(format!("whoami /user gave no SID: {user}")));
    }
    let mut icacls = Command::new(system.join("icacls.exe"));
    let grant = format!("*{sid}:{rights}");
    let args = ["/inheritance:r", "/grant:r", &grant, "/q"];
    let status = icacls.arg(path).args(args).stdout(Stdio::null()).status()?;
    let denied = format!("icacls cannot limit {} to this user", path.display());
    status.success().then_some(()).ok_or_else(|| failed(denied))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> (String, String) {
        reproit_engine::sink::seal::generate()
    }

    /// The access of `path` as the OS reports it. Unix: the mode bits.
    #[cfg(unix)]
    fn access(path: &Path) -> String {
        use std::os::unix::fs::PermissionsExt as _;
        format!(
            "{:o}",
            path.metadata().unwrap().permissions().mode() & 0o777
        )
    }

    /// Windows: the SID of this user, whether the DACL is protected, and each
    /// entry as `<SID> <rights> <inherited>`, one per line.
    #[cfg(windows)]
    fn access(path: &Path) -> String {
        let script = "$a = Get-Acl -LiteralPath $env:KEY_PATH; \
            [Security.Principal.WindowsIdentity]::GetCurrent().User.Value; \
            $a.AreAccessRulesProtected; $a.Access | ForEach-Object { \
            $_.IdentityReference.Translate([Security.Principal.SecurityIdentifier]).Value + ' ' \
            + $_.FileSystemRights + ' ' + $_.IsInherited }";
        let output = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env("KEY_PATH", path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout)
            .unwrap()
            .replace("\r\n", "\n")
    }

    /// Only the user can read a key file and its folder: mode 0600 and 0700
    /// on Unix, a protected DACL with one entry for the user on Windows.
    #[test]
    fn a_key_file_is_for_this_user_only() {
        let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let folder = home.path().join("reproit").join("keys");
        // A folder that exists already and is open to others becomes private.
        std::fs::create_dir_all(&folder).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let open = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(&folder, open).unwrap();
        }
        let (public, private) = pair();
        let file = save(&folder, project.path(), &public, &private).unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            format!("{private}\n")
        );
        #[cfg(unix)]
        assert_eq!(
            (access(&file), access(&folder)),
            ("600".into(), "700".into())
        );
        #[cfg(windows)]
        for path in [&file, &folder] {
            let text = access(path);
            let lines: Vec<&str> = text.lines().collect();
            let user = lines[0];
            assert!(user.starts_with("S-1-5-"), "{text}");
            let entry = format!("{user} FullControl False");
            assert_eq!(lines[1..], ["True", entry.as_str()], "{text}");
        }
    }

    #[test]
    fn a_key_file_is_named_for_the_project_and_found_by_its_public_key() {
        let (folder, parent) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let project = parent.path().join(".my app@2");
        std::fs::create_dir(&project).unwrap();
        let ((public, private), (other, _)) = (pair(), pair());
        let keys = format!("{private}\n{}", pair().1);
        let file = save(folder.path(), &project, &public, &keys).unwrap();
        let name = file.file_name().unwrap().to_str().unwrap();
        let hash = &hex::encode(Sha256::digest(&public))[..12];
        assert_eq!(name, format!("my-app-2-{hash}.key"));
        assert_eq!(find(folder.path(), &public), Some(file.clone()));
        assert_eq!(find(folder.path(), &other), None);
        assert_eq!(read(&file).unwrap(), format!("{keys}\n"));
        // init never replaces a key file.
        assert!(save(folder.path(), &project, &public, &pair().1).is_err());
        assert_eq!(read(&file).unwrap(), format!("{keys}\n"));
        // Text that is not a key list is never saved.
        assert!(save(folder.path(), &project, &other, "not a key").is_err());
        assert_eq!(find(folder.path(), &other), None);
    }
}
