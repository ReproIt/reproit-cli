//! Pooled connections and transactions, with the names and shapes of `sqlx`
//! 0.8: `pool.acquire()` gives a `PoolConnection`, `pool.begin()` and
//! `conn.begin()` give a `Transaction`, and a statement runs on `&mut *conn`
//! or `&mut *tx`. BEGIN, COMMIT, ROLLBACK, and the savepoints of a nested
//! transaction are statements: each one is a `Call::Database` that is
//! recorded and replayed. A transaction that is dropped open rolls back, as
//! in `sqlx`, and that rollback is a call too.

use std::ops::{Deref, DerefMut};

use reproit_engine::deadline::{self, Session};
use reproit_record::Call;
use serde_json::{Value, json};
use sqlx::TransactionManager as _;

use super::{
    Driver, Error, Fetched, Live, MySql, MySqlPool, PgPool, Postgres, Query, Res, Run, Target,
};
use crate::mode;

/// One connection of a pool, as `sqlx::PgConnection` and
/// `sqlx::MySqlConnection`. In replay it has no live connection.
pub struct Connection<DB: Driver> {
    live: Live<DB>,
    /// The deadlines that the statements of this connection set.
    session: Session,
    /// The open transaction and its savepoints. `sqlx` counts them on the
    /// live connection, and replay has none.
    depth: usize,
}

/// As `sqlx::pool::PoolConnection`: a statement runs on `&mut *conn`.
pub struct PoolConnection<DB: Driver>(Connection<DB>);

/// As `sqlx::Transaction`: a statement runs on `&mut *tx`. Dropped before
/// `commit` or `rollback`, it rolls back.
pub struct Transaction<'c, DB: Driver> {
    connection: Hold<'c, DB>,
    open: bool,
}

enum Hold<'c, DB: Driver> {
    Owned(Connection<DB>),
    Borrowed(&'c mut Connection<DB>),
}

#[derive(Clone, Copy)]
enum Step {
    Begin,
    Commit,
    Rollback,
}

impl Step {
    /// The statement that `sqlx` sends at `depth`.
    fn sql(self, depth: usize) -> String {
        let savepoint = depth.saturating_sub(1);
        match (self, depth) {
            (Step::Begin, 0) => "BEGIN".into(),
            (Step::Begin, _) => format!("SAVEPOINT _sqlx_savepoint_{depth}"),
            (Step::Commit, 1) => "COMMIT".into(),
            (Step::Commit, _) => format!("RELEASE SAVEPOINT _sqlx_savepoint_{savepoint}"),
            (Step::Rollback, 1) => "ROLLBACK".into(),
            (Step::Rollback, _) => format!("ROLLBACK TO SAVEPOINT _sqlx_savepoint_{savepoint}"),
        }
    }
}

/// The recorded result of a step: it gives no rows.
fn done() -> Value {
    json!({ "rows": [], "rows_affected": 0 })
}

impl<DB: Driver> Connection<DB> {
    /// As `sqlx::Connection::begin`: a transaction, or a savepoint in one.
    pub async fn begin(&mut self) -> Res<Transaction<'_, DB>> {
        Transaction::begin(Hold::Borrowed(self)).await
    }

    fn call(&self, step: Step) -> Call {
        Call::Database {
            system: DB::SYSTEM,
            sql: step.sql(self.depth),
            params: Vec::new(),
        }
    }

    async fn step(&mut self, step: Step) -> Res<()> {
        let call = self.call(step);
        let sql = step.sql(self.depth);
        let connection = &mut self.live;
        let live = move || async move {
            let connection = &mut **connection.get().await?;
            let run = match step {
                Step::Begin => DB::TransactionManager::begin(connection, None),
                Step::Commit => DB::TransactionManager::commit(connection),
                Step::Rollback => DB::TransactionManager::rollback(connection),
            };
            run.await.map_err(|e| DB::error_json(&e))?;
            Ok(done())
        };
        mode::effect(|| call, live)
            .await
            .map_err(Error::from_hook)?;
        self.session.after(DB::SYSTEM, &sql);
        self.depth = match step {
            Step::Begin => self.depth + 1,
            Step::Commit | Step::Rollback => self.depth.saturating_sub(1),
        };
        Ok(())
    }

    /// `sqlx` queues the rollback of a dropped transaction on the connection
    /// and sends it at the next use, so this call cannot wait.
    fn start_rollback(&mut self) {
        let call = self.call(Step::Rollback);
        let live = || {
            if let Live::Held(connection) = &mut self.live {
                DB::TransactionManager::start_rollback(&mut **connection);
            }
            Ok(done())
        };
        // A drop has no caller to give an error to. In replay the CLI has
        // the divergence already, and a live rollback reports no error.
        let _ = mode::effect_sync(|| call, live);
        self.session
            .after(DB::SYSTEM, &Step::Rollback.sql(self.depth));
        self.depth = self.depth.saturating_sub(1);
    }
}

