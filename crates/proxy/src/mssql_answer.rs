//! SQL Server replies for answers (`--answer` files and authored captures): a result set with
//! typed nullable columns, a row count, or an error, as TDS tokens.

use reproit_record::{Answer, MssqlCell, MssqlType};

use crate::mssql_tokens::{
    CMD_SELECT, DEFAULT_COLLATION, DONE_COUNT, DONE_ERROR, DONE_FINAL, done, error, transaction_env,
};

/// The most UTF-16 units of an `nvarchar(n)` column. Longer values need `nvarchar(max)`.
const DONE_LEN: usize = 13;
const DONE_MORE: u8 = 0x01;
const DONE_IN_PROC: u8 = 0xFF;
const DONE_PROC: u8 = 0xFE;
const RETURN_STATUS: u8 = 0x79;
const PROC_COMMAND: u16 = 0x00E0;
const NVARCHAR_UNITS: usize = 4000;
/// `datetime2(7)`: ticks of 100 ns.
const DATETIME2_SCALE: u8 = 7;
const PLP_MARK: u16 = 0xFFFF;
const NVARCHAR_BYTES: u16 = 8000;

/// What the reply to one request depends on besides the answer.
#[derive(Clone, Copy, Debug, Default)]
pub struct Context<'a> {
    /// The first word of a transaction manager request, which needs an `ENVCHANGE`.
    pub verb: Option<&'a str>,
    /// The transaction descriptor that the `ENVCHANGE` carries.
    pub txn: u64,
    /// True for an RPC. Its reply ends with a return status and `DONEPROC`, and `SqlClient`
    /// fails on a plain `DONE` there.
    pub rpc: bool,
    /// True when the login acknowledged column encryption. `COLMETADATA` then carries a key
    /// table count, and the client misreads the columns without it.
    pub column_encryption: bool,
}

/// The token stream for `answer`, or `None` for an answer of another protocol.
#[must_use]
pub fn encode_answer(answer: &Answer, context: &Context<'_>) -> Option<Vec<u8>> {
    let mut out = tokens(answer, context)?;
    if context.rpc {
        procedure_end(&mut out);
    }
    Some(out)
}

/// Turns the closing `DONE` of an RPC reply into `DONEINPROC`, `RETURNSTATUS`, and `DONEPROC`.
fn procedure_end(out: &mut Vec<u8>) {
    let at = out.len() - DONE_LEN;
    let status = u16::from_le_bytes([out[at + 1], out[at + 2]]);
    if status & DONE_ERROR == 0 {
        out[at] = DONE_IN_PROC;
        // MORE says that the return status and `DONEPROC` follow. Without it the client
        // ends the reply here and reads them as the next one.
        out[at + 1] |= DONE_MORE;
        out.extend([RETURN_STATUS, 0, 0, 0, 0]);
    }
    let mut end = done(status & !DONE_COUNT, PROC_COMMAND, 0);
    end[0] = DONE_PROC;
    out.extend(end);
}

fn tokens(answer: &Answer, context: &Context<'_>) -> Option<Vec<u8>> {
    let (verb, txn) = (context.verb, context.txn);
    Some(match answer {
        Answer::MssqlOk { affected_rows } => {
            let mut out = verb.and_then(|v| transaction_env(v, txn)).unwrap_or_default();
            let (status, rows) =
                if verb.is_some() { (DONE_FINAL, 0) } else { (DONE_COUNT, *affected_rows) };
            out.extend(done(status, 0, rows));
            out
        }
        Answer::MssqlError { number, message } => {
            [error(*number, message), done(DONE_ERROR, 0, 0)].concat()
        }
        Answer::MssqlRows { columns, types, rows } => {
            let mut out = metadata(columns, types, rows, context.column_encryption);
            for row in rows {
                out.push(0xD1);
                for (cell, kind) in row.iter().zip(types) {
                    value(&mut out, *kind, cell, wide(types, rows, row, cell));
                }
            }
            out.extend(done(DONE_COUNT, CMD_SELECT, rows.len() as u64));
            out
        }
        _ => return None,
    })
}

/// True when the text of `cell` needs `nvarchar(max)`.
fn wide(_: &[MssqlType], _: &[Vec<MssqlCell>], _: &[MssqlCell], cell: &MssqlCell) -> bool {
    matches!(cell, MssqlCell::Text(t) if t.encode_utf16().count() > NVARCHAR_UNITS)
}

/// The columns that hold a text longer than `NVARCHAR_UNITS`.
fn max_columns(types: &[MssqlType], rows: &[Vec<MssqlCell>]) -> Vec<bool> {
    (0..types.len()).map(|i| rows.iter().any(|r| wide(types, rows, r, &r[i]))).collect()
}

