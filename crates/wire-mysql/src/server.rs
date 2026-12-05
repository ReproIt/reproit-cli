//! The server that replays one recorded result to one driver connection.
//! It answers each query that sets up the session (`SET ...`) with OK, and
//! each other statement with the recorded result: a prepared statement in
//! the binary protocol, and a plain query in the text protocol.

use std::collections::HashSet;
use std::time::Duration;

use serde_json::Value;

use crate::column::{Column, MAX_COLUMNS};
use crate::listener::{Listener, Socket};
use crate::protocol::{self, Packets, Reader};
use crate::value;

/// Connect, set up the session, the statements, and close.
const EXCHANGE_TIME: Duration = Duration::from_secs(10);
/// A command holds a statement, or a statement ID and its parameters.
const CLIENT_PACKET_BYTES: usize = 4 << 20;
const MAX_STATEMENTS: usize = 64;
/// `sqlx` reads the version as numbers, so it has no suffix.
const SERVER_VERSION: &[u8] = b"8.0.36\0";
/// The client makes its answer to this plugin with no more packets, and
/// the server takes any answer.
const AUTH_PLUGIN: &[u8] = b"mysql_native_password\0";
/// No password is checked, so the plugin data need not be random.
const NONCE: &[u8; 20] = b"reproit-replay-nonce";
const STATUS_AUTOCOMMIT: [u8; 2] = [2, 0];
/// `ER_UNKNOWN_ERROR`, and its SQL state.
const ERROR: &[u8] = b"\xff\x51\x04#HY000";

const CLIENT_PROTOCOL_41: u32 = 1 << 9;
const CLIENT_SSL: u32 = 1 << 11;
const CLIENT_DEPRECATE_EOF: u32 = 1 << 24;
/// `LONG_PASSWORD`, `CONNECT_WITH_DB`, `PROTOCOL_41`, `TRANSACTIONS`,
/// `SECURE_CONNECTION`, `PLUGIN_AUTH`, `PLUGIN_AUTH_LENENC_CLIENT_DATA`, and
/// `DEPRECATE_EOF`. No TLS: the socket is local.
const CAPABILITIES: u32 = 0x0128_A209;

const COM_QUIT: u8 = 0x01;
const COM_QUERY: u8 = 0x03;
const COM_PING: u8 = 0x0e;
const COM_STMT_PREPARE: u8 = 0x16;
const COM_STMT_EXECUTE: u8 = 0x17;
const COM_STMT_CLOSE: u8 = 0x19;
const COM_STMT_RESET: u8 = 0x1a;

/// The recorded result, made into packets before a connection, so that a
/// value that cannot replay fails early.
pub struct Reply(Answer);

enum Answer {
    /// The column definitions, and the rows in the binary and in the text
    /// protocol.
    Rows(Vec<Vec<u8>>, Vec<Vec<u8>>, Vec<Vec<u8>>),
    /// The OK packet of a statement that returns no rows.
    Done(Vec<u8>),
}

impl Reply {
    /// The rows of a query. Each row has one value for each column, in the
    /// order of the columns, so two columns can have the same name.
    pub fn rows(columns: &[Column], rows: &[Vec<Value>]) -> Result<Reply, String> {
        if columns.is_empty() || columns.len() > MAX_COLUMNS {
            return Err(format!("rows have 1 to {MAX_COLUMNS} columns"));
        }
        let (mut binary, mut text) = (Vec::new(), Vec::new());
        for row in rows {
            if row.len() != columns.len() {
                return Err(format!("a recorded row has {} values", row.len()));
            }
            let (binary_row, text_row) = encode_row(columns, row)?;
            binary.push(binary_row);
            text.push(text_row);
        }
        let definitions = columns.iter().map(definition).collect();
        Ok(Reply(Answer::Rows(definitions, binary, text)))
    }

    /// The result of a statement that returns no rows.
    pub fn done(rows_affected: u64, last_insert_id: u64) -> Reply {
        Reply(Answer::Done(ok(rows_affected, last_insert_id)))
    }
}

