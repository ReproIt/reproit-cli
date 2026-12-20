//! MySQL replies for answers (`--answer` files and authored captures): OK, ERR, a prepare OK,
//! and a result set. Every column is a `VAR_STRING`, so each value goes as text.

use reproit_record::Answer;

use crate::mysql_codec::encode_packet;

const VAR_STRING: u8 = 0xFD;
/// `utf8mb4_0900_ai_ci`, the MySQL 8 default.
const UTF8MB4: u16 = 255;
const AUTOCOMMIT: u16 = 0x0002;
/// `SERVER_STATUS_IN_TRANS`, which a server sets while a transaction is open.
const IN_TRANS: u16 = 0x0001;

/// The reply packets for a MySQL `answer`, or `None` for an answer of another protocol.
/// `binary` is for the rows of a `COM_STMT_EXECUTE`. `stmt_id` is the ID a prepare OK gives.
/// `in_trans` is whether a transaction is open after the statement, which drivers read from the
/// status flags.
#[must_use]
pub fn encode_answer(
    answer: &Answer,
    binary: bool,
    deprecate_eof: bool,
    stmt_id: u32,
    in_trans: bool,
) -> Option<Vec<u8>> {
    let status = if in_trans { AUTOCOMMIT | IN_TRANS } else { AUTOCOMMIT };
    let mut packets: Vec<Vec<u8>> = Vec::new();
    match answer {
        Answer::MysqlOk { affected_rows, last_insert_id } => {
            let mut ok = vec![0];
            lenenc(&mut ok, *affected_rows);
            lenenc(&mut ok, *last_insert_id);
            ok.extend(ok_tail(status));
            packets.push(ok);
        }
        Answer::MysqlError { code, message } => {
            packets
                .push([&[0xFF][..], &code.to_le_bytes(), b"#HY000", message.as_bytes()].concat());
        }
        Answer::MysqlPrepared { params } => {
            let mut ok = vec![0];
            ok.extend(stmt_id.to_le_bytes());
            ok.extend(0u16.to_le_bytes());
            ok.extend(params.to_le_bytes());
            ok.extend([0, 0, 0]);
            packets.push(ok);
            packets.extend((0..*params).map(|_| column("?")));
            if *params > 0 && !deprecate_eof {
                packets.push(eof(status));
            }
        }
        Answer::MysqlRows { columns, rows } => {
            let mut count = Vec::new();
            lenenc(&mut count, u64::try_from(columns.len()).unwrap_or(u64::MAX));
            packets.push(count);
            packets.extend(columns.iter().map(|name| column(name)));
            if !deprecate_eof {
                packets.push(eof(status));
            }
            packets.extend(
                rows.iter().map(|row| if binary { binary_row(row) } else { text_row(row) }),
            );
            // With CLIENT_DEPRECATE_EOF an OK packet with the EOF header ends the rows.
            packets.push(if deprecate_eof {
                [&[0xFE, 0, 0][..], &ok_tail(status)].concat()
            } else {
                eof(status)
            });
        }
        _ => return None,
    }
    Some((1u8..).zip(&packets).flat_map(|(seq, payload)| encode_packet(seq, payload)).collect())
}

fn ok_tail(status: u16) -> [u8; 4] {
    let [a, b] = status.to_le_bytes();
    [a, b, 0, 0]
}

fn eof(status: u16) -> Vec<u8> {
    [&[0xFE, 0, 0][..], &status.to_le_bytes()].concat()
}

fn lenenc(out: &mut Vec<u8>, n: u64) {
    match n {
        0..=250 => out.push(u8::try_from(n).unwrap_or(0)),
        251..=0xFFFF => out.extend([&[0xFC][..], &n.to_le_bytes()[..2]].concat()),
        0x1_0000..=0xFF_FFFF => out.extend([&[0xFD][..], &n.to_le_bytes()[..3]].concat()),
        _ => out.extend([&[0xFE][..], &n.to_le_bytes()[..]].concat()),
    }
}

fn lenenc_str(out: &mut Vec<u8>, text: &[u8]) {
    lenenc(out, u64::try_from(text.len()).unwrap_or(u64::MAX));
    out.extend_from_slice(text);
}

/// A column definition (protocol 41) of a `VAR_STRING` column.
fn column(name: &str) -> Vec<u8> {
    let mut def = Vec::new();
    for part in ["def", "", "", "", name, name] {
        lenenc_str(&mut def, part.as_bytes());
    }
    def.push(0x0C);
    def.extend(UTF8MB4.to_le_bytes());
    def.extend(1024u32.to_le_bytes());
    def.extend([VAR_STRING, 0, 0, 0, 0, 0]);
    def
}

fn text_row(row: &[Option<String>]) -> Vec<u8> {
    let mut out = Vec::new();
    for value in row {
        match value {
            Some(text) => lenenc_str(&mut out, text.as_bytes()),
            None => out.push(0xFB),
        }
    }
    out
}

/// A binary protocol row: a 0x00 header, the NULL bitmap with an offset of 2, then the values.
fn binary_row(row: &[Option<String>]) -> Vec<u8> {
    let mut bitmap = vec![0u8; (row.len() + 9) / 8];
    let mut values = Vec::new();
    for (i, value) in row.iter().enumerate() {
        match value {
            Some(text) => lenenc_str(&mut values, text.as_bytes()),
            None => bitmap[(i + 2) / 8] |= 1 << ((i + 2) % 8),
        }
    }
    [&[0][..], &bitmap, &values].concat()
}

/// Whether a transaction is open after `sql` ran, given whether one was open before.
#[must_use]
pub fn in_trans_after(before: bool, sql: &str) -> bool {
    let mut words = sql.split_whitespace().map(str::to_ascii_uppercase);
    match (words.next().as_deref(), words.next().as_deref()) {
        (Some("BEGIN"), _) | (Some("START"), Some("TRANSACTION")) => true,
        // ROLLBACK TO a savepoint keeps the transaction open.
        (Some("ROLLBACK"), Some("TO")) => before,
        (Some("ROLLBACK" | "COMMIT"), _) => false,
        _ => before,
    }
}
