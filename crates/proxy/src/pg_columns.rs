//! The columns of a prepared statement. A driver asks for them once on each connection, so a
//! request that runs a statement of an earlier request (Npgsql `MaxAutoPrepare`, the JDBC driver)
//! gets rows with no description. A fresh replay process prepares the statement again and needs
//! that description. So record adds the columns that the connection knows to the reply of such a
//! run, and replay gives each client the answers to the messages that it sent.

use std::sync::{Arc, OnceLock};

use crate::pg_codec::{FrontendMsg, PgFrame, encode_msg, is_binary, pg_frame};

/// The `RowDescription` or `NoData` message of a statement, once the server sent it. The client
/// side makes one for each Parse, and it lives as long as the statement or a call that uses it.
pub(crate) type Columns = Arc<OnceLock<Vec<u8>>>;

/// A client message that the server answers before Sync.
#[derive(Debug)]
pub(crate) enum Sent {
    Bind { columns: Columns, binary: Vec<bool> },
    Describe(Columns),
    Execute,
    Other,
}

/// True for the message that ends the answer to one client message. A `ParameterDescription`
/// comes before the `RowDescription` or `NoData` of a Describe.
pub(crate) fn completes(tag: u8) -> bool {
    matches!(tag, b'1' | b'2' | b'T' | b'n' | b'C' | b's' | b'I' | b'3')
}

/// Learns the columns from `frame`, which answers `sent[at]`. Returns the description to record
/// after it, when it answers the Bind of a run that the client did not describe.
pub(crate) fn undescribed(sent: &[Sent], at: usize, frame: &PgFrame) -> Option<Vec<u8>> {
    match (frame.tag, sent.get(at)?) {
        (b'T' | b'n', Sent::Describe(columns)) => {
            columns.get_or_init(|| encode_msg(frame.tag, &frame.body));
            None
        }
        (b'2', Sent::Bind { columns, binary }) => {
            let described =
                |sent: &Sent| matches!(sent, Sent::Describe(other) if Arc::ptr_eq(other, columns));
            let runs = matches!(sent.get(at + 1), Some(Sent::Execute));
            let known = columns.get().filter(|_| runs && !sent[..at].iter().any(described))?;
            with_formats(known, binary)
        }
        _ => None,
    }
}

/// `description` with the result formats of a Bind. `None` when it is malformed.
fn with_formats(description: &[u8], binary: &[bool]) -> Option<Vec<u8>> {
    /// The table, the type, and the format after the name of a column. The format is last.
    const AFTER_NAME: usize = 18;
    let mut out = description.to_vec();
    if out.first() != Some(&b'T') {
        return Some(out);
    }
    let count = u16::from_be_bytes([*out.get(5)?, *out.get(6)?]);
    let mut at = 7;
    for column in 0..usize::from(count) {
        at += out.get(at..)?.iter().position(|b| *b == 0)? + 1 + AFTER_NAME;
        let format = u16::from(is_binary(binary, column)).to_be_bytes();
        out.get_mut(at - 2..at)?.copy_from_slice(&format);
    }
    Some(out)
}

/// The recorded reply `wire` as the answer to `msgs`. The recorded connection can have prepared or
/// described a statement at another time than the live one. So a Parse gets its `ParseComplete`,
/// and the client gets no answer to a message that it did not send.
pub(crate) fn fit(wire: &[u8], msgs: &[FrontendMsg]) -> Vec<u8> {
    let mut live = msgs.iter().filter(|msg| msg.answered_before_sync()).peekable();
    let (mut out, mut rest) = (Vec::with_capacity(wire.len()), wire);
    if live.peek().is_none() {
        return wire.to_vec();
    }
    while let Ok(Some((frame, used))) = pg_frame(rest) {
        let (bytes, after) = rest.split_at(used);
        let keep = match frame.tag {
            // The server answers nothing more before `ReadyForQuery`.
            b'E' => break,
            b'1' => live.next_if(|msg| matches!(msg, FrontendMsg::Parse { .. })).is_some(),
            b'2' => {
                while live.next_if(|msg| matches!(msg, FrontendMsg::Parse { .. })).is_some() {
                    out.extend(encode_msg(b'1', &[]));
                }
                live.next_if(|msg| matches!(msg, FrontendMsg::Bind { .. }));
                true
            }
            b't' => matches!(live.peek(), Some(FrontendMsg::Describe { kind: b'S', .. })),
            b'T' | b'n' => {
                live.next_if(|msg| matches!(msg, FrontendMsg::Describe { .. })).is_some()
            }
            b'3' => {
                live.next_if(|msg| matches!(msg, FrontendMsg::Close { .. }));
                true
            }
            b'C' | b's' | b'I' => {
                live.find(|msg| matches!(msg, FrontendMsg::Execute { .. }));
                true
            }
            _ => true,
        };
        if keep {
            out.extend_from_slice(bytes);
        }
        rest = after;
    }
    out.extend_from_slice(rest);
    out
}
