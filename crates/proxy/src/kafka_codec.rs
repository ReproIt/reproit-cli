//! Kafka framing and the primitives of the wire format: a size-prefixed frame, the request
//! header, big-endian fields, varints, and `RecordBatch` v2 (the record format of Produce v3
//! and later). Every count is checked against the bytes that remain, so a hostile length
//! cannot make the parser allocate or loop far past its input.

use reproit_record::{Body, KafkaRecord};

use crate::{Parsed, ProxyError, check_size};

pub const API_PRODUCE: i16 = 0;
pub const API_FETCH: i16 = 1;
pub const API_METADATA: i16 = 3;
pub const API_API_VERSIONS: i16 = 18;
pub const API_INIT_PRODUCER_ID: i16 = 22;

const BAD: fn(&'static str) -> ProxyError = ProxyError::Malformed;

/// The size prefix of a frame and the first complete frame body in `buf`, with the bytes that
/// the prefix and the body use.
///
/// # Errors
/// The size is negative or over the frame limit.
pub fn frame(buf: &[u8]) -> Parsed<&[u8]> {
    let Some(prefix) = buf.first_chunk::<4>() else { return Ok(None) };
    let size = usize::try_from(i32::from_be_bytes(*prefix)).map_err(|_| BAD("frame size"))?;
    check_size(size)?;
    Ok(buf.get(4..4 + size).map(|body| (body, 4 + size)))
}

/// Puts `body` behind its size prefix.
///
/// # Panics
/// The body is over `i32::MAX` bytes, which the frame limit rules out.
#[must_use]
pub fn with_size(body: &[u8]) -> Vec<u8> {
    let size = i32::try_from(body.len()).expect("a frame is under the frame limit");
    [&size.to_be_bytes()[..], body].concat()
}

/// A forward cursor over bytes. Every read fails with `Malformed` at the end of the input.
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    #[must_use]
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    #[must_use]
    pub fn pos(&self) -> usize {
        self.pos
    }

    #[must_use]
    pub fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    /// # Errors
    /// Fewer than `n` bytes remain.
    pub fn take(&mut self, n: usize) -> Result<&'a [u8], ProxyError> {
        let end = self.pos.checked_add(n).filter(|end| *end <= self.buf.len());
        let bytes = &self.buf[self.pos..end.ok_or(BAD("short input"))?];
        self.pos += n;
        Ok(bytes)
    }

    /// # Errors
    /// The input ends first.
    pub fn i8(&mut self) -> Result<i8, ProxyError> {
        Ok(i8::from_be_bytes(self.array()?))
    }

    /// # Errors
    /// The input ends first.
    pub fn i16(&mut self) -> Result<i16, ProxyError> {
        Ok(i16::from_be_bytes(self.array()?))
    }

    /// # Errors
    /// The input ends first.
    pub fn i32(&mut self) -> Result<i32, ProxyError> {
        Ok(i32::from_be_bytes(self.array()?))
    }

    /// # Errors
    /// The input ends first.
    pub fn i64(&mut self) -> Result<i64, ProxyError> {
        Ok(i64::from_be_bytes(self.array()?))
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], ProxyError> {
        self.take(N)?.try_into().map_err(|_| BAD("short input"))
    }

    /// A string with an `i16` length, which can be null (`None`).
    ///
    /// # Errors
    /// The length is under -1 or past the input.
    pub fn nullable_string(&mut self) -> Result<Option<&'a [u8]>, ProxyError> {
        match self.i16()? {
            -1 => Ok(None),
            n => Ok(Some(self.take(usize::try_from(n).map_err(|_| BAD("string length"))?)?)),
        }
    }

    /// # Errors
    /// The string is null or malformed.
    pub fn string(&mut self) -> Result<&'a [u8], ProxyError> {
        self.nullable_string()?.ok_or(BAD("null string"))
    }

    /// A name. A broker takes only ASCII ones, and a lossy copy can be too long for its field.
    ///
    /// # Errors
    /// The string is null, malformed, or not UTF-8.
    pub fn name(&mut self) -> Result<String, ProxyError> {
        let name = std::str::from_utf8(self.string()?).map_err(|_| BAD("name is not UTF-8"))?;
        Ok(name.to_owned())
    }

    /// Bytes with an `i32` length, which can be null (`None`).
    ///
    /// # Errors
    /// The length is under -1 or past the input.
    pub fn nullable_bytes(&mut self) -> Result<Option<&'a [u8]>, ProxyError> {
        match self.i32()? {
            -1 => Ok(None),
            n => Ok(Some(self.take(usize::try_from(n).map_err(|_| BAD("bytes length"))?)?)),
        }
    }

    /// An array length (`i32`) where each element takes at least `min_each` bytes. A count that
    /// the remaining bytes cannot hold is an error. `None` is a null array (-1).
    ///
    /// # Errors
    /// The count is negative (but not -1) or too big for the input.
    pub fn nullable_count(&mut self, min_each: usize) -> Result<Option<usize>, ProxyError> {
        let count = self.i32()?;
        if count == -1 {
            return Ok(None);
        }
        let count = usize::try_from(count).map_err(|_| BAD("array length"))?;
        if count.saturating_mul(min_each) > self.remaining() {
            return Err(BAD("array longer than the input"));
        }
        Ok(Some(count))
    }

    /// # Errors
    /// The count is negative or too big for the input.
    pub fn count(&mut self, min_each: usize) -> Result<usize, ProxyError> {
        self.nullable_count(min_each)?.ok_or(BAD("null array"))
    }

    /// An unsigned varint of at most `max_bytes` bytes.
    fn uvarint_u64(&mut self, max_bytes: usize) -> Result<u64, ProxyError> {
        let mut value = 0u64;
        for shift in (0..max_bytes).map(|i| i * 7) {
            let byte = self.take(1)?[0];
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(BAD("varint too long"))
    }

    /// An unsigned varint (up to 5 bytes), as flexible versions use for lengths.
    ///
    /// # Errors
    /// The varint is too long, or over `u32::MAX`, or the input ends.
    pub fn uvarint(&mut self) -> Result<u32, ProxyError> {
        u32::try_from(self.uvarint_u64(5)?).map_err(|_| BAD("varint range"))
    }

    /// A zigzag varint of 32 bits, as records use.
    ///
    /// # Errors
    /// The varint is too long or out of range, or the input ends.
    pub fn varint(&mut self) -> Result<i32, ProxyError> {
        i32::try_from(unzigzag(self.uvarint_u64(5)?)).map_err(|_| BAD("varint range"))
    }

    /// A zigzag varint of 64 bits.
    ///
    /// # Errors
    /// The varint is too long, or the input ends.
    pub fn varlong(&mut self) -> Result<i64, ProxyError> {
        Ok(unzigzag(self.uvarint_u64(10)?))
    }

    /// Skips a tagged-field section: a count, then for each a tag and a sized value.
    ///
    /// # Errors
    /// The section is cut short.
    pub fn skip_tagged_fields(&mut self) -> Result<(), ProxyError> {
        for _ in 0..self.uvarint()? {
            self.uvarint()?;
            let size = self.uvarint()?;
            self.take(usize::try_from(size).map_err(|_| BAD("tag size"))?)?;
        }
        Ok(())
    }

    /// The bytes that are left, which the reader then counts as read.
    pub fn rest(&mut self) -> &'a [u8] {
        let rest = &self.buf[self.pos..];
        self.pos = self.buf.len();
        rest
    }
}