/// A binary row, with a NULL bitmap that starts at bit 2, and a text row,
/// which marks NULL with 0xfb.
fn encode_row(columns: &[Column], cells: &[Value]) -> Result<(Vec<u8>, Vec<u8>), String> {
    let mut binary = vec![0; 1 + (columns.len() + 9) / 8];
    let mut text = Vec::new();
    for (index, (column, cell)) in columns.iter().zip(cells).enumerate() {
        let failed = |e| format!("column {}: {e}", column.name);
        match value::to_text(column, cell).map_err(failed)? {
            Some(cell) => protocol::put_bytes(&mut text, &cell),
            None => text.push(0xfb),
        }
        match value::to_binary(column, cell).map_err(failed)? {
            Some(cell) if value::has_length(column) => protocol::put_bytes(&mut binary, &cell),
            Some(cell) => binary.extend(cell),
            None => binary[1 + (index + 2) / 8] |= 1 << ((index + 2) % 8),
        }
    }
    Ok((binary, text))
}

/// A driver reads the name of a column from the alias, or else from the
/// original name, so both hold it.
fn definition(column: &Column) -> Vec<u8> {
    let mut out = Vec::new();
    for text in ["def", "", "", "", &column.name, &column.name] {
        protocol::put_bytes(&mut out, text.as_bytes());
    }
    // With no recorded collation: `utf8mb4_0900_ai_ci` for text, else binary.
    let default = if value::is_text(column) { 255 } else { 63 };
    out.push(0x0c); // the size of the fixed fields
    out.extend(column.charset.unwrap_or(default).to_le_bytes());
    out.extend(column.max_length.to_le_bytes());
    out.push(column.column_type.into());
    out.extend(column.flags.to_le_bytes());
    out.extend([column.decimals, 0, 0]);
    out
}

fn ok(rows_affected: u64, last_insert_id: u64) -> Vec<u8> {
    let mut packet = vec![0];
    protocol::put_int(&mut packet, rows_affected);
    protocol::put_int(&mut packet, last_insert_id);
    packet.extend(STATUS_AUTOCOMMIT);
    packet.extend([0, 0]); // no warnings
    packet
}

/// Accepts one connection on `listener` and answers it with `reply` until
/// the client quits. The whole exchange has a deadline.
pub async fn serve(listener: Listener, reply: &Reply) -> Result<(), String> {
    let exchange = async {
        let accepted = listener.accept().await;
        let socket = accepted.map_err(|e| format!("no client connection: {e}"))?;
        let session = Session {
            packets: Packets::new(socket),
            answer: &reply.0,
            statements: HashSet::new(),
            next_statement: 1,
        };
        session.run().await
    };
    let late = |_| format!("no end of the exchange in {} s", EXCHANGE_TIME.as_secs());
    tokio::time::timeout(EXCHANGE_TIME, exchange)
        .await
        .map_err(late)?
}

struct Session<'a> {
    packets: Packets<Box<dyn Socket>>,
    answer: &'a Answer,
    statements: HashSet<u32>,
    next_statement: u32,
}

