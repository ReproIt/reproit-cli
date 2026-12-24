//! The capture key. Production sets `REPROIT_KEY`. A dev machine uses `.reproit/local.key`, which
//! `reproit init` makes and git ignores.

use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use reproit_engine::Cipher;

use crate::config::DIR;

pub const ENV: &str = "REPROIT_KEY";
pub const FILE: &str = "local.key";

/// The key as 64 hex characters: `env_value` when set, else the key file under `root`.
///
/// # Errors
/// Neither source exists, or the key is not 64 hex characters.
pub fn key_hex(env_value: Option<String>, root: &Path) -> Result<String> {
    let path = root.join(DIR).join(FILE);
    let (hex, source) = match env_value {
        Some(value) => (value, ENV.to_owned()),
        None => match std::fs::read(&path) {
            Ok(bytes) => (text_of(&bytes, &path)?, path.display().to_string()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                // A clone has the config but no key, and a new `init` key cannot open its checks.
                bail!(
                    "no key in {}: export {ENV}=<the key your team shares>. Do not run \"reproit \
                     init\": a new key cannot open existing captures.",
                    path.display()
                )
            }
            Err(err) => return Err(err).with_context(|| format!("cannot read {}", path.display())),
        },
    };
    let hex = hex.trim().to_owned();
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!(
            "the key in {source} is not 64 hex characters. Copy the whole line from \
             {DIR}/{FILE}."
        );
    }
    Ok(hex)
}

/// The text of a key file. PowerShell 5.1 writes UTF-16 with `>` and a BOM with
/// `Set-Content -Encoding utf8`, and an editor shows neither.
fn text_of(bytes: &[u8], path: &Path) -> Result<String> {
    if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
        bail!(
            "{} is saved as UTF-16. Save it as UTF-8. In PowerShell, write it with Set-Content \
             -Encoding ascii, not with \">\".",
            path.display()
        );
    }
    let text = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    String::from_utf8(text.to_vec()).with_context(|| format!("cannot read {}", path.display()))
}

/// # Errors
/// See [`key_hex`].
pub fn cipher(root: &Path) -> Result<Cipher> {
    from_hex(&key_hex(std::env::var(ENV).ok(), root)?)
}

fn from_hex(hex: &str) -> Result<Cipher> {
    // The cipher error text already starts with "invalid capture key:".
    Cipher::from_hex(hex).map_err(|err| anyhow!("{err}"))
}

#[cfg(test)]
mod tests {
    /// The cipher error already starts with the prefix, so the message must not add it again.
    #[test]
    fn a_bad_key_names_the_prefix_once() {
        let err = format!("{:#}", super::from_hex("not hex").unwrap_err());
        assert_eq!(err.matches("invalid capture key:").count(), 1, "{err}");
    }
}
