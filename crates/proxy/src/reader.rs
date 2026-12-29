//! The cursor of every codec that the proxy parses while a message passes.

use reproit_capsule::wire::bytes::Bytes;

use crate::ProxyError;

/// The shared [`Bytes`], where a read past the end is the error `Malformed(what)`.
pub struct Reader<'a> {
    bytes: Bytes<'a>,
    len: usize,
    what: &'static str,
}

/// Big-endian and little-endian integers.
macro_rules! integers {
    ($($name:ident $type:ty: $from:ident,)*) => {$(
        /// # Errors
        /// The input ends first.
        pub fn $name(&mut self) -> Result<$type, ProxyError> {
            self.array().map(<$type>::$from)
        }
    )*};
}

impl<'a> Reader<'a> {
    #[must_use]
    pub fn new(buf: &'a [u8], what: &'static str) -> Self {
        Self { bytes: Bytes(buf), len: buf.len(), what }
    }

    integers! {
        u8 u8: from_be_bytes,
        be_u16 u16: from_be_bytes,
        be_u32 u32: from_be_bytes,
        be_u64 u64: from_be_bytes,
        be_i16 i16: from_be_bytes,
        be_i32 i32: from_be_bytes,
        be_i64 i64: from_be_bytes,
        le_u16 u16: from_le_bytes,
        le_u32 u32: from_le_bytes,
    }

    #[must_use]
    pub fn pos(&self) -> usize {
        self.len - self.bytes.0.len()
    }

    #[must_use]
    pub fn rest(&self) -> &'a [u8] {
        self.bytes.0
    }

    /// Reads with a function of the shared wire formats.
    ///
    /// # Errors
    /// `with` cannot read the input.
    pub fn read<T>(
        &mut self,
        with: impl FnOnce(&mut Bytes<'a>) -> Option<T>,
    ) -> Result<T, ProxyError> {
        with(&mut self.bytes).ok_or(ProxyError::Malformed(self.what))
    }

    /// # Errors
    /// Fewer than `len` bytes remain.
    pub fn take(&mut self, len: usize) -> Result<&'a [u8], ProxyError> {
        self.read(|bytes| bytes.take(len))
    }

    /// # Errors
    /// Fewer than `N` bytes remain.
    pub fn array<const N: usize>(&mut self) -> Result<[u8; N], ProxyError> {
        self.read(Bytes::array)
    }
}
