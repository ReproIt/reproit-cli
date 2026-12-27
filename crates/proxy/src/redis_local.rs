//! The commands whose reply follows from the command and the state of the connection: `ECHO`, and
//! the subscription that StackExchange.Redis keeps on a connection of its own to hear of a new
//! primary. Record relays them and keeps nothing. Replay answers them. Any other channel is
//! pub/sub of the app: its messages are not recorded, so replay must not accept it.

use reproit_record::RedisValue;

use crate::resp::encode_value;

const CONTROL_CHANNEL: &[u8] = b"__Booksleeve_MasterChanged";
/// The key that StackExchange.Redis reads when it connects, to choose between two primaries.
const TIE_BREAK: &[u8] = b"__Booksleeve_TieBreak";
/// The settings that it asks for, each with its own `CONFIG GET`.
const SETTINGS: &[&str] = &["timeout", "slave-read-only", "replica-read-only", "databases"];

/// What one connection did that changes the replies to later commands.
#[derive(Debug, Default)]
pub(crate) struct Local {
    /// A `HELLO 3` succeeded. Only replay sets it, because record sends no reply of its own.
    pub(crate) resp3: bool,
    subscribed: bool,
    /// After `MULTI`, where the server queues each command and answers `QUEUED`.
    pub(crate) queuing: bool,
}

impl Local {
    /// The reply frames of the server to `args`, or `None` when they are not known.
    pub(crate) fn replies(&mut self, name: &str, args: &[Vec<u8>]) -> Option<Vec<Vec<u8>>> {
        let bulk = |bytes: &[u8]| RedisValue::Bulk(bytes.to_vec());
        match name {
            "MULTI" => self.queuing = true,
            "EXEC" | "DISCARD" => self.queuing = false,
            "RESET" => *self = Self::default(),
            _ => {}
        }
        let rest = args.get(1..).unwrap_or_default();
        match name {
            _ if self.queuing => None,
            "ECHO" if rest.len() == 1 => Some(vec![encode_value(&bulk(&rest[0]), self.resp3)]),
            "PING" if self.subscribed && !self.resp3 => {
                let text = rest.first().map_or(&b""[..], Vec::as_slice);
                let pong = RedisValue::Array(vec![bulk(b"pong"), bulk(text)]);
                Some(vec![encode_value(&pong, false)])
            }
            "SUBSCRIBE" if !rest.is_empty() && rest.iter().all(|c| c == CONTROL_CHANNEL) => {
                self.subscribed = true;
                Some(rest.iter().map(|c| self.event(name, bulk(c))).collect())
            }
            // The connection has no other subscription, so a pattern or another name ends none.
            "UNSUBSCRIBE" | "PUNSUBSCRIBE" if rest.is_empty() => {
                let ended = name == "UNSUBSCRIBE" && std::mem::take(&mut self.subscribed);
                let channel = if ended { bulk(CONTROL_CHANNEL) } else { RedisValue::Null };
                Some(vec![self.event(name, channel)])
            }
            "UNSUBSCRIBE" | "PUNSUBSCRIBE" => {
                let mut ends = |channel: &Vec<u8>| {
                    self.subscribed &= name == "PUNSUBSCRIBE" || channel != CONTROL_CHANNEL;
                    self.event(name, bulk(channel))
                };
                Some(rest.iter().map(&mut ends).collect())
            }
            _ => None,
        }
    }

    /// The confirmation of a change to the subscriptions, with their count after it.
    fn event(&self, name: &str, channel: RedisValue) -> Vec<u8> {
        let name = RedisValue::Bulk(name.to_ascii_lowercase().into_bytes());
        let count = RedisValue::Int(i64::from(self.subscribed));
        let mut frame = encode_value(&RedisValue::Array(vec![name, channel, count]), self.resp3);
        if self.resp3 {
            frame[0] = b'>';
        }
        frame
    }
}

/// True for a message on the control channel, which answers no command.
pub(crate) fn is_control_message(frame: &[u8]) -> bool {
    let event = [&b"3\r\n$7\r\nmessage\r\n$26\r\n"[..], CONTROL_CHANNEL, b"\r\n"].concat();
    matches!(frame.first(), Some(b'*' | b'>')) && frame[1..].starts_with(&event)
}

/// True for the RESP3 push that answers a `SUBSCRIBE`, `UNSUBSCRIBE`, or `PUNSUBSCRIBE`.
pub(crate) fn is_confirmation(push: &[u8]) -> bool {
    let events = ["$9\r\nsubscribe\r\n", "$11\r\nunsubscribe\r\n", "$12\r\npunsubscribe\r\n"];
    push.strip_prefix(b">3\r\n")
        .is_some_and(|rest| events.iter().any(|e| rest.starts_with(e.as_bytes())))
}

/// True for the calls that StackExchange.Redis adds to the usual setup when it connects, and
/// again when it checks the server from time to time.
pub(crate) fn is_handshake(args: &[Vec<u8>]) -> bool {
    let is = |arg: &[u8], word: &str| arg.eq_ignore_ascii_case(word.as_bytes());
    match args {
        [get, key] if is(get, "GET") => key == TIE_BREAK,
        [name, sub] => {
            is(name, "SENTINEL") && is(sub, "MASTERS") || is(name, "CLUSTER") && is(sub, "NODES")
        }
        [name, get, setting] => {
            is(name, "CONFIG") && is(get, "GET") && SETTINGS.iter().any(|known| is(setting, known))
        }
        _ => false,
    }
}
