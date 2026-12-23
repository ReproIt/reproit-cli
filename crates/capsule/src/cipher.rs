//! Sealing: every capture is encrypted with an AEAD before it leaves the process, so a sink holds
//! only ciphertext. Format: `RPIT1` + 24-byte random nonce + XChaCha20-Poly1305 ciphertext.

use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};

/// Why a key or sealed data was refused. The engine shows these texts unchanged.
#[derive(Debug, thiserror::Error)]
pub enum CipherError {
    #[error("invalid capture key: {0}")]
    InvalidKey(String),
    #[error("cannot open sealed data: {0}")]
    Sealed(&'static str),
    #[error(
        "this REPROIT_KEY did not seal {0}. Export the key from the machine or secret store \
         that recorded it."
    )]
    WrongKey(String),
}

const NOT_OPENED: &str = "wrong key, or the data was changed";

impl CipherError {
    /// The cipher cannot tell another key from changed data. For a known capture, another key
    /// is the likely cause, so the error names the capture and the fix.
    #[must_use]
    pub fn for_capture(self, capture: &str) -> Self {
        match self {
            Self::Sealed(NOT_OPENED) => Self::WrongKey(capture.to_owned()),
            other => other,
        }
    }
}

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
    ///
    /// # Panics
    /// When the OS random source fails.
    #[must_use]
    pub fn generate() -> Self {
        let key = crate::try_random().expect("the OS random source failed");
        Self { key }
    }

    /// # Errors
    /// `hex` is not 64 hex digits.
    pub fn from_hex(hex: &str) -> Result<Self, CipherError> {
        let bytes = hex::decode(hex.trim())
            .map_err(|_| CipherError::InvalidKey("expected 64 hex digits".to_owned()))?;
        let key = <[u8; KEY_LEN]>::try_from(bytes.as_slice())
            .map_err(|_| CipherError::InvalidKey("expected 32 bytes".to_owned()))?;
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
        self.try_seal(plain).expect("the OS random source failed")
    }

    /// Like [`Self::seal`], but `None` when the OS random source fails.
    #[must_use]
    pub fn try_seal(&self, plain: &[u8]) -> Option<Vec<u8>> {
        let nonce = crate::try_random::<NONCE_LEN>()?;
        let sealed = self.aead().encrypt(XNonce::from_slice(&nonce), plain).ok()?;
        let mut out = Vec::with_capacity(MAGIC.len() + NONCE_LEN + sealed.len());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&sealed);
        Some(out)
    }

    /// # Errors
    /// The data has no `RPIT1` header, is cut short, was sealed with another key, or was changed.
    pub fn open(&self, sealed: &[u8]) -> Result<Vec<u8>, CipherError> {
        let rest = sealed
            .strip_prefix(MAGIC)
            .ok_or(CipherError::Sealed("not a Repro It sealed capture"))?;
        if rest.len() < NONCE_LEN {
            return Err(CipherError::Sealed("the data is cut short"));
        }
        let (nonce, body) = rest.split_at(NONCE_LEN);
        self.aead()
            .decrypt(XNonce::from_slice(nonce), body)
            .map_err(|_| CipherError::Sealed(NOT_OPENED))
    }
}
