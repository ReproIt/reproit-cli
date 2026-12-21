//! TDS token streams that replay writes itself: the login reply, `DONE`, `ERROR`, and the
//! transaction `ENVCHANGE` tokens.

pub const DONE: u8 = 0xFD;
pub const DONE_FINAL: u16 = 0x00;
pub const DONE_ERROR: u16 = 0x02;
pub const DONE_COUNT: u16 = 0x10;
pub const DONE_ATTN: u16 = 0x20;
/// `SELECT`, the command code that drivers expect for a result set.
pub const CMD_SELECT: u16 = 0x00C1;

/// The default collation of SQL Server (`SQL_Latin1_General_CP1_CI_AS`).
pub const DEFAULT_COLLATION: [u8; 5] = [0x09, 0x04, 0xD0, 0x00, 0x34];
const TDS_74: u32 = 0x7400_0004;

#[must_use]
pub fn done(status: u16, command: u16, rows: u64) -> Vec<u8> {
    let mut out = vec![DONE];
    out.extend(status.to_le_bytes());
    out.extend(command.to_le_bytes());
    out.extend(rows.to_le_bytes());
    out
}

#[must_use]
pub fn error(number: u32, message: &str) -> Vec<u8> {
    // Class 16 is a user error that leaves the connection open.
    let mut body = number.to_le_bytes().to_vec();
    body.extend([1, 16]);
    let units: Vec<u16> = message.encode_utf16().take(4000).collect();
    body.extend(u16::try_from(units.len()).unwrap_or(0).to_le_bytes());
    body.extend(units.iter().flat_map(|u| u.to_le_bytes()));
    b_varchar(&mut body, "reproit");
    b_varchar(&mut body, "");
    body.extend(1u32.to_le_bytes());
    let mut out = vec![0xAA];
    out.extend(u16::try_from(body.len()).unwrap_or(u16::MAX).to_le_bytes());
    out.extend(body);
    out
}

fn b_varchar(out: &mut Vec<u8>, text: &str) {
    let units: Vec<u16> = text.encode_utf16().take(255).collect();
    out.push(u8::try_from(units.len()).unwrap_or(0));
    out.extend(units.iter().flat_map(|u| u.to_le_bytes()));
}

fn envchange(kind: u8, new: &[u8], old: &[u8]) -> Vec<u8> {
    let len = 1 + new.len() + old.len();
    let mut out = vec![0xE3];
    out.extend(u16::try_from(len).unwrap_or(u16::MAX).to_le_bytes());
    out.push(kind);
    out.extend_from_slice(new);
    out.extend_from_slice(old);
    out
}

fn text_env(kind: u8, new: &str, old: &str) -> Vec<u8> {
    let (mut n, mut o) = (Vec::new(), Vec::new());
    b_varchar(&mut n, new);
    b_varchar(&mut o, old);
    envchange(kind, &n, &o)
}

fn bytes_env(kind: u8, new: &[u8], old: &[u8]) -> Vec<u8> {
    let b = |v: &[u8]| [&[u8::try_from(v.len()).unwrap_or(0)][..], v].concat();
    envchange(kind, &b(new), &b(old))
}

/// The `ENVCHANGE` that a transaction manager request gets: begin (8), commit (9), rollback
/// (10). The descriptor is the number that the client echoes in later requests.
#[must_use]
pub fn transaction_env(verb: &str, descriptor: u64) -> Option<Vec<u8>> {
    let (id, empty) = (descriptor.to_le_bytes(), [0u8; 0]);
    match verb {
        "begin" => Some(bytes_env(8, &id, &empty)),
        "commit" => Some(bytes_env(9, &empty, &id)),
        "rollback" => Some(bytes_env(10, &empty, &id)),
        _ => None,
    }
}

/// The reply to LOGIN7 that replay makes: the database, language, collation, and packet size,
/// then `LOGINACK` and `DONE`, for a capture with no recorded login.
#[must_use]
pub fn login_reply(database: &str, packet_size: u32, client_version: u32) -> Vec<u8> {
    let database = if database.is_empty() { "master" } else { database };
    let version = client_version.min(TDS_74);
    let mut ack = vec![1];
    ack.extend(version.to_be_bytes());
    b_varchar(&mut ack, "Microsoft SQL Server");
    ack.extend([16, 0, 0x0F, 0xA0]);
    let mut out = text_env(1, database, "master");
    out.extend(text_env(2, "us_english", ""));
    out.extend(bytes_env(7, &DEFAULT_COLLATION, &[]));
    out.extend(text_env(4, &packet_size.to_string(), "4096"));
    out.push(0xAD);
    out.extend(u16::try_from(ack.len()).unwrap_or(u16::MAX).to_le_bytes());
    out.extend(ack);
    out.extend(done(DONE_FINAL, 0, 0));
    out
}

/// What a recorded login reply says that replay must repeat. Replay uses the reply as it was,
/// because it holds what the server acknowledged for the client.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RecordedLogin {
    /// The new value of `ENVCHANGE` type 4, which is text.
    pub packet_size: Option<usize>,
    /// True when the server acknowledged column encryption. Then every `COLMETADATA` has a key
    /// table count after its column count, and `SqlClient` reads it even for plain columns.
    pub column_encryption: bool,
}

const FEATURE_COLUMN_ENCRYPTION: u8 = 4;
const FEATURE_END: u8 = 0xFF;
const MAX_FEATURES: usize = 32;

#[must_use]
pub fn recorded_login(reply: &[u8]) -> RecordedLogin {
    let mut found = RecordedLogin::default();
    let mut pos = 0;
    while let Some(&token) = reply.get(pos) {
        if token == 0xAE {
            found.column_encryption = acknowledges(reply.get(pos + 1..).unwrap_or_default());
            break;
        }
        let Some(len) =
            reply.get(pos + 1..pos + 3).map(|b| usize::from(u16::from_le_bytes([b[0], b[1]])))
        else {
            break;
        };
        let Some(body) = reply.get(pos + 3..pos + 3 + len) else { break };
        if !matches!(token, 0xE3 | 0xAB | 0xAD | 0xAA) {
            break;
        }
        if token == 0xE3 && body.first() == Some(&4) {
            found.packet_size = packet_size(body);
        }
        pos += 3 + len;
    }
    found
}

fn packet_size(body: &[u8]) -> Option<usize> {
    let chars = usize::from(*body.get(1)?);
    let text = crate::mssql_request::utf16(body.get(2..2 + chars * 2)?).ok()?;
    text.parse().ok()
}

/// True when the `FEATUREEXTACK` entries in `features` include column encryption.
fn acknowledges(mut features: &[u8]) -> bool {
    for _ in 0..MAX_FEATURES {
        let Some((&id, rest)) = features.split_first() else { return false };
        if id == FEATURE_END {
            return false;
        }
        if id == FEATURE_COLUMN_ENCRYPTION {
            return true;
        }
        let Some(len) = rest.get(..4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])) else {
            return false;
        };
        let Some(next) = usize::try_from(len).ok().and_then(|n| rest.get(4 + n..)) else {
            return false;
        };
        features = next;
    }
    false
}