#[allow(clippy::cast_possible_wrap)] // zigzag: the low bit is the sign
fn unzigzag(value: u64) -> i64 {
    ((value >> 1) as i64) ^ -((value & 1) as i64)
}

/// Big-endian writers for the responses that the proxy makes.
pub trait Put {
    fn put_i16(&mut self, value: i16);
    fn put_i32(&mut self, value: i32);
    fn put_i64(&mut self, value: i64);
    fn put_string(&mut self, value: &str);
    fn put_null_string(&mut self);
    fn put_uvarint(&mut self, value: u32);
}

impl Put for Vec<u8> {
    fn put_i16(&mut self, value: i16) {
        self.extend_from_slice(&value.to_be_bytes());
    }

    fn put_i32(&mut self, value: i32) {
        self.extend_from_slice(&value.to_be_bytes());
    }

    fn put_i64(&mut self, value: i64) {
        self.extend_from_slice(&value.to_be_bytes());
    }

    /// # Panics
    /// The string is over `i16::MAX` bytes. The proxy writes only short fixed names and
    /// names that came from a string of the same limit.
    fn put_string(&mut self, value: &str) {
        self.put_i16(i16::try_from(value.len()).expect("a string under 32 KiB"));
        self.extend_from_slice(value.as_bytes());
    }

    fn put_null_string(&mut self) {
        self.put_i16(-1);
    }

    fn put_uvarint(&mut self, mut value: u32) {
        while value >= 0x80 {
            self.push(u8::try_from(value & 0x7f).unwrap_or_default() | 0x80);
            value >>= 7;
        }
        self.push(u8::try_from(value).unwrap_or_default());
    }
}

