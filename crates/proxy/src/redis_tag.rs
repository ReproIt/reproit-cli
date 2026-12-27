//! The tags of a Redis connection. `REPROIT.OP <op>` tags the next command. `REPROIT.HOLD <op>`
//! tags each command until the next one, for a connection that one op at a time has for itself.
//! The proxy answers both and never forwards them.

use reproit_record::OpId;

const NEXT: &str = "REPROIT.OP";
const HOLD: &str = "REPROIT.HOLD";
const BAD_NEXT: &[u8] = b"-ERR reproit REPROIT.OP takes one op ID of 1 to 64 [A-Za-z0-9_-]\r\n";
const BAD_HOLD: &[u8] = b"-ERR reproit REPROIT.HOLD takes one op ID of 1 to 64 [A-Za-z0-9_-] and \
    needs the client name reproit-lease\r\n";
/// The client sends its name again when it reconnects, so the proxy knows that a tag is missing.
const LEASED: &[u8] = b"reproit-lease";

#[derive(Debug, Default)]
pub(crate) struct Tags {
    next: Option<OpId>,
    held: Option<OpId>,
    leased: bool,
}

impl Tags {
    /// The reply when the command is a tag, or `None` for any other command.
    pub(crate) fn reply(&mut self, name: &str, args: &[Vec<u8>]) -> Option<&'static [u8]> {
        let (tag, valid, bad) = match name {
            NEXT => (&mut self.next, true, BAD_NEXT),
            HOLD => (&mut self.held, self.leased, BAD_HOLD),
            _ => return None,
        };
        *tag = op_id(args).filter(|_| valid);
        Some(if tag.is_some() { b"+OK\r\n" } else { bad })
    }

    /// The tag of a command that is not a tag itself.
    pub(crate) fn take(&mut self, name: &str, args: &[Vec<u8>]) -> Option<OpId> {
        self.leased |= is_lease(name, args);
        self.next.take().or_else(|| self.held.clone())
    }

    /// True when a call without a tag can be from an op that has ended, so it fits no op.
    pub(crate) fn is_missing(&self, tag: Option<&OpId>) -> bool {
        self.leased && tag.is_none()
    }
}

fn is_lease(name: &str, args: &[Vec<u8>]) -> bool {
    let [_, sub, client] = args else { return false };
    name == "CLIENT" && sub.eq_ignore_ascii_case(b"SETNAME") && client == LEASED
}

/// The op ID of a tag. It must pass the same check as `x-reproit-op`.
fn op_id(args: &[Vec<u8>]) -> Option<OpId> {
    let [_, op] = args else { return None };
    OpId::try_from(std::str::from_utf8(op).ok()?.to_owned()).ok()
}
