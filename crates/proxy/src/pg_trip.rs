//! Builds the `Call` of one Postgres round trip from its client messages. Record and replay use
//! the same builder, so a replayed round trip gets the same call key as the recorded one.

use std::collections::HashMap;

use reproit_record::{Body, Call, OpId, PgStep};

use crate::ProxyError;
use crate::pg_codec::{FrontendMsg, strip_sql_tag, take_hold};
use crate::pg_columns::{Columns, Sent};
use crate::pg_tx::{TxOwner, TxStatement};
use crate::session::{Released, Session, has_comment_value, has_literal, released_statements};
use crate::sql_scan::{Token, scan};

/// Named statements and portals that one connection may hold.
const MAX_NAMES: usize = 10_000;
const MAX_STEPS: usize = 1_000;

/// A finished round trip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TripCall {
    pub call: Call,
    /// The op ID of the first tagged Query or Parse. Without a tag, the op that holds the
    /// connection, or for the end or a savepoint of a transaction, the op of the statement before.
    pub tag: Option<OpId>,
    /// A prepare-only round trip (no Execute and no Query) without a value, or session SQL that
    /// any connection may repeat (see [`crate::is_session_sql`]), or a transaction statement of
    /// no known op.
    pub support: bool,
}

impl TripCall {
    /// True for a round trip without a statement, such as Close and Sync, or with only blank
    /// ones and no tag. A pool pings an idle connection with a blank query (JDBC `isValid`, pgx
    /// `Ping`).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        let Call::Postgres { steps } = &self.call else { return false };
        steps.is_empty() || self.tag.is_none() && steps.iter().all(|step| is_blank(&step.sql))
    }
}

/// A second Execute of a portal (a cursor that fetches in batches) is a round trip of its own and
/// takes the tag.
#[derive(Clone, Debug)]
struct Portal {
    sql: String,
    params: Vec<Option<Body>>,
    tag: Option<OpId>,
    columns: Columns,
}

/// A Bind in a later round trip (asyncpg prepares, flushes, and binds after the reply) takes the
/// tag that the Parse had.
#[derive(Clone, Debug)]
struct Statement {
    sql: String,
    tag: Option<OpId>,
    /// The parameter type OIDs that the Parse declared.
    declared: Vec<u32>,
    columns: Columns,
}

/// The per-connection state: statement names, portal names, and the round trip in progress.
#[derive(Debug, Default)]
pub struct Trip {
    statements: HashMap<String, Statement>,
    portals: HashMap<String, Portal>,
    steps: Vec<PgStep>,
    /// The step of the last Bind and its portal, which an Execute completes.
    open_bind: Option<(usize, String)>,
    tag: Option<OpId>,
    /// The op that a pool lent the connection to, for each statement without a tag.
    hold: Option<OpId>,
    tx: TxOwner,
    session: Session,
}

