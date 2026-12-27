//! The calls that Prisma 8 makes on its own inside the first request that needs them: it sets the
//! date format once for each connection of a `pg.Pool` of the app, and it reads the signature of
//! its contract once for each process. A warm process sent them for an earlier request, and a
//! fresh replay process sends them again.
//!
//! `instrumentPg` tags them like the queries of the app, so the tag does not tell them apart. The
//! names are in the parameters, so these rules read both.

use reproit_record::Body;

use crate::session::is_type_param;
use crate::session_set::plain_value;
use crate::sql_scan::Token;

/// Settings that only change how the server writes a value. An app has no reason to set one from
/// a request, as it does for a tenant, a role, a time zone, or a timeout.
const FORMATS: &[&str] =
    &["datestyle", "intervalstyle", "bytea_output", "extra_float_digits", "client_encoding"];
/// The schemas of the tables of Prisma itself, in 8.0 and in its release candidates.
const SCHEMAS: &[&[u8]] = &[b"prisma", b"prisma_contract"];

/// `SELECT set_config($1, $2, false), ...` where each name is one of `FORMATS`.
pub(crate) fn sets_formats(sql: &str, params: &[Option<Body>]) -> bool {
    let call = |n: usize| format!("set_config(${}, ${}, false)", 2 * n + 1, 2 * n + 2);
    let format = |pair: &[Option<Body>]| {
        let text = |param: &Option<Body>| String::from_utf8(param.as_ref()?.to_bytes().ok()?).ok();
        let [name, value] = pair else { return false };
        text(name).is_some_and(|name| FORMATS.contains(&name.to_ascii_lowercase().as_str()))
            && text(value).is_some_and(|value| plain_value(&value))
    };
    let pairs = params.chunks(2);
    let calls: Vec<String> = (0..pairs.len()).map(call).collect();
    !calls.is_empty()
        && sql.strip_prefix("SELECT ").is_some_and(|list| list == calls.join(", "))
        && params.chunks(2).all(format)
}

/// True for the parameters of a catalog lookup of a table of Prisma: its schema, then its name.
pub(crate) fn names_own_table(params: &[Option<Body>]) -> bool {
    let schema = params.first().and_then(|param| param.as_ref()?.to_bytes().ok());
    params.len() == 2 && schema.is_some_and(|schema| SCHEMAS.contains(&schema.as_slice()))
}

/// `SELECT <columns> FROM "prisma"."signatures" WHERE <column> = $1`, which holds hashes of the
/// contract. Only a migration writes that table.
pub(crate) fn reads_signature(statement: &[Token], params: &[Option<Body>]) -> bool {
    let part = |token: &Token| match token {
        Token::Quoted(_) | Token::Param | Token::Symbol('.' | ',' | '=') => true,
        Token::Word(word) => ["select", "as", "from", "where"].contains(&word.as_str()),
        _ => false,
    };
    let mut after_from = statement.split(|token| token.is_word("from")).skip(1);
    let table = matches!(
        (after_from.next(), after_from.next()),
        (Some([Token::Quoted(schema), Token::Symbol('.'), Token::Quoted(name), end, ..]), None)
            if schema == "prisma" && name == "signatures" && end.is_word("where")
    );
    table && statement.iter().all(part) && params.iter().flatten().all(is_type_param)
}
