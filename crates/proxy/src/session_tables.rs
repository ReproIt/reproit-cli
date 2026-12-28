//! The tables that a statement reads, for the rules in `session`. A form that this does not know
//! gives `None`, and the statement is then app SQL.

use crate::session::Cursor;
use crate::sql_scan::Token;

/// A CTE, and where its name can be used.
struct Cte<'a> {
    name: &'a str,
    /// The parentheses open around its `WITH`.
    depth: usize,
    /// False while the statement is still inside the body of the CTE.
    closed: bool,
}

/// The tables that the `FROM` and `JOIN` parts of a statement read, without its own CTEs.
pub(crate) fn tables(statement: &[Token]) -> Option<Vec<&str>> {
    let recursive = statement.iter().any(|token| token.is_word("recursive"));
    let mut found: Vec<&str> = Vec::new();
    let mut ctes: Vec<Cte> = Vec::new();
    // One entry for each open parenthesis: true while a comma there separates tables.
    let mut lists = vec![false];
    let mut at = 0;
    while let Some(token) = statement.get(at) {
        at += 1;
        let table_next = match token {
            Token::Symbol('(') => {
                lists.push(false);
                false
            }
            Token::Symbol(')') => {
                lists.pop();
                // The test SQL of a driver can be cut, but never closes more than it opened.
                lists.last()?;
                close(&mut ctes, lists.len() - 1, statement.get(at));
                false
            }
            Token::Symbol(',') => *lists.last()?,
            Token::Word(word) => match word.as_str() {
                "from" | "join" => {
                    *lists.last_mut()? = true;
                    true
                }
                "where" | "group" | "order" | "having" | "limit" | "union" | "select" | "on" => {
                    // A comma in `ON` is inside parentheses, but a table can follow the condition.
                    *lists.last_mut()? = word == "on";
                    false
                }
                _ => {
                    if cte_name(statement, at) {
                        let depth = lists.len() - 1;
                        ctes.push(Cte { name: word, depth, closed: false });
                    }
                    false
                }
            },
            _ => false,
        };
        if !table_next {
            continue;
        }
        while statement.get(at).is_some_and(|t| t.is_word_in(&["lateral", "only"])) {
            at += 1;
        }
        // A subquery: its own `FROM` is found when the loop gets there. A join in parentheses
        // names its first table with no `FROM`, so no other form is known.
        if statement.get(at) == Some(&Token::Symbol('(')) {
            let inner = statement[at..].iter().find(|token| **token != Token::Symbol('('))?;
            if !inner.is_word_in(&["select", "with", "values"]) {
                return None;
            }
            continue;
        }
        let name = |at: usize| statement.get(at)?.name();
        let mut table = name(at)?;
        at += 1;
        let qualified = statement.get(at) == Some(&Token::Symbol('.'));
        if qualified {
            if table != "pg_catalog" {
                return None;
            }
            table = name(at + 1)?;
            at += 2;
        }
        if statement.get(at) == Some(&Token::Symbol('(')) {
            return None;
        }
        let depth = lists.len() - 1;
        let visible =
            |cte: &Cte| cte.name == table && cte.depth <= depth && (cte.closed || recursive);
        if qualified || !ctes.iter().any(visible) {
            found.push(table);
        }
    }
    Some(found)
}

/// Ends what a `)` ends at `depth`: the CTEs of a subquery, and the body of a CTE.
fn close(ctes: &mut Vec<Cte>, depth: usize, next: Option<&Token>) {
    ctes.retain(|cte| cte.depth <= depth);
    // The `)` of a column list comes before `AS`, and does not end the body.
    if next.is_some_and(|next| next.is_word("as")) {
        return;
    }
    for cte in ctes.iter_mut().filter(|cte| cte.depth == depth) {
        cte.closed = true;
    }
}

/// True when the word before `at` names a CTE: `name AS (` or `name (columns) AS (`.
fn cte_name(statement: &[Token], mut at: usize) -> bool {
    if statement.get(at) == Some(&Token::Symbol('(')) {
        let close = statement[at..].iter().position(|token| *token == Token::Symbol(')'));
        at += close.map_or(0, |close| close + 1);
    }
    let mut after = Cursor::new(statement.get(at..).unwrap_or_default());
    let named = after.eat("as");
    let _ = after.eat("materialized") || after.eat("not materialized");
    named && after.eat_symbol('(')
}