impl<DB: Driver> Run for &mut Connection<DB> {
    type Database = DB;

    async fn run(self, mut query: Query, rows: bool) -> Res<Fetched<DB::Row, DB::Done>> {
        query.expired = self.session.deadline(DB::SYSTEM, &query.sql).map(Box::new);
        let changes = deadline::changes_session(&query.sql).then(|| query.sql.clone());
        let fetched = DB::run(query, Target::Connection(&mut self.live), rows).await?;
        if let Some(sql) = changes {
            self.session.after(DB::SYSTEM, &sql);
        }
        Ok(fetched)
    }
}

impl<'c, DB: Driver> Transaction<'c, DB> {
    async fn begin(mut connection: Hold<'c, DB>) -> Res<Transaction<'c, DB>> {
        connection.step(Step::Begin).await?;
        Ok(Transaction {
            connection,
            open: true,
        })
    }

    pub async fn commit(mut self) -> Res<()> {
        self.connection.step(Step::Commit).await?;
        self.open = false;
        Ok(())
    }

    pub async fn rollback(mut self) -> Res<()> {
        self.connection.step(Step::Rollback).await?;
        self.open = false;
        Ok(())
    }
}

impl<DB: Driver> Drop for Transaction<'_, DB> {
    fn drop(&mut self) {
        if self.open {
            self.connection.start_rollback();
        }
    }
}

/// Acquiring a connection is driver work, as a connect is: it is not
/// recorded. The connection leaves the pool at its first statement (`Live`).
/// In replay the connection has no live part.
fn acquire<DB: Driver>(target: &Target<'_, DB>) -> Connection<DB> {
    let live = match target {
        Target::Pool(pool) => Live::Pool((*pool).clone()),
        Target::Connection(_) | Target::None => Live::None,
    };
    Connection {
        live,
        session: Session::default(),
        depth: 0,
    }
}

macro_rules! pool_transactions {
    ($pool:ty, $database:ty) => {
        impl $pool {
            /// As `sqlx::Pool::acquire`, async as there. An acquire error
            /// comes from the first statement.
            pub fn acquire(&self) -> impl Future<Output = Res<PoolConnection<$database>>> {
                std::future::ready(Ok(PoolConnection(acquire(&self.target()))))
            }

            /// As `sqlx::Pool::begin`: a transaction on a connection of
            /// the pool.
            pub async fn begin(&self) -> Res<Transaction<'static, $database>> {
                Transaction::begin(Hold::Owned(acquire(&self.target()))).await
            }
        }
    };
}

pool_transactions!(PgPool, Postgres);
pool_transactions!(MySqlPool, MySql);

impl<DB: Driver> Deref for Hold<'_, DB> {
    type Target = Connection<DB>;

    fn deref(&self) -> &Connection<DB> {
        match self {
            Hold::Owned(connection) => connection,
            Hold::Borrowed(connection) => connection,
        }
    }
}

impl<DB: Driver> DerefMut for Hold<'_, DB> {
    fn deref_mut(&mut self) -> &mut Connection<DB> {
        match self {
            Hold::Owned(connection) => connection,
            Hold::Borrowed(connection) => connection,
        }
    }
}

impl<DB: Driver> Deref for Transaction<'_, DB> {
    type Target = Connection<DB>;

    fn deref(&self) -> &Connection<DB> {
        &self.connection
    }
}

impl<DB: Driver> DerefMut for Transaction<'_, DB> {
    fn deref_mut(&mut self) -> &mut Connection<DB> {
        &mut self.connection
    }
}

impl<DB: Driver> Deref for PoolConnection<DB> {
    type Target = Connection<DB>;

    fn deref(&self) -> &Connection<DB> {
        &self.0
    }
}

impl<DB: Driver> DerefMut for PoolConnection<DB> {
    fn deref_mut(&mut self) -> &mut Connection<DB> {
        &mut self.0
    }
}

#[cfg(test)]
mod tests {
    use super::Step;

    #[test]
    fn steps_have_the_sql_of_sqlx_at_each_depth() {
        let at = |step: Step, depth| step.sql(depth);
        assert_eq!(at(Step::Begin, 0), "BEGIN");
        assert_eq!(at(Step::Begin, 1), "SAVEPOINT _sqlx_savepoint_1");
        assert_eq!(at(Step::Commit, 1), "COMMIT");
        assert_eq!(at(Step::Commit, 2), "RELEASE SAVEPOINT _sqlx_savepoint_1");
        assert_eq!(at(Step::Rollback, 1), "ROLLBACK");
        assert_eq!(
            at(Step::Rollback, 2),
            "ROLLBACK TO SAVEPOINT _sqlx_savepoint_1"
        );
    }
}
