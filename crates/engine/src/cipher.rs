//! Sealing: every capture is encrypted with an AEAD before it leaves the process, so a sink holds
//! only ciphertext. Format: `RPIT1` + 24-byte random nonce + XChaCha20-Poly1305 ciphertext.

use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};

use crate::EngineError;

const MAGIC: &[u8] = b"RPIT1";
const NONCE_LEN: usize = 24;
const KEY_LEN: usize = 32;

/// A 32-byte capture key.
#[derive(Clone)]
pub struct Cipher {
    key: [u8; KEY_LEN],
}

impl std::fmt::Debug for Cipher {
    // The key must never reach a log through a debug print.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Cipher(..)")
    }
}

impl Cipher {
    /// A new random key from the OS random source.
    #[must_use]
    pub fn generate() -> Self {
        let mut key = [0u8; KEY_LEN];
        crate::os_random(&mut key);
        Self { key }
    }

    /// # Errors
    /// `hex` is not 64 hex digits.
    pub fn from_hex(hex: &str) -> Result<Self, EngineError> {
        let bytes = hex::decode(hex.trim())
            .map_err(|_| EngineError::InvalidKey("expected 64 hex digits".to_owned()))?;
        let key = <[u8; KEY_LEN]>::try_from(bytes.as_slice())
            .map_err(|_| EngineError::InvalidKey("expected 32 bytes".to_owned()))?;
        Ok(Self { key })
    }

    #[must_use]
    pub fn to_hex(&self) -> String {
        hex::encode(self.key)
    }

    fn aead(&self) -> XChaCha20Poly1305 {
        XChaCha20Poly1305::new(Key::from_slice(&self.key))
    }

    /// Encrypts `plain` with a fresh random nonce.
    ///
    /// # Panics
    /// When the OS random source fails.
    #[must_use]
    pub fn seal(&self, plain: &[u8]) -> Vec<u8> {
        let mut nonce = [0u8; NONCE_LEN];
        crate::os_random(&mut nonce);
        let sealed = self
            .aead()
            .encrypt(XNonce::from_slice(&nonce), plain)
            .expect("XChaCha20-Poly1305 encryption has no failure case for in-memory data");
        let mut out = Vec::with_capacity(MAGIC.len() + NONCE_LEN + sealed.len());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&sealed);
        out
    }

    /// # Errors
    /// The data has no `RPIT1` header, is cut short, was sealed with another key, or was changed.
    pub fn open(&self, sealed: &[u8]) -> Result<Vec<u8>, EngineError> {
        let rest = sealed
            .strip_prefix(MAGIC)
            .ok_or(EngineError::Sealed("not a Repro It sealed capture"))?;
        if rest.len() < NONCE_LEN {
            return Err(EngineError::Sealed("the data is cut short"));
        }
        let (nonce, body) = rest.split_at(NONCE_LEN);
        self.aead()
            .decrypt(XNonce::from_slice(nonce), body)
            .map_err(|_| EngineError::Sealed("wrong key, or the data was changed"))
    }
}