impl Trip {
    /// Adds one client message. A Query or Parse loses its tag in place. Returns true when
    /// the message changed, so that the caller encodes it again before it forwards it.
    ///
    /// # Errors
    /// A Bind or Execute names a statement or portal that this connection never made, or a
    /// limit is reached.
    pub fn feed(&mut self, msg: &mut FrontendMsg) -> Result<bool, ProxyError> {
        let mut changed = false;
        let mut msg_tag = None;
        if let FrontendMsg::Hold(op) = msg {
            self.hold.clone_from(op);
            return Ok(false);
        }
        if let Some(sql) = msg.sql_mut() {
            if take_hold(sql, &mut self.hold) {
                changed = true;
                sql.clear(); // The server gets a blank query, which is no call.
            }
            let (tag, stripped) = strip_sql_tag(sql);
            if tag.is_some() {
                changed = true;
                *sql = stripped;
                self.tag = self.tag.take().or_else(|| tag.clone());
                msg_tag = tag;
            }
        }
        if self.steps.len() >= MAX_STEPS
            || self.statements.len().max(self.portals.len()) >= MAX_NAMES
        {
            return Err(ProxyError::Unsupported("postgres round trip limit"));
        }
        match msg {
            FrontendMsg::Query { sql } => {
                self.release(sql);
                self.push_run(sql.clone(), Vec::new());
            }
            FrontendMsg::Parse { name, sql, rest } => {
                let declared = declared_types(rest);
                let columns = Columns::default();
                let statement = Statement { sql: sql.clone(), tag: msg_tag, declared, columns };
                self.statements.insert(name.clone(), statement);
                self.push_step(sql.clone(), Vec::new(), "P");
            }
            FrontendMsg::Bind { portal, statement, params, .. } => {
                self.bind(portal, statement, params)?;
            }
            FrontendMsg::Execute { portal } => self.execute(portal)?,
            FrontendMsg::Close { kind: b'S', name } => {
                self.statements.remove(name.as_str());
            }
            FrontendMsg::Close { name, .. } => {
                self.portals.remove(name.as_str());
            }
            FrontendMsg::Describe { .. } => {
                if let Some(step) = self.steps.last_mut() {
                    step.messages.push('D');
                }
            }
            FrontendMsg::Sync
            | FrontendMsg::Flush
            | FrontendMsg::Terminate
            | FrontendMsg::Hold(_) => {}
        }
        Ok(changed)
    }

    /// Ends the round trip (at Sync or after a Query) and returns its call.
    pub fn finish(&mut self) -> TripCall {
        self.open_bind = None;
        let mut steps = std::mem::take(&mut self.steps);
        let runs = steps.iter().any(|step| step.execute);
        if runs {
            for step in &mut steps {
                step.messages.clear();
            }
        }
        let tag = self.tag.take();
        // A SET of a held connection can hold a value of the request too, so it stays with its op.
        let tagged = tag.is_some() || self.hold.is_some();
        // The Parse of a statement has no values yet, so it is judged by those of its Bind.
        let bound = |step: &PgStep| {
            steps.iter().find(|run| run.execute && !step.execute && run.sql == step.sql)
        };
        let session = steps.iter().all(|step| {
            let params = &bound(step).unwrap_or(step).params;
            self.session.is_support(&step.sql, params, tagged)
        });
        // The SQL of a prepare and the values of a Bind can come from the request.
        let values = |step: &PgStep| !step.params.is_empty() || has_literal(&step.sql, false);
        let prepares = !runs && !steps.iter().any(values);
        let has_sql = steps.iter().any(|step| !is_blank(&step.sql));
        let commented = steps.iter().any(|step| has_comment_value(&step.sql));
        let call = Call::Postgres { steps };
        let tx = TxStatement::of(&call);
        // A dropped transaction can send its ROLLBACK after the op ended, so a hold does not own it.
        let open = matches!(tx, Some(TxStatement::Begin | TxStatement::Rollback));
        let held = || self.hold.clone().filter(|_| has_sql && !session && !open);
        let tag = tag.or_else(held);
        let (tag, unowned) = self.tx.own(tx, tag);
        if runs && !session && tx.is_none() {
            self.session.ran_app_sql();
        }
        TripCall { call, tag, support: session || prepares || (unowned && !commented) }
    }

    /// The parameter type OIDs of a statement this connection prepared, one for each parameter.
    /// `None` is a type that the client left to the server (OID 0, or not declared).
    #[must_use]
    pub fn param_types(&self, name: &str) -> Vec<Option<u32>> {
        let Some(Statement { sql, declared, .. }) = self.statements.get(name) else {
            return Vec::new();
        };
        let count = placeholder_count(sql).max(declared.len());
        (0..count).map(|i| declared.get(i).copied().filter(|&oid| oid != 0)).collect()
    }

