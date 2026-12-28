//! TDS 7.4 framing: packets and messages, PRELOGIN, and the fields of LOGIN7 that the proxy
//! needs. Every length is checked before it is used and no function panics on any input.

use crate::{Parsed, ProxyError, check_size};

pub const SQL_BATCH: u8 = 0x01;
pub const RPC: u8 = 0x03;
pub const RESPONSE: u8 = 0x04;
pub const ATTENTION: u8 = 0x06;
pub const BULK_LOAD: u8 = 0x07;
pub const FED_AUTH: u8 = 0x08;
pub const TRANSACTION_MANAGER: u8 = 0x0E;
pub const LOGIN7: u8 = 0x10;
pub const SSPI: u8 = 0x11;
pub const PRELOGIN: u8 = 0x12;
/// The first byte of an MC-SMP header, which MARS puts in front of every packet.
pub const SMP: u8 = 0x53;

pub const HEADER_LEN: usize = 8;
const EOM: u8 = 0x01;
const IGNORE: u8 = 0x02;
/// The status bit that asks the server to reset the connection, which ends its transaction.
pub const RESET_CONNECTION: u8 = 0x08;
/// The status bits of a reset, also the one that keeps the transaction (`0x10`). They belong to
/// the first packet.
const RESET_BITS: u8 = RESET_CONNECTION | 0x10;
/// A packet size that every server accepts, for messages that the proxy makes itself.
pub const DEFAULT_PACKET: usize = 4096;

pub const ENCRYPT_OFF: u8 = 0;
pub const ENCRYPT_ON: u8 = 1;
pub const ENCRYPT_NOT_SUP: u8 = 2;
pub const ENCRYPT_REQ: u8 = 3;

const TOKEN_VERSION: u8 = 0;
const TOKEN_ENCRYPTION: u8 = 1;
const TOKEN_MARS: u8 = 4;
const MAX_PRELOGIN_OPTIONS: usize = 32;

/// One TDS message: the packets up to and including the one with end-of-message set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub kind: u8,
    pub payload: Vec<u8>,
    /// The longest packet of the message, which is at most the packet size of the connection.
    pub packet_len: usize,
    /// The status bits that reset the connection, set on the first packet by a pooled client.
    pub reset_bits: u8,
}

/// Parses the first complete message at the start of `buf`.
///
/// # Errors
/// A packet has a length under 8, the packet type changes inside a message, the type is not
/// one of a TDS 7.4 session (an MC-SMP header, a TLS record, any other byte), the message is
/// ignored by the sender, or its payload is over the frame limit.
pub fn mssql_message(buf: &[u8]) -> Parsed<Message> {
    let mut pos = 0;
    let (mut total, mut kind, mut packet_len, mut reset_bits) = (0usize, 0u8, 0usize, 0u8);
    loop {
        let Some(&[ty, status, l0, l1, ..]) = buf.get(pos..pos + HEADER_LEN) else {
            return Ok(None);
        };
        if pos == 0 {
            kind = known_kind(ty)?;
            reset_bits = status & RESET_BITS;
        } else if ty != kind {
            return Err(ProxyError::Malformed("mssql packet type changed inside a message"));
        }
        let len = usize::from(u16::from_be_bytes([l0, l1]));
        if len < HEADER_LEN {
            return Err(ProxyError::Malformed("mssql packet length"));
        }
        if status & IGNORE != 0 {
            return Err(ProxyError::Unsupported("mssql message the client cancelled"));
        }
        total += len - HEADER_LEN;
        check_size(total)?;
        packet_len = packet_len.max(len);
        pos += len;
        if buf.len() < pos {
            return Ok(None);
        }
        if status & EOM != 0 {
            break;
        }
    }
    let mut payload = Vec::with_capacity(total);
    let mut at = 0;
    while at < pos {
        let len = usize::from(u16::from_be_bytes([buf[at + 2], buf[at + 3]]));
        payload.extend_from_slice(&buf[at + HEADER_LEN..at + len]);
        at += len;
    }
    Ok(Some((Message { kind, payload, packet_len, reset_bits }, pos)))
}

/// The packet types of a session that the proxy follows, and the clear reason for the others.
fn known_kind(ty: u8) -> Result<u8, ProxyError> {
    match ty {
        SQL_BATCH | RPC | RESPONSE | ATTENTION | TRANSACTION_MANAGER | LOGIN7 | PRELOGIN => Ok(ty),
        BULK_LOAD => Err(ProxyError::Unsupported("mssql bulk load")),
        SMP => Err(ProxyError::Unsupported("mssql MARS (SMP)")),
        FED_AUTH => Err(ProxyError::Unsupported("mssql federated authentication")),
        SSPI => Err(ProxyError::Unsupported("mssql SSPI authentication")),
        0x16 => Err(ProxyError::Unsupported("mssql TLS before PRELOGIN (Encrypt=Strict)")),
        _ => Err(ProxyError::Unsupported("mssql packet type")),
    }
}

