//! Pooled connections and transactions, with the names and shapes of `sqlx`
//! 0.8: `pool.acquire()` gives a `PoolConnection`, `pool.begin()` and
//! `conn.begin()` give a `Transaction`, and a statement runs on `&mut *conn`
//! or `&mut *tx`. BEGIN, COMMIT, ROLLBACK, and the savepoints of a nested
//! transaction are statements: each one is a `Call::Database` that is
//! recorded and replayed. A transaction that is dropped open rolls back, as
//! in `sqlx`, and that rollback is a call too.

use std::ops::{Deref, DerefMut};

use reproit_record::Call;
use serde_json::{Value, json};
use sqlx::TransactionManager as _;

use super::{Driver, Error, Fetched, MySql, MySqlPool, PgPool, Postgres, Query, Res, Run, Target};
use crate::mode::{self, HookError};

/// One connection of a pool, as `sqlx::PgConnection` and
/// `sqlx::MySqlConnection`. In replay it has no live connection.
pub struct Connection<DB: Driver> {
    live: Option<sqlx::pool::PoolConnection<DB>>,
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
        let connection = self.live.as_mut();
        let live = move || async move {
            let Some(connection) = connection else {
                return Err(json!({ "code": null, "message": "pool has no connection" }));
            };
            let connection = &mut **connection;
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
            if let Some(connection) = self.live.as_mut() {
                DB::TransactionManager::start_rollback(&mut **connection);
            }
            Ok(done())
        };
        // A drop has no caller to give an error to. In replay the CLI has
        // the divergence already, and a live rollback reports no error.
        let _ = mode::effect_sync(|| call, live);
        self.depth = self.depth.saturating_sub(1);
    }
}

impl<DB: Driver> Run for &mut Connection<DB> {
    type Database = DB;

    async fn run(self, query: Query, rows: bool) -> Res<Fetched<DB::Row, DB::Done>> {
        let target = self.live.as_mut().map_or(Target::None, Target::Connection);
        DB::run(query, target, rows).await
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

/// Acquiring a connection is driver work, as a connect is: it runs live
/// and is not recorded. In replay the connection has no live part.
async fn acquire<DB: Driver>(target: Target<'_, DB>) -> Res<PoolConnection<DB>> {
    let live = match target {
        Target::Pool(pool) => {
            let failed = |e| Error::from_hook(HookError::Failed(DB::error_json(&e)));
            Some(pool.acquire().await.map_err(failed)?)
        }
        Target::Connection(_) | Target::None => None,
    };
    Ok(PoolConnection(Connection { live, depth: 0 }))
}

macro_rules! pool_transactions {
    ($pool:ty, $database:ty) => {
        impl $pool {
            /// As `sqlx::Pool::acquire`.
            pub async fn acquire(&self) -> Res<PoolConnection<$database>> {
                acquire(self.target()).await
            }

            /// As `sqlx::Pool::begin`: a transaction on a connection of
            /// the pool.
            pub async fn begin(&self) -> Res<Transaction<'static, $database>> {
                let PoolConnection(connection) = acquire(self.target()).await?;
                Transaction::begin(Hold::Owned(connection)).await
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
