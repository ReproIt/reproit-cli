//! The T-SQL transaction statement of a SQL Server call. `SqlClient` sends begin, commit,
//! rollback, and savepoints as Transaction Manager requests, which hold no op tag. Other clients
//! send them as SQL batches. `TxOwner` then says which op they belong to.

use reproit_record::{Call, MssqlKind};

use crate::pg_tx::TxStatement;

/// The savepoint that EF Core makes before `SaveChanges` in a transaction of the app, also
/// before the first statement of that transaction.
const EF_SAVEPOINT: &str = "__EFSavePoint";

/// The batches that mssql-jdbc writes itself for `commit`, `rollback`, and for `setAutoCommit(true)`,
/// which `HikariCP` calls when a connection returns to its pool. The last one is support, like a
/// rollback: it mostly follows the commit of the app, when no transaction is open.
const JDBC_BATCHES: &[(&str, TxStatement)] = &[
    ("IF @@TRANCOUNT > 0 COMMIT TRAN", TxStatement::Commit),
    ("IF @@TRANCOUNT > 0 ROLLBACK TRAN", TxStatement::Rollback),
    ("set implicit_transactions off IF @@TRANCOUNT > 0 COMMIT TRAN", TxStatement::Rollback),
];

/// The transaction statement that `call` executes alone, and whether the call holds no value of
/// a request. A transaction or savepoint name can hold one. `T-SQL` needs no `;` between
/// statements, so a batch counts only when nothing but one name follows the keywords.
pub(crate) fn tx_statement(call: &Call) -> Option<(TxStatement, bool)> {
    let Call::Mssql { kind, sql, params, .. } = call else { return None };
    let request = *kind == MssqlKind::Transaction;
    if !params.is_empty() || matches!(kind, MssqlKind::Login | MssqlKind::Rpc) {
        return None;
    }
    let text = sql.trim().trim_end_matches(';');
    if let Some((_, statement)) = JDBC_BATCHES.iter().find(|(batch, _)| *batch == text) {
        return Some((*statement, true));
    }
    let mut words = text.split_whitespace().peekable();
    let verb = words.next()?.to_ascii_lowercase();
    let keyword =
        |w: &&str| ["tran", "transaction", "work"].iter().any(|k| w.eq_ignore_ascii_case(k));
    // A Transaction Manager request has no keywords, so `tran` there is a name.
    let marked = !request && words.next_if(keyword).is_some();
    if request && verb == "begin" && words.next_if(|w| *w == "isolation").is_some() {
        words.next();
    }
    let name: Vec<&str> = words.collect();
    let identifier = |w: &&str| w.chars().all(|c| c.is_alphanumeric() || "_#$@[]".contains(c));
    if !request && (name.len() > 1 || !name.iter().all(identifier)) {
        return None;
    }
    let statement = match verb.as_str() {
        // `BEGIN` without `TRAN` opens a block, not a transaction.
        "begin" if request || marked => TxStatement::Begin,
        "commit" => TxStatement::Commit,
        "rollback" if name.is_empty() => TxStatement::Rollback,
        // A savepoint or the transaction itself. Both belong to the owner.
        "rollback" => TxStatement::RollbackTo,
        "save" if request || marked => TxStatement::Savepoint,
        _ => return None,
    };
    Some((statement, name.is_empty() || name == [EF_SAVEPOINT]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use TxStatement::{Begin, Commit, Rollback, RollbackTo, Savepoint};

    fn of(kind: MssqlKind, sql: &str) -> Option<(TxStatement, bool)> {
        let (sql, declared) = (sql.to_owned(), String::new());
        tx_statement(&Call::Mssql { kind, sql, declared, params: vec![] })
    }

    #[test]
    fn reads_transaction_manager_requests() {
        let tm = |sql| of(MssqlKind::Transaction, sql);
        assert_eq!(tm("begin"), Some((Begin, true)));
        assert_eq!(tm("begin isolation 2"), Some((Begin, true)));
        assert_eq!(tm("begin isolation 2 user 7"), Some((Begin, false)));
        assert_eq!(tm("begin tran"), Some((Begin, false)));
        assert_eq!(tm("commit"), Some((Commit, true)));
        assert_eq!(tm("commit order-7"), Some((Commit, false)));
        assert_eq!(tm("rollback"), Some((Rollback, true)));
        assert_eq!(tm("rollback s1"), Some((RollbackTo, false)));
        assert_eq!(tm("save s1"), Some((Savepoint, false)));
        assert_eq!(tm("save __EFSavePoint"), Some((Savepoint, true)));
    }

    #[test]
    fn reads_batches_that_hold_one_transaction_statement() {
        let batch = |sql| of(MssqlKind::Batch, sql);
        assert_eq!(batch("BEGIN TRAN"), Some((Begin, true)));
        assert_eq!(batch("begin transaction;"), Some((Begin, true)));
        assert_eq!(batch("COMMIT"), Some((Commit, true)));
        assert_eq!(batch("Commit Work"), Some((Commit, true)));
        assert_eq!(batch("ROLLBACK TRANSACTION"), Some((Rollback, true)));
        assert_eq!(batch("ROLLBACK TRAN s1"), Some((RollbackTo, false)));
        assert_eq!(batch("SAVE TRANSACTION s1"), Some((Savepoint, false)));
        for other in [
            "BEGIN SELECT 1 END",
            "BEGIN TRY",
            "BEGIN",
            "END",
            "BEGIN TRAN; INSERT INTO t VALUES (1)",
            "BEGIN TRAN INSERT INTO t VALUES (1)",
            "COMMIT TRAN SELECT 'x'",
            "IF @@TRANCOUNT > 0 COMMIT",
            "SELECT 1",
        ] {
            assert_eq!(batch(other), None, "{other}");
        }
    }
}
