//! Asks one MongoDB host for its role, so that record mode can give the proxy the one host of a
//! replica set that accepts writes.

use std::time::Duration;

use bson::rawdoc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::mongo_wire::{Header, OP_MSG, encode_op_msg, mongo_message, reply_doc};
use crate::{ProxyError, Stats, UpstreamTls, connect_server};

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// A `hello` reply is a few kilobytes, also for the largest replica set.
const MAX_HELLO_BYTES: usize = 64 * 1024;

/// What a `hello` reply says about the host that sent it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MongoRole {
    /// The host accepts writes: a primary, a standalone, or a mongos.
    pub writable: bool,
    /// The `host:port` that a replica set member names as its primary.
    pub primary: Option<String>,
}

/// Sends `hello` to `addr`, with TLS when `tls` is set.
///
/// # Errors
/// The host does not answer within 5 s, the connection or the TLS handshake fails, or the reply
/// is not a valid MongoDB message of at most 64 KiB.
pub async fn mongo_primary(addr: &str, tls: Option<&UpstreamTls>) -> Result<MongoRole, ProxyError> {
    tokio::time::timeout(PROBE_TIMEOUT, hello(addr, tls)).await.map_err(|_| ProxyError::Timeout)?
}

async fn hello(addr: &str, tls: Option<&UpstreamTls>) -> Result<MongoRole, ProxyError> {
    let mut server = connect_server(addr, tls, &Stats::default()).await?;
    let head = Header { request_id: 1, response_to: 0, op_code: OP_MSG };
    let command = rawdoc! {"hello": 1, "$db": "admin"};
    server.write_all(&encode_op_msg(head, 0, command.as_bytes(), &[])).await?;
    server.flush().await?;
    let mut buf = Vec::new();
    loop {
        if let Some((head, len)) = mongo_message(&buf)? {
            let reply = reply_doc(&buf[..len], head.op_code)?;
            return Ok(MongoRole {
                writable: reply.get_bool("isWritablePrimary").unwrap_or(false),
                primary: reply.get_str("primary").ok().map(str::to_owned),
            });
        }
        if buf.len() > MAX_HELLO_BYTES {
            return Err(ProxyError::Malformed("hello reply is too long"));
        }
        if server.read_buf(&mut buf).await? == 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
        }
    }
}