/// Splits `payload` into packets of at most `packet_len` bytes, with end-of-message on the last.
/// `reset_bits` go on the first packet. The packet size is clamped to 512 through 32767.
#[must_use]
pub fn encode_message(kind: u8, payload: &[u8], packet_len: usize, reset_bits: u8) -> Vec<u8> {
    let room = packet_len.clamp(512, 32_767) - HEADER_LEN;
    let mut out = Vec::with_capacity(payload.len() + HEADER_LEN);
    let mut chunks = payload.chunks(room).peekable();
    let empty: &[u8] = &[];
    let mut id = 1u8;
    loop {
        let chunk = chunks.next().unwrap_or(empty);
        let last = chunks.peek().is_none();
        let status = if last { EOM } else { 0 } | if out.is_empty() { reset_bits } else { 0 };
        let len = u16::try_from(HEADER_LEN + chunk.len()).unwrap_or(u16::MAX);
        out.extend([kind, status]);
        out.extend(len.to_be_bytes());
        out.extend([0, 0, id, 0]);
        out.extend_from_slice(chunk);
        id = id.wrapping_add(1);
        if last {
            return out;
        }
    }
}

/// The options of a PRELOGIN message, in order. The proxy changes only the encryption and MARS
/// options and passes the rest on as they came.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prelogin {
    pub options: Vec<(u8, Vec<u8>)>,
}

impl Prelogin {
    /// # Errors
    /// An option header is cut off, an offset leaves the payload, or there are too many options.
    pub fn parse(payload: &[u8]) -> Result<Self, ProxyError> {
        let bad = || ProxyError::Malformed("mssql prelogin");
        let mut options = Vec::new();
        let mut at = 0;
        loop {
            let token = *payload.get(at).ok_or_else(bad)?;
            if token == 0xFF {
                return Ok(Self { options });
            }
            let &[o0, o1, l0, l1] = payload.get(at + 1..at + 5).ok_or_else(bad)? else {
                return Err(bad());
            };
            let offset = usize::from(u16::from_be_bytes([o0, o1]));
            let len = usize::from(u16::from_be_bytes([l0, l1]));
            let data = payload
                .get(offset..offset + len)
                .ok_or(ProxyError::Malformed("mssql prelogin option"))?;
            options.push((token, data.to_vec()));
            at += 5;
            if options.len() > MAX_PRELOGIN_OPTIONS {
                return Err(ProxyError::Malformed("mssql prelogin has too many options"));
            }
        }
    }

    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let table = self.options.len() * 5 + 1;
        let mut head = Vec::with_capacity(table);
        let mut data = Vec::new();
        for (token, bytes) in &self.options {
            let offset = u16::try_from(table + data.len()).unwrap_or(u16::MAX);
            let len = u16::try_from(bytes.len()).unwrap_or(u16::MAX);
            head.push(*token);
            head.extend(offset.to_be_bytes());
            head.extend(len.to_be_bytes());
            data.extend_from_slice(bytes);
        }
        head.push(0xFF);
        [head, data].concat()
    }

    #[must_use]
    pub fn get(&self, token: u8) -> Option<&[u8]> {
        self.options.iter().find(|(t, _)| *t == token).map(|(_, data)| data.as_slice())
    }

    /// The ENCRYPTION option, which every PRELOGIN must have.
    #[must_use]
    pub fn encryption(&self) -> Option<u8> {
        self.get(TOKEN_ENCRYPTION).and_then(|d| d.first().copied())
    }

    /// True when the sender asks for MARS.
    #[must_use]
    pub fn wants_mars(&self) -> bool {
        self.get(TOKEN_MARS).and_then(|d| d.first()).is_some_and(|b| *b != 0)
    }

    /// Replaces the data of `token`, when the option exists.
    pub fn set(&mut self, token: u8, value: u8) {
        if let Some((_, data)) = self.options.iter_mut().find(|(t, _)| *t == token) {
            *data = vec![value];
        }
    }

    pub fn set_encryption(&mut self, value: u8) {
        self.set(TOKEN_ENCRYPTION, value);
    }

    pub fn clear_mars(&mut self) {
        self.set(TOKEN_MARS, 0);
    }

    /// The PRELOGIN that replay answers with: no encryption, no MARS, and no instance check.
    #[must_use]
    pub fn replay_response() -> Self {
        let version = vec![16, 0, 0x0F, 0xA0, 0, 0];
        Self {
            options: vec![
                (TOKEN_VERSION, version),
                (TOKEN_ENCRYPTION, vec![ENCRYPT_NOT_SUP]),
                (2, vec![0]),
                (TOKEN_MARS, vec![0]),
            ],
        }
    }
}