/// The fixed start of a request: the header of every API.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RequestHeader {
    pub api_key: i16,
    pub version: i16,
    pub correlation_id: i32,
    /// Where the request body starts. Right for the APIs that the proxy parses. For a flexible
    /// API that it only relays, the tagged fields of the header are not skipped.
    pub body_at: usize,
}

impl RequestHeader {
    /// Reads the header of a frame body (header v1, or v2 for `ApiVersions` v3 and later).
    ///
    /// # Errors
    /// The header is cut short or malformed.
    pub fn parse(body: &[u8]) -> Result<Self, ProxyError> {
        let mut r = Reader::new(body);
        let (api_key, version, correlation_id) = (r.i16()?, r.i16()?, r.i32()?);
        r.nullable_string()?;
        if api_key == API_API_VERSIONS && version >= 3 {
            r.skip_tagged_fields()?;
        }
        Ok(Self { api_key, version, correlation_id, body_at: r.pos() })
    }
}

/// The attributes bits that name a compression codec.
const COMPRESSION_MASK: i16 = 0b111;
/// Bytes of a batch header after the length field.
const BATCH_HEADER: usize = 49;
/// The least bytes of one record: its length, attributes, two deltas, key, value, and headers.
const MIN_RECORD: usize = 7;

/// Adds every record of the `RecordBatch` blob of one partition to `out`.
///
/// # Errors
/// `Unsupported` for a batch that is compressed or not magic 2 (the proxy relays those
/// unrecorded) and `Malformed` for bytes that are not a batch.
pub fn parse_records(
    blob: &[u8],
    topic: &str,
    partition: i32,
    out: &mut Vec<KafkaRecord>,
) -> Result<(), ProxyError> {
    let mut r = Reader::new(blob);
    while r.remaining() > 0 {
        r.take(8)?; // base offset
        let length = usize::try_from(r.i32()?).map_err(|_| BAD("batch length"))?;
        let mut batch = Reader::new(r.take(length)?);
        if length < BATCH_HEADER {
            return Err(BAD("short batch"));
        }
        batch.take(4)?; // partition leader epoch
        if batch.i8()? != 2 {
            return Err(ProxyError::Unsupported("kafka record batch is not magic 2"));
        }
        batch.take(4)?; // crc
        if batch.i16()? & COMPRESSION_MASK != 0 {
            return Err(ProxyError::Unsupported("kafka record batch is compressed"));
        }
        batch.take(4 + 8 + 8 + 8 + 2 + 4)?; // last offset delta .. base sequence
        let count = batch.count(MIN_RECORD)?;
        for _ in 0..count {
            out.push(parse_record(&mut batch, topic, partition)?);
        }
        if batch.remaining() > 0 {
            return Err(BAD("bytes after the records"));
        }
    }
    Ok(())
}

fn parse_record(
    batch: &mut Reader<'_>,
    topic: &str,
    partition: i32,
) -> Result<KafkaRecord, ProxyError> {
    let length = usize::try_from(batch.varint()?).map_err(|_| BAD("record length"))?;
    let mut r = Reader::new(batch.take(length)?);
    r.i8()?; // attributes
    r.varlong()?; // timestamp delta
    r.varint()?; // offset delta
    let key = varint_bytes(&mut r)?.map(Body::from_bytes);
    let value = varint_bytes(&mut r)?.map(Body::from_bytes);
    let count = usize::try_from(r.varint()?).map_err(|_| BAD("header count"))?;
    if count.saturating_mul(2) > r.remaining() {
        return Err(BAD("headers longer than the record"));
    }
    let mut headers = Vec::with_capacity(count);
    for _ in 0..count {
        let name = varint_bytes(&mut r)?.ok_or(BAD("null header key"))?;
        let val = varint_bytes(&mut r)?.unwrap_or_default();
        headers.push((
            String::from_utf8_lossy(name).into_owned(),
            String::from_utf8_lossy(val).into_owned(),
        ));
    }
    if r.remaining() > 0 {
        return Err(BAD("bytes after the record"));
    }
    Ok(KafkaRecord { topic: topic.to_owned(), partition, key, value, headers })
}

/// Bytes with a varint length, where -1 is null.
fn varint_bytes<'a>(r: &mut Reader<'a>) -> Result<Option<&'a [u8]>, ProxyError> {
    match r.varint()? {
        -1 => Ok(None),
        n => Ok(Some(r.take(usize::try_from(n).map_err(|_| BAD("field length"))?)?)),
    }
}