    /// `msg`, which this connection just fed, when the server answers it before Sync.
    pub(crate) fn sent(&self, msg: &FrontendMsg) -> Option<Sent> {
        let portal = |name: &str| self.portals.get(name).map(|portal| portal.columns.clone());
        let statement = |name: &str| self.statements.get(name).map(|s| s.columns.clone());
        let sent = match msg {
            FrontendMsg::Bind { portal: name, binary, .. } => {
                portal(name).map(|columns| Sent::Bind { columns, binary: binary.clone() })
            }
            FrontendMsg::Describe { kind: b'S', name } => statement(name).map(Sent::Describe),
            FrontendMsg::Describe { name, .. } => portal(name).map(Sent::Describe),
            FrontendMsg::Execute { .. } => Some(Sent::Execute),
            _ => None,
        };
        msg.answered_before_sync().then(|| sent.unwrap_or(Sent::Other))
    }

    /// Forgets the statements that `sql` removes from the server, as a Close does. The unnamed
    /// statement stays, because neither `DEALLOCATE ALL` nor `DISCARD ALL` drops it.
    fn release(&mut self, sql: &str) {
        match released_statements(sql) {
            Some(Released::One(name)) => drop(self.statements.remove(&name)),
            Some(Released::All) => self.statements.retain(|name, _| name.is_empty()),
            None => {}
        }
    }

    fn push_run(&mut self, sql: String, params: Vec<Option<Body>>) {
        self.steps.push(PgStep { sql, params, execute: true, messages: String::new() });
    }

    /// Adds a step that nothing runs yet.
    fn push_step(&mut self, sql: String, params: Vec<Option<Body>>, messages: &str) {
        self.steps.push(PgStep { sql, params, execute: false, messages: messages.to_owned() });
    }

    fn bind(
        &mut self,
        portal: &str,
        statement: &str,
        params: &[Option<Vec<u8>>],
    ) -> Result<(), ProxyError> {
        let Statement { sql, tag, columns, .. } = self
            .statements
            .get(statement)
            .ok_or(ProxyError::Unsupported("bind of an unknown statement"))?
            .clone();
        self.tag = self.tag.take().or(tag);
        let params: Vec<Option<Body>> =
            params.iter().map(|p| p.as_deref().map(Body::from_bytes)).collect();
        // A cursor stays with the op that opened it, also when the connection has another one later.
        let (tag, bound) = (self.tag.clone().or_else(|| self.hold.clone()), params.clone());
        self.portals
            .insert(portal.to_owned(), Portal { sql: sql.clone(), params: bound, tag, columns });
        self.push_step(sql, params, "B");
        self.open_bind = Some((self.steps.len() - 1, portal.to_owned()));
        Ok(())
    }

    fn execute(&mut self, portal: &str) -> Result<(), ProxyError> {
        if let Some((index, name)) = self.open_bind.take()
            && name == portal
        {
            self.steps[index].execute = true;
            let sql = self.steps[index].sql.clone();
            self.release(&sql);
            return Ok(());
        }
        // A second Execute of a portal (row limits): a new step with the portal's statement.
        let Portal { sql, params, tag, .. } = self
            .portals
            .get(portal)
            .ok_or(ProxyError::Unsupported("execute of an unknown portal"))?
            .clone();
        self.tag = self.tag.take().or(tag);
        self.push_run(sql, params);
        Ok(())
    }
}

/// True for SQL that holds no statement, which a server answers with `EmptyQueryResponse`.
fn is_blank(sql: &str) -> bool {
    scan(sql).is_some_and(|tokens| tokens.iter().all(|token| *token == Token::Symbol(';')))
}

/// The type OIDs after the SQL of a Parse message: a count, then one OID each.
fn declared_types(rest: &[u8]) -> Vec<u32> {
    let count = rest.get(..2).map_or(0, |n| usize::from(u16::from_be_bytes([n[0], n[1]])));
    let (oids, _) = rest.get(2..2 + 4 * count).unwrap_or_default().as_chunks::<4>();
    oids.iter().map(|oid| u32::from_be_bytes(*oid)).collect()
}

/// The highest `$n` placeholder in `sql`, which is the parameter count of a statement that
/// did not declare its parameter types.
pub(crate) fn placeholder_count(sql: &str) -> usize {
    sql.split('$')
        .skip(1)
        .filter_map(|part| {
            let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
            digits.parse::<usize>().ok()
        })
        .max()
        .unwrap_or(0)
}