impl Session<'_> {
    /// Sends an error to the client too, so that the driver tells it.
    async fn run(mut self) -> Result<(), String> {
        let result = self.exchange().await;
        if let Err(error) = &result {
            self.packets.write(&[ERROR, error.as_bytes()].concat());
            let _ = self.packets.flush().await; // the client can be gone
        }
        result
    }

    async fn exchange(&mut self) -> Result<(), String> {
        self.packets.write(&greeting());
        self.packets.flush().await?;
        let response = self.packets.read(CLIENT_PACKET_BYTES).await?;
        let capabilities = Reader(&response).u32()?;
        if capabilities & CLIENT_SSL != 0 {
            return Err("the client asks for TLS: connect with TLS off".into());
        }
        // The answers have no EOF packets, as MySQL 5.7 and later send them.
        let needed = CLIENT_PROTOCOL_41 | CLIENT_DEPRECATE_EOF;
        if capabilities & needed != needed {
            return Err("the client does not use protocol 4.1 with no EOF packets".into());
        }
        self.packets.write(&ok(0, 0));
        loop {
            self.packets.flush().await?;
            let packet = self.packets.read(CLIENT_PACKET_BYTES).await?;
            let mut r = Reader(&packet);
            match r.u8()? {
                COM_QUIT => return Ok(()),
                COM_QUERY if is_session_setup(r.0) => self.packets.write(&ok(0, 0)),
                COM_QUERY => self.answer(false),
                COM_PING => self.packets.write(&ok(0, 0)),
                COM_STMT_PREPARE => self.prepare()?,
                COM_STMT_EXECUTE => {
                    self.statement(r.u32()?)?;
                    if r.u8()? != 0 {
                        return Err("the client asks for a cursor, which replay has not".into());
                    }
                    self.answer(true);
                }
                // The client waits for no answer.
                COM_STMT_CLOSE => _ = self.statements.remove(&r.u32()?),
                COM_STMT_RESET => {
                    self.statement(r.u32()?)?;
                    self.packets.write(&ok(0, 0));
                }
                other => return Err(format!("command {other:#04x} is not supported in replay")),
            }
        }
    }

    fn statement(&self, id: u32) -> Result<(), String> {
        let prepared = self.statements.contains(&id).then_some(());
        prepared.ok_or_else(|| format!("statement {id} is not prepared"))
    }

    /// The answer tells no parameters, because the server does not read
    /// them.
    fn prepare(&mut self) -> Result<(), String> {
        if self.statements.len() == MAX_STATEMENTS {
            return Err(format!("more than {MAX_STATEMENTS} statements are open"));
        }
        let id = self.next_statement;
        self.next_statement = id.wrapping_add(1);
        self.statements.insert(id);
        let definitions = match self.answer {
            Answer::Rows(definitions, ..) => definitions.as_slice(),
            Answer::Done(_) => &[],
        };
        // `Reply::rows` allows at most `MAX_COLUMNS` columns.
        let columns = u16::try_from(definitions.len()).unwrap_or(u16::MAX);
        let mut packet = vec![0];
        packet.extend(id.to_le_bytes());
        packet.extend(columns.to_le_bytes());
        packet.extend([0, 0, 0, 0, 0]); // no parameters, a filler, and no warnings
        self.packets.write(&packet);
        for definition in definitions {
            self.packets.write(definition);
        }
        Ok(())
    }

    fn answer(&mut self, binary: bool) {
        let (definitions, rows) = match self.answer {
            Answer::Done(ok) => return self.packets.write(ok),
            Answer::Rows(definitions, rows, _) if binary => (definitions, rows),
            Answer::Rows(definitions, _, rows) => (definitions, rows),
        };
        let mut count = Vec::new();
        protocol::put_int(&mut count, definitions.len() as u64);
        self.packets.write(&count);
        for packet in definitions.iter().chain(rows) {
            self.packets.write(packet);
        }
        // The end of the rows: an OK packet with the header of an EOF packet.
        let end = [0xfe, 0, 0, STATUS_AUTOCOMMIT[0], STATUS_AUTOCOMMIT[1], 0, 0];
        self.packets.write(&end);
    }
}

/// Handshake v10: the version, the plugin data in two parts, and what the
/// server can do.
fn greeting() -> Vec<u8> {
    let capabilities = CAPABILITIES.to_le_bytes();
    let mut out = vec![10];
    out.extend(SERVER_VERSION);
    out.extend(1_u32.to_le_bytes()); // the connection ID
    out.extend(&NONCE[..8]);
    out.push(0);
    out.extend(&capabilities[..2]);
    out.push(255); // the collation `utf8mb4_0900_ai_ci`
    out.extend(STATUS_AUTOCOMMIT);
    out.extend(&capabilities[2..]);
    out.push(21); // the size of the plugin data and its end
    out.extend([0; 10]);
    out.extend(&NONCE[8..]);
    out.push(0);
    out.extend(AUTH_PLUGIN);
    out
}

/// A query such as the `SET NAMES` and `SET time_zone` that a driver sends
/// when it connects.
fn is_session_setup(sql: &[u8]) -> bool {
    let start = sql.iter().position(|b| !b.is_ascii_whitespace());
    let sql = &sql[start.unwrap_or(sql.len())..];
    sql.len() > 4 && sql[..3].eq_ignore_ascii_case(b"SET") && sql[3].is_ascii_whitespace()
}

#[cfg(test)]
mod tests;