fn metadata(
    columns: &[String],
    types: &[MssqlType],
    rows: &[Vec<MssqlCell>],
    key_table: bool,
) -> Vec<u8> {
    let long = max_columns(types, rows);
    let mut out = vec![0x81];
    out.extend(u16::try_from(columns.len()).unwrap_or(0).to_le_bytes());
    if key_table {
        out.extend(0u16.to_le_bytes());
    }
    for ((name, kind), long) in columns.iter().zip(types).zip(long) {
        out.extend(0u32.to_le_bytes());
        out.extend(0x0009u16.to_le_bytes()); // Nullable and updateable.
        out.extend(type_info(*kind, long));
        let units: Vec<u16> = name.encode_utf16().take(128).collect();
        out.push(u8::try_from(units.len()).unwrap_or(0));
        out.extend(units.iter().flat_map(|u| u.to_le_bytes()));
    }
    out
}

fn type_info(kind: MssqlType, long: bool) -> Vec<u8> {
    match kind {
        MssqlType::Tinyint => vec![0x26, 1],
        MssqlType::Smallint => vec![0x26, 2],
        MssqlType::Int => vec![0x26, 4],
        MssqlType::Bigint => vec![0x26, 8],
        MssqlType::Bit => vec![0x68, 1],
        MssqlType::Float => vec![0x6D, 8],
        MssqlType::Uniqueidentifier => vec![0x24, 16],
        MssqlType::Decimal { precision, scale } => {
            vec![0x6A, decimal_len(precision), precision, scale]
        }
        MssqlType::Datetime2 => vec![0x2A, DATETIME2_SCALE],
        MssqlType::Date => vec![0x28],
        MssqlType::Nvarchar => {
            let max = if long { PLP_MARK } else { NVARCHAR_BYTES };
            [&[0xE7][..], &max.to_le_bytes(), &DEFAULT_COLLATION].concat()
        }
    }
}

fn value(out: &mut Vec<u8>, kind: MssqlType, cell: &MssqlCell, long: bool) {
    if let MssqlType::Nvarchar = kind {
        return text(out, cell, long);
    }
    let bytes: Vec<u8> = match (kind, cell) {
        (MssqlType::Tinyint, MssqlCell::Int(n)) => vec![u8::try_from(*n).unwrap_or(0)],
        (MssqlType::Smallint, MssqlCell::Int(n)) => {
            i16::try_from(*n).unwrap_or(0).to_le_bytes().to_vec()
        }
        (MssqlType::Int, MssqlCell::Int(n)) => {
            i32::try_from(*n).unwrap_or(0).to_le_bytes().to_vec()
        }
        (MssqlType::Bigint, MssqlCell::Int(n)) => n.to_le_bytes().to_vec(),
        (MssqlType::Bit, MssqlCell::Bool(b)) => vec![u8::from(*b)],
        (MssqlType::Float, MssqlCell::Float(f)) => f.to_le_bytes().to_vec(),
        (MssqlType::Uniqueidentifier, MssqlCell::Guid(g)) => guid_wire(g),
        (MssqlType::Decimal { precision, .. }, MssqlCell::Decimal { negative, magnitude }) => {
            let len = usize::from(decimal_len(precision)) - 1;
            let sign = u8::from(!*negative);
            [&[sign][..], &magnitude.to_le_bytes()[..len]].concat()
        }
        (MssqlType::Datetime2, MssqlCell::Datetime2 { days, ticks }) => {
            [&ticks.to_le_bytes()[..5], &days.to_le_bytes()[..3]].concat()
        }
        (MssqlType::Date, MssqlCell::Date { days }) => days.to_le_bytes()[..3].to_vec(),
        _ => vec![],
    };
    out.push(u8::try_from(bytes.len()).unwrap_or(0));
    out.extend(bytes);
}

/// The bytes of a decimal's magnitude by precision: 4, 8, 12, or 16, after the sign byte.
fn decimal_len(precision: u8) -> u8 {
    match precision {
        0..=9 => 5,
        10..=19 => 9,
        20..=28 => 13,
        _ => 17,
    }
}

/// A GUID on the wire: its first three groups are little-endian, the rest as written.
fn guid_wire(guid: &[u8; 16]) -> Vec<u8> {
    let mut out = guid.to_vec();
    out[..4].reverse();
    out[4..6].reverse();
    out[6..8].reverse();
    out
}

fn text(out: &mut Vec<u8>, cell: &MssqlCell, long: bool) {
    let MssqlCell::Text(text) = cell else {
        if long {
            out.extend(u64::MAX.to_le_bytes());
        } else {
            out.extend(PLP_MARK.to_le_bytes());
        }
        return;
    };
    let data: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    if long {
        out.extend((data.len() as u64).to_le_bytes());
        if !data.is_empty() {
            out.extend(u32::try_from(data.len()).unwrap_or(0).to_le_bytes());
            out.extend(&data);
        }
        out.extend(0u32.to_le_bytes());
    } else {
        out.extend(u16::try_from(data.len()).unwrap_or(0).to_le_bytes());
        out.extend(data);
    }
}
