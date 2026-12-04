//! Sealed captures: the SDK encrypts each capture to the project public key
//! in the age format, with the hybrid ML-KEM-768 and X25519 recipient
//! (`age1pq1`). So the sink and the spool hold no readable capture.

use std::str::FromStr;

use age::pq::{Identity, Recipient};
use age::secrecy::ExposeSecret;

use super::SinkError;

pub const PUBLIC_KEY: &str = "[sink] public_key";
pub const PRIVATE_KEY: &str = "REPROIT_PRIVATE_KEY";

#[derive(Clone)]
pub struct Seal(Recipient);

/// Every key in `REPROIT_PRIVATE_KEY`: after `reproit init --rotate-key` it
/// holds the new key and the old one until the old captures expire.
pub struct Opener(Vec<Identity>);

/// More keys than any rotation needs is a pasted file, not a key list.
const MAX_KEYS: usize = 16;

impl Seal {
    pub fn parse(text: &str) -> Result<Seal, SinkError> {
        let invalid = |_| SinkError::Config(format!("{PUBLIC_KEY} is not an age public key"));
        Recipient::from_str(text).map(Seal).map_err(invalid)
    }

    pub fn seal(&self, plain: &[u8]) -> Result<Vec<u8>, SinkError> {
        age::encrypt(&self.0, plain).map_err(|error| SinkError::Seal(error.to_string()))
    }
}

impl Opener {
    pub fn from_env() -> Result<Opener, SinkError> {
        Opener::parse(std::env::var(PRIVATE_KEY).ok().as_deref())
    }

    pub fn parse(text: Option<&str>) -> Result<Opener, SinkError> {
        let text = text.filter(|text| !text.trim().is_empty()).ok_or_else(|| {
            SinkError::Seal(format!(
                "{PRIVATE_KEY} is not set. Captures in the sink are sealed: set it to the \
                 private key that `reproit init` printed"
            ))
        })?;
        let keys: Vec<&str> = text.split_whitespace().collect();
        if keys.len() > MAX_KEYS {
            let why = format!("{PRIVATE_KEY} holds more than {MAX_KEYS} keys");
            return Err(SinkError::Seal(why));
        }
        let parse = |(at, key): (usize, &&str)| {
            Identity::from_str(key).map_err(|_| {
                let (at, all) = (at + 1, keys.len());
                SinkError::Seal(format!(
                    "{PRIVATE_KEY}: key {at} of {all} is not an age private key"
                ))
            })
        };
        let keys = keys
            .iter()
            .enumerate()
            .map(parse)
            .collect::<Result<_, _>>()?;
        Ok(Opener(keys))
    }

    /// Opens `sealed` with the first key that matches it.
    pub fn open(&self, sealed: &[u8]) -> Result<Vec<u8>, SinkError> {
        let mut opened = Err(age::DecryptError::NoMatchingKeys);
        for key in &self.0 {
            opened = age::decrypt(key, sealed);
            if opened.is_ok() {
                break;
            }
        }
        opened.map_err(|error| {
            SinkError::Seal(format!(
                "cannot open it with {PRIVATE_KEY} ({error}). The key must match {PUBLIC_KEY}"
            ))
        })
    }
}

/// A new key pair: (public, private).
pub fn generate() -> (String, String) {
    let identity = Identity::generate();
    let private = identity.to_string().expose_secret().to_owned();
    (identity.to_public().to_string(), private)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::keys;

    #[test]
    fn a_sealed_capture_opens_only_with_its_private_key() {
        let (seal, opener) = keys();
        // A marker of 22 bytes: random ciphertext holds it by chance about
        // once in 2^176 tries. The 3 bytes `raw` were in it once in about
        // 10,000 runs (decision 178 follow-up).
        let plain = b"{\"token\":\"raw-6f1c93d0a8e247b5bd\"}";
        let marker = b"raw-6f1c93d0a8e247b5bd";
        let sealed = seal.seal(plain).unwrap();
        assert!(sealed.starts_with(b"age-encryption.org/v1\n"));
        assert!(memchr::memmem::find(&sealed, marker).is_none());
        assert_eq!(opener.open(&sealed).unwrap(), plain);

        let other = Opener::parse(Some(&generate().1)).unwrap();
        let text = other.open(&sealed).unwrap_err().to_string();
        assert!(
            text.contains("cannot open it with REPROIT_PRIVATE_KEY"),
            "{text}"
        );
        assert!(
            text.ends_with("The key must match [sink] public_key"),
            "{text}"
        );
        let plain = opener.open(b"{}").unwrap_err().to_string();
        assert!(plain.contains("cannot open it"), "{plain}");
    }

    #[test]
    fn keys_are_checked_at_the_boundary() {
        let missing = Opener::parse(None).err().unwrap().to_string();
        assert!(
            missing.starts_with("REPROIT_PRIVATE_KEY is not set."),
            "{missing}"
        );
        assert!(Opener::parse(Some("")).is_err());
        let bad = Opener::parse(Some("AGE-SECRET-KEY-PQ-1XYZ"))
            .err()
            .unwrap()
            .to_string();
        assert_eq!(
            bad,
            "REPROIT_PRIVATE_KEY: key 1 of 1 is not an age private key"
        );
        assert!(Opener::parse(Some(" \n ")).is_err());
        let many = vec![generate().1; MAX_KEYS + 1].join("\n");
        assert!(Opener::parse(Some(&many)).is_err());
        let (public, private) = generate();
        assert!(public.starts_with("age1pq1") && private.starts_with("AGE-SECRET-KEY-PQ-1"));
        let bad = Seal::parse(&private).err().unwrap().to_string();
        assert_eq!(
            bad,
            "sink configuration: [sink] public_key is not an age public key"
        );
        assert!(Seal::parse(&public[..public.len() - 1]).is_err());
    }

    #[test]
    fn a_capture_opens_with_any_key_of_a_rotation() {
        let (old_public, old_private) = generate();
        let (_, new_private) = generate();
        let sealed = Seal::parse(&old_public).unwrap().seal(b"{}").unwrap();
        let both = format!("{new_private}\n{old_private}");
        assert_eq!(
            Opener::parse(Some(&both)).unwrap().open(&sealed).unwrap(),
            b"{}"
        );
        let only_new = Opener::parse(Some(&new_private)).unwrap();
        let text = only_new.open(&sealed).unwrap_err().to_string();
        assert!(
            text.contains("cannot open it with REPROIT_PRIVATE_KEY"),
            "{text}"
        );
        // The error names the bad key by position, never by value.
        let bad = format!("{old_private} AGE-SECRET-KEY-PQ-1XYZ {new_private}");
        let text = Opener::parse(Some(&bad)).err().unwrap().to_string();
        assert_eq!(
            text,
            "REPROIT_PRIVATE_KEY: key 2 of 3 is not an age private key"
        );
    }
}
