//! The framing of MySQL packets: a three-byte size, a sequence number, and
//! the payload. Numbers are little endian.

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// A payload of this size goes on in the next packet.
const MAX_PART: usize = 0xFF_FF_FF;

/// A length-encoded integer: one byte below 251, else a marker and 2, 3, or
/// 8 bytes.
pub(crate) fn put_int(out: &mut Vec<u8>, n: u64) {
    let bytes = n.to_le_bytes();
    match n {
        0..251 => out.push(bytes[0]),
        251..0x1_0000 => out.extend([&[0xfc], &bytes[..2]].concat()),
        0x1_0000..0x100_0000 => out.extend([&[0xfd], &bytes[..3]].concat()),
        _ => out.extend([&[0xfe][..], &bytes].concat()),
    }
}

pub(crate) fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    put_int(out, bytes.len() as u64);
    out.extend(bytes);
}

/// A payload, read from the front.
pub(crate) struct Reader<'a>(pub(crate) &'a [u8]);

impl<'a> Reader<'a> {
    pub(crate) fn take(&mut self, length: usize) -> Result<&'a [u8], String> {
        let split = self.0.split_at_checked(length);
        let (head, rest) = split.ok_or("a value is too short")?;
        self.0 = rest;
        Ok(head)
    }

    pub(crate) fn array<const N: usize>(&mut self) -> Result<[u8; N], String> {
        Ok(self.take(N)?.try_into().unwrap_or([0; N]))
    }

    pub(crate) fn u8(&mut self) -> Result<u8, String> {
        Ok(self.array::<1>()?[0])
    }

    pub(crate) fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    pub(crate) fn end(&self) -> Result<(), String> {
        let end = self.0.is_empty().then_some(());
        end.ok_or_else(|| "a value is too long".into())
    }
}

/// The packets of one connection. Each answer goes on in the sequence of
/// the command that it answers.
pub(crate) struct Packets<S> {
    socket: S,
    sequence: u8,
    out: Vec<u8>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Packets<S> {
    pub(crate) fn new(socket: S) -> Self {
        Packets {
            socket,
            sequence: 0,
            out: Vec::new(),
        }
    }

    /// One packet of at most `max` bytes. A larger payload, which goes on in
    /// more packets, is an error.
    pub(crate) async fn read(&mut self, max: usize) -> Result<Vec<u8>, String> {
        let io = |e: std::io::Error| format!("the client connection: {e}");
        let mut header = [0; 4];
        self.socket.read_exact(&mut header).await.map_err(io)?;
        let size = u32::from_le_bytes([header[0], header[1], header[2], 0]);
        let size = usize::try_from(size).unwrap_or(usize::MAX);
        if size > max.min(MAX_PART - 1) {
            return Err(format!("a client packet has more than {max} bytes"));
        }
        self.sequence = header[3].wrapping_add(1);
        let mut payload = vec![0; size];
        self.socket.read_exact(&mut payload).await.map_err(io)?;
        Ok(payload)
    }

    /// Adds a packet to the answer. A payload of `MAX_PART` bytes or more
    /// goes in parts, and a part shorter than `MAX_PART` ends it.
    pub(crate) fn write(&mut self, payload: &[u8]) {
        let mut rest = payload;
        loop {
            let (part, next) = rest.split_at(rest.len().min(MAX_PART));
            self.out.extend(&part.len().to_le_bytes()[..3]);
            self.out.push(self.sequence);
            self.sequence = self.sequence.wrapping_add(1);
            self.out.extend(part);
            if part.len() < MAX_PART {
                return;
            }
            rest = next;
        }
    }

    pub(crate) async fn flush(&mut self) -> Result<(), String> {
        let io = |e: std::io::Error| format!("the client connection: {e}");
        self.socket.write_all(&self.out).await.map_err(io)?;
        self.out.clear();
        self.socket.flush().await.map_err(io)
    }
}

#[cfg(test)]
mod tests;