/// What the proxy needs from a LOGIN7 message. It keeps no credential: the user name, the
/// password, the SSPI blob, and the new password are never copied out of the message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Login7 {
    pub tds_version: u32,
    pub packet_size: u32,
    pub database: String,
    /// The client asks for SSPI or federated authentication, which continue the login with
    /// more messages.
    pub multi_round: bool,
}

const LOGIN7_FIXED: usize = 94;
const FLAG_INT_SECURITY: u8 = 0x80;
const FLAG_EXTENSION: u8 = 0x10;
const FEATURE_FED_AUTH: u8 = 0x02;
const MAX_FEATURES: usize = 64;

impl Login7 {
    /// # Errors
    /// The message is shorter than the fixed part or a field leaves the message.
    pub fn parse(payload: &[u8]) -> Result<Self, ProxyError> {
        let bad = || ProxyError::Malformed("mssql login7");
        if payload.len() < LOGIN7_FIXED {
            return Err(bad());
        }
        let u32_at = |at: usize| {
            u32::from_le_bytes([payload[at], payload[at + 1], payload[at + 2], payload[at + 3]])
        };
        let u16_at = |at: usize| usize::from(u16::from_le_bytes([payload[at], payload[at + 1]]));
        let (offset, chars) = (u16_at(68), u16_at(70));
        let raw = payload.get(offset..offset + chars * 2).ok_or_else(bad)?;
        let database = crate::mssql_request::utf16(raw)?;
        let sspi = u16_at(80) != 0 || u32_at(90) != 0;
        let integrated = payload[25] & FLAG_INT_SECURITY != 0;
        // The extension offset points at a 4-byte field that holds the offset of the features.
        let fed_auth = payload[27] & FLAG_EXTENSION != 0 && {
            let field = payload.get(u16_at(56)..u16_at(56) + 4).ok_or_else(bad)?;
            has_fed_auth(payload, u32::from_le_bytes([field[0], field[1], field[2], field[3]]))?
        };
        Ok(Self {
            tds_version: u32_at(4),
            packet_size: u32_at(8),
            database,
            multi_round: sspi || integrated || fed_auth,
        })
    }
}

/// True when the feature extension at `at` holds the federated authentication feature.
fn has_fed_auth(payload: &[u8], at: u32) -> Result<bool, ProxyError> {
    let mut pos = usize::try_from(at).map_err(|_| ProxyError::Malformed("mssql login7"))?;
    for _ in 0..MAX_FEATURES {
        match payload.get(pos) {
            Some(&0xFF) => return Ok(false),
            Some(&id) => {
                if id == FEATURE_FED_AUTH {
                    return Ok(true);
                }
                let len =
                    payload.get(pos + 1..pos + 5).ok_or(ProxyError::Malformed("mssql login7"))?;
                let len = u32::from_le_bytes([len[0], len[1], len[2], len[3]]);
                pos = usize::try_from(len)
                    .ok()
                    .and_then(|len| pos.checked_add(5)?.checked_add(len))
                    .ok_or(ProxyError::Malformed("mssql login7"))?;
            }
            None => return Err(ProxyError::Malformed("mssql login7")),
        }
    }
    Err(ProxyError::Malformed("mssql login7 has too many features"))
}

/// How a login reply ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginOutcome {
    /// `LOGINACK`: the server accepted the login.
    Accepted,
    /// `ERROR` and no `LOGINACK`: the server refused it.
    Refused,
    /// Anything else, such as an SSPI challenge, which needs more messages.
    Continues,
}

/// Reads the tokens of a login reply up to its first `DONE`.
#[must_use]
pub fn login_outcome(payload: &[u8]) -> LoginOutcome {
    let (mut pos, mut error) = (0, false);
    while let Some(&token) = payload.get(pos) {
        match token {
            0xAD => return LoginOutcome::Accepted,
            0xAA => error = true,
            0xFD => {
                return if error { LoginOutcome::Refused } else { LoginOutcome::Continues };
            }
            0xE3 | 0xAB => {}
            _ => return LoginOutcome::Continues,
        }
        let Some(len) = payload.get(pos + 1..pos + 3) else { return LoginOutcome::Continues };
        pos += 3 + usize::from(u16::from_le_bytes([len[0], len[1]]));
    }
    LoginOutcome::Continues
}

/// True when the message ends with a `DONE` token that acknowledges an attention.
#[must_use]
pub fn ends_with_attention(payload: &[u8]) -> bool {
    const DONE_LEN: usize = 13;
    const DONE_ATTN: u16 = 0x0020;
    let Some(tail) = payload.len().checked_sub(DONE_LEN).and_then(|at| payload.get(at..)) else {
        return false;
    };
    tail[0] == 0xFD && u16::from_le_bytes([tail[1], tail[2]]) & DONE_ATTN != 0
}
