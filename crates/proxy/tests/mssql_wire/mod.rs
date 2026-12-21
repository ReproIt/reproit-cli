//! Builders for TDS messages that a client sends, and a fake SQL Server for one connection.

#![allow(dead_code)] // Each test binary uses a different part of this module.

use std::sync::{Arc, Mutex};

use reproit_proxy::mssql_codec::{LOGIN7, PRELOGIN, Prelogin, RESPONSE, encode_message};
use reproit_proxy::mssql_tokens::{done, login_reply};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

pub fn utf16(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

/// The `ALL_HEADERS` block with a transaction descriptor, as drivers send it.
pub fn all_headers(descriptor: u64) -> Vec<u8> {
    let mut out = 22u32.to_le_bytes().to_vec();
    out.extend(18u32.to_le_bytes());
    out.extend(2u16.to_le_bytes());
    out.extend(descriptor.to_le_bytes());
    out.extend(1u32.to_le_bytes());
    out
}

pub fn batch_payload(sql: &str) -> Vec<u8> {
    [all_headers(0), utf16(sql)].concat()
}

/// One parameter: name, flags, `TYPE_INFO`, and the value with its length prefix.
pub fn param(name: &str, flags: u8, info: &[u8], value: &[u8]) -> Vec<u8> {
    let mut out = vec![u8::try_from(name.encode_utf16().count()).unwrap()];
    out.extend(utf16(name));
    out.push(flags);
    out.extend(info);
    out.extend(value);
    out
}

pub const NVARCHAR_INFO: [u8; 8] = [0xE7, 0x40, 0x1F, 9, 4, 0xD0, 0, 0x34];
pub const NVARCHAR_MAX_INFO: [u8; 8] = [0xE7, 0xFF, 0xFF, 9, 4, 0xD0, 0, 0x34];

pub fn nvarchar(text: &str) -> Vec<u8> {
    let data = utf16(text);
    [&u16::try_from(data.len()).unwrap().to_le_bytes()[..], &data].concat()
}

pub fn nvarchar_plp(text: &str) -> Vec<u8> {
    let data = utf16(text);
    let mut out = (data.len() as u64).to_le_bytes().to_vec();
    out.extend(u32::try_from(data.len()).unwrap().to_le_bytes());
    out.extend(&data);
    out.extend(0u32.to_le_bytes());
    out
}

/// An INTN(4) parameter value.
pub fn int4(n: i32) -> Vec<u8> {
    [&[4u8][..], &n.to_le_bytes()].concat()
}

pub fn sp_executesql(stmt: &str, declared: &str, params: &[Vec<u8>]) -> Vec<u8> {
    let mut out = all_headers(0);
    out.extend([0xFF, 0xFF, 10, 0, 0, 0]);
    out.extend(param("", 0, &NVARCHAR_INFO, &nvarchar(stmt)));
    out.extend(param("", 0, &NVARCHAR_INFO, &nvarchar(declared)));
    for p in params {
        out.extend(p);
    }
    out
}

/// A LOGIN7 payload with the user name and obfuscated password, and a database.
pub fn login7(user: &str, password: &str, database: &str, extra: impl Fn(&mut Vec<u8>)) -> Vec<u8> {
    let mut fixed = vec![0u8; 94];
    fixed[4..8].copy_from_slice(&0x7400_0004u32.to_le_bytes());
    fixed[8..12].copy_from_slice(&8000u32.to_le_bytes());
    let obfuscated: Vec<u8> = utf16(password).iter().map(|b| b.rotate_left(4) ^ 0xA5).collect();
    let fields: [(usize, Vec<u8>); 4] =
        [(36, utf16("host")), (40, utf16(user)), (44, obfuscated), (68, utf16(database))];
    let mut data = Vec::new();
    for (at, bytes) in fields {
        let offset = u16::try_from(94 + data.len()).unwrap();
        fixed[at..at + 2].copy_from_slice(&offset.to_le_bytes());
        fixed[at + 2..at + 4]
            .copy_from_slice(&u16::try_from(bytes.len() / 2).unwrap().to_le_bytes());
        data.extend(bytes);
    }
    let mut out = [fixed, data].concat();
    extra(&mut out);
    let len = u32::try_from(out.len()).unwrap();
    out[..4].copy_from_slice(&len.to_le_bytes());
    out
}

pub fn prelogin(encryption: u8, mars: u8) -> Vec<u8> {
    let version = vec![0x10, 0, 0, 0, 0, 0];
    let pre = Prelogin {
        options: vec![(0, version), (1, vec![encryption]), (2, vec![0]), (4, vec![mars])],
    };
    encode_message(PRELOGIN, &pre.encode(), 4096, 0)
}

pub type Seen = Arc<Mutex<Vec<(u8, Vec<u8>)>>>;

/// A server for one connection: `PRELOGIN` gets `NOT_SUP`, `LOGIN7` gets `LOGINACK`, and every other
/// message gets `reply(kind, payload)` as the token stream. It records each message it reads.
pub async fn fake_server(
    reply: impl Fn(u8, &[u8]) -> Vec<u8> + Send + 'static,
) -> (String, Seen, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let seen: Seen = Arc::default();
    let log = Arc::clone(&seen);
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = Vec::new();
        loop {
            while let Some((kind, payload, used)) = raw_message(&buf) {
                buf.drain(..used);
                log.lock().unwrap().push((kind, payload.clone()));
                let tokens = match kind {
                    PRELOGIN => {
                        let out = Prelogin::replay_response().encode();
                        socket.write_all(&encode_message(RESPONSE, &out, 4096, 0)).await.unwrap();
                        continue;
                    }
                    LOGIN7 => login_reply("shop", 4096, 0x7400_0004),
                    kind => reply(kind, &payload),
                };
                socket.write_all(&encode_message(RESPONSE, &tokens, 4096, 0)).await.unwrap();
            }
            let mut chunk = [0u8; 4096];
            match socket.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
    });
    (addr, seen, task)
}

pub fn done_reply() -> Vec<u8> {
    done(0x10, 0xC1, 1)
}

/// One message with no check of the packet type, so that the fake can read what a proxy relays.
fn raw_message(buf: &[u8]) -> Option<(u8, Vec<u8>, usize)> {
    let (mut pos, mut payload) = (0, Vec::new());
    loop {
        let head = buf.get(pos..pos + 8)?;
        let len = usize::from(u16::from_be_bytes([head[2], head[3]]));
        let body = buf.get(pos + 8..pos + len)?;
        payload.extend_from_slice(body);
        pos += len;
        if head[1] & 1 != 0 {
            return Some((buf[0], payload, pos));
        }
    }
}
