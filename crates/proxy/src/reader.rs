//! The cursor of every codec that the proxy parses while a message passes.

use crate::ProxyError;

/// Reads from the front of a message. Each read fails with `Malformed(what)` at its end.
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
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
        Self { buf, pos: 0, what }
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
        self.pos
    }

    #[must_use]
    pub fn rest(&self) -> &'a [u8] {
        &self.buf[self.pos..]
    }

    /// # Errors
    /// Fewer than `len` bytes remain.
    pub fn take(&mut self, len: usize) -> Result<&'a [u8], ProxyError> {
        let bytes = self.rest().get(..len).ok_or(ProxyError::Malformed(self.what))?;
        self.pos += len;
        Ok(bytes)
    }

    /// # Errors
    /// Fewer than `N` bytes remain.
    pub fn array<const N: usize>(&mut self) -> Result<[u8; N], ProxyError> {
        self.take(N)?.try_into().map_err(|_| ProxyError::Malformed(self.what))
    }

    /// The bytes up to a NUL, which is read too.
    ///
    /// # Errors
    /// There is no NUL.
    pub fn until_nul(&mut self) -> Result<&'a [u8], ProxyError> {
        let end = self.rest().iter().position(|b| *b == 0);
        let bytes = self.take(end.ok_or(ProxyError::Malformed(self.what))?)?;
        self.pos += 1;
        Ok(bytes)
    }
}
