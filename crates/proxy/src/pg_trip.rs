//! Builds the `Call` of one Postgres round trip from its client messages. Record and replay use
//! the same builder, so a replayed round trip gets the same call key as the recorded one.

use std::collections::HashMap;

use reproit_record::{Body, Call, OpId, PgStep};

use crate::pg_codec::{FrontendMsg, strip_sql_tag};
use crate::{ProxyError, is_session_sql};

/// Named statements and portals that one connection may hold.
const MAX_NAMES: usize = 10_000;
const MAX_STEPS: usize = 1_000;

/// A finished round trip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TripCall {
    pub call: Call,
    /// The op ID of the first tagged Query or Parse.
    pub tag: Option<OpId>,
    /// A prepare-only round trip (no Execute and no Query), or session SQL that any connection
    /// may repeat (see [`is_session_sql`]).
    pub support: bool,
}

impl TripCall {
    /// True for a round trip without a statement, such as Close and Sync.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        matches!(&self.call, Call::Postgres { steps } if steps.is_empty())
    }
}

/// The per-connection state: statement names, portal names, and the round trip in progress.
#[derive(Debug, Default)]
pub struct Trip {
    /// The SQL of each named statement, the op tag its Parse had, and the parameter type OIDs it
    /// declared. A Bind in a later round trip (asyncpg prepares, flushes, and binds after the
    /// reply) takes that tag.
    statements: HashMap<String, (String, Option<OpId>, Vec<u32>)>,
    portals: HashMap<String, (String, Vec<Option<Body>>)>,
    steps: Vec<PgStep>,
    /// The step of the last Bind and its portal, which an Execute completes.
    open_bind: Option<(usize, String)>,
    /// The round trip in progress has a Bind, so its steps are more than prepares.
    bound: bool,
    tag: Option<OpId>,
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
        if let Some(sql) = msg.sql_mut() {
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
            FrontendMsg::Query { sql } => self.push_step(sql.clone(), Vec::new(), true),
            FrontendMsg::Parse { name, sql, rest } => {
                let declared = declared_types(rest);
                self.statements.insert(name.clone(), (sql.clone(), msg_tag, declared));
                self.push_step(sql.clone(), Vec::new(), false);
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
            FrontendMsg::Describe { .. }
            | FrontendMsg::Sync
            | FrontendMsg::Flush
            | FrontendMsg::Terminate => {}
        }
        Ok(changed)
    }

    /// Ends the round trip (at Sync or after a Query) and returns its call.
    pub fn finish(&mut self) -> TripCall {
        self.open_bind = None;
        self.bound = false;
        let steps = std::mem::take(&mut self.steps);
        let tag = self.tag.take();
        let session = steps.iter().all(|step| is_session_sql(&step.sql, tag.is_some()));
        let support = session || !steps.iter().any(|step| step.execute);
        TripCall { call: Call::Postgres { steps }, tag, support }
    }

    /// True when the round trip in progress only prepares statements (Parse, Describe). Its
    /// call is then complete before Sync, which adds no step.
    #[must_use]
    pub fn is_prepare_only(&self) -> bool {
        !self.steps.is_empty() && !self.bound && !self.steps.iter().any(|step| step.execute)
    }

    /// The parameter type OIDs of a statement this connection prepared, one for each parameter.
    /// `None` is a type that the client left to the server (OID 0, or not declared).
    #[must_use]
    pub fn param_types(&self, name: &str) -> Vec<Option<u32>> {
        let Some((sql, _, declared)) = self.statements.get(name) else { return Vec::new() };
        let count = placeholder_count(sql).max(declared.len());
        (0..count).map(|i| declared.get(i).copied().filter(|&oid| oid != 0)).collect()
    }

    fn push_step(&mut self, sql: String, params: Vec<Option<Body>>, execute: bool) {
        self.steps.push(PgStep { sql, params, execute });
    }

    fn bind(
        &mut self,
        portal: &str,
        statement: &str,
        params: &[Option<Vec<u8>>],
    ) -> Result<(), ProxyError> {
        let (sql, tag, _) = self
            .statements
            .get(statement)
            .ok_or(ProxyError::Unsupported("bind of an unknown statement"))?
            .clone();
        self.tag = self.tag.take().or(tag);
        let params: Vec<Option<Body>> =
            params.iter().map(|p| p.as_deref().map(Body::from_bytes)).collect();
        self.portals.insert(portal.to_owned(), (sql.clone(), params.clone()));
        self.push_step(sql, params, false);
        self.bound = true;
        self.open_bind = Some((self.steps.len() - 1, portal.to_owned()));
        Ok(())
    }

    fn execute(&mut self, portal: &str) -> Result<(), ProxyError> {
        if let Some((index, name)) = self.open_bind.take()
            && name == portal
        {
            self.steps[index].execute = true;
            return Ok(());
        }
        // A second Execute of a portal (row limits): a new step with the portal's statement.
        let (sql, params) = self
            .portals
            .get(portal)
            .ok_or(ProxyError::Unsupported("execute of an unknown portal"))?
            .clone();
        self.push_step(sql, params, true);
        Ok(())
    }
}

/// The type OIDs after the SQL of a Parse message: a count, then one OID each.
fn declared_types(rest: &[u8]) -> Vec<u32> {
    let count = rest.get(..2).map_or(0, |n| usize::from(u16::from_be_bytes([n[0], n[1]])));
    let (oids, _) = rest.get(2..2 + 4 * count).unwrap_or_default().as_chunks::<4>();
    oids.iter().map(|oid| u32::from_be_bytes(*oid)).collect()
}

/// The highest `$n` placeholder in `sql`, which is the parameter count of a statement that
/// did not declare its parameter types.
#[must_use]
pub fn placeholder_count(sql: &str) -> usize {
    sql.split('$')
        .skip(1)
        .filter_map(|part| {
            let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
            digits.parse::<usize>().ok()
        })
        .max()
        .unwrap_or(0)
}
