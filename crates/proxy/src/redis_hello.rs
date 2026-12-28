//! `HELLO` and `AUTH` in replay. Replay has no real credentials, so it takes any. A recorded
//! reply to the same masked arguments wins, and else the proxy answers as Redis does.

use reproit_record::RedisValue;

use crate::redis_fit::fit;
use crate::resp::encode_value;

const NOT_INTEGER: &[u8] = b"-ERR Protocol version is not an integer or out of range\r\n";
const NOPROTO: &[u8] = b"-NOPROTO unsupported protocol version\r\n";
// The option is not repeated, because a wrong command can put a password in its place.
const BAD_OPTION: &[u8] = b"-ERR Syntax error in HELLO\r\n";
const BAD_AUTH: &[u8] = b"-ERR wrong number of arguments for 'auth' command\r\n";

/// The protocol that a `HELLO` asks for: `true` for RESP3, and `None` when it names none, which
/// keeps the protocol of the connection.
///
/// # Errors
/// The reply of Redis to a `HELLO` or `AUTH` that it refuses with any credentials.
pub(crate) fn protocol(name: &str, args: &[Vec<u8>]) -> Result<Option<bool>, &'static [u8]> {
    match name {
        "AUTH" if !(2..=3).contains(&args.len()) => Err(BAD_AUTH),
        "HELLO" => hello_protocol(args),
        _ => Ok(None),
    }
}

fn hello_protocol(args: &[Vec<u8>]) -> Result<Option<bool>, &'static [u8]> {
    let Some(version) = args.get(1) else { return Ok(None) };
    let number = std::str::from_utf8(version).ok().and_then(|text| text.parse::<i64>().ok());
    let resp3 = match number.ok_or(NOT_INTEGER)? {
        2 => false,
        3 => true,
        _ => return Err(NOPROTO),
    };
    let mut rest = &args[2..];
    while let Some(option) = rest.first() {
        let values = if option.eq_ignore_ascii_case(b"AUTH") {
            2
        } else if option.eq_ignore_ascii_case(b"SETNAME") {
            1
        } else {
            return Err(BAD_OPTION);
        };
        rest = rest.get(values + 1..).ok_or(BAD_OPTION)?;
    }
    Ok(Some(resp3))
}

/// The reply to a `HELLO` with no recorded reply: a standalone primary with no modules.
pub(crate) fn server_info(resp3: bool) -> Vec<u8> {
    let bulk = |text: &str| RedisValue::Bulk(text.as_bytes().to_vec());
    let fields = vec![
        bulk("server"),
        bulk("redis"),
        bulk("version"),
        bulk("7.4.0"),
        bulk("proto"),
        RedisValue::Int(if resp3 { 3 } else { 2 }),
        bulk("id"),
        RedisValue::Int(1),
        bulk("mode"),
        bulk("standalone"),
        bulk("role"),
        bulk("master"),
        bulk("modules"),
        RedisValue::Array(Vec::new()),
    ];
    let flat = encode_value(&RedisValue::Array(fields), resp3);
    fit(&[b"HELLO".to_vec()], &flat, resp3).unwrap_or(flat)
}
