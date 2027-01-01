//! Replay of a transaction command that the app now spells in another way, such as `BEGIN` and
//! `BEGIN ISOLATION LEVEL READ COMMITTED`. Each use is kept for the report, so that no such match
//! is silent.

use reproit_proxy::{TxControl, sets_tx_defaults, starts_read_only};
use reproit_record::{Call, Capture, Effect, Reply};
use serde::Serialize;

/// One pair of spellings that replay took as the same command.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TxEquivalent {
    pub recorded: String,
    pub replayed: String,
    /// One of the two names a transaction mode that the other leaves to the server. They are equal
    /// only when the server, the database, and the role keep the default modes.
    pub needs_server_defaults: bool,
    pub calls: usize,
}

/// What one replay knows about transaction commands.
#[derive(Clone, Debug)]
pub(crate) struct TxMatches {
    pub pairs: Vec<TxEquivalent>,
    /// The capture or the app sets other default transaction modes than the server has. Then only
    /// spellings with the same modes are equal.
    pub other_defaults: bool,
}

impl TxMatches {
    pub fn of(capture: &Capture) -> Self {
        let mut all = capture.support.iter().chain(&capture.boot).chain(&capture.effects);
        let other_defaults = all.any(|e| sets_tx_defaults(&e.call) || starts_read_only(&e.reply));
        Self { pairs: Vec::new(), other_defaults }
    }

    /// Notes that `call` changes the default modes of its session.
    pub fn see(&mut self, call: &Call) {
        self.other_defaults |= sets_tx_defaults(call);
    }

    /// The recorded reply of the same transaction command in another spelling: of the first
    /// unused effect in `list`, else of a `support` effect. A new Postgres connection can also
    /// repeat a `BEGIN` or a `ROLLBACK`.
    pub fn find(
        &mut self,
        list: &[Effect],
        used: &mut [bool],
        support: &[Effect],
        call: &Call,
    ) -> Option<Reply> {
        let live = TxControl::of(call)?;
        let key = call.key();
        let same = |effect: &Effect| {
            let recorded = TxControl::of(&effect.call).filter(|_| effect.key != key)?;
            let needs_defaults = recorded.needs_defaults(&live);
            let reply = recorded.reply_to(&live, &effect.reply)?;
            (!needs_defaults || !self.other_defaults).then_some((reply, recorded))
        };
        let unused = (0..list.len()).find_map(|i| Some((i, same(&list[i]).filter(|_| !used[i])?)));
        let (reply, recorded) = if let Some((index, found)) = unused {
            used[index] = true;
            found
        } else {
            support.iter().find_map(same).or_else(|| {
                let repeats = live.repeats() && list.iter().all(|e| e.key != key);
                repeats.then(|| list.iter().find_map(same))?
            })?
        };
        self.note(&recorded, &live);
        Some(reply)
    }

    fn note(&mut self, recorded: &TxControl, live: &TxControl) {
        let (from, to) = (recorded.sql(), live.sql());
        if let Some(pair) =
            self.pairs.iter_mut().find(|pair| pair.recorded == from && pair.replayed == to)
        {
            pair.calls += 1;
            return;
        }
        self.pairs.push(TxEquivalent {
            recorded: from.to_owned(),
            replayed: to.to_owned(),
            needs_server_defaults: recorded.needs_defaults(live),
            calls: 1,
        });
    }
}
