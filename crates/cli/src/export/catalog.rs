//! Statements that a driver sends to learn about the server: its version, settings, and types. A
//! driver fails without real answers, so some of their cells stay. For Postgres the proxy says
//! which statements these are, and only the names that every server has stay. For `MySQL` this
//! module says which they are, and their cells are names of the schema and not data.

use reproit_record::Protocol;

use super::scrubber::Scrubber;
use crate::show::tokens::{Part, parts};

/// The words of a statement with no table.
const WORDS: &[&str] = &[
    "select",
    "show",
    "as",
    "version",
    "current_schema",
    "transaction",
    "isolation",
    "level",
    "server_version",
    "server_version_num",
    "server_encoding",
    "client_encoding",
    "max_identifier_length",
    "timezone",
    "session",
    "global",
];
/// What ends the tables after `FROM`.
const CLAUSES: &[&str] = &["where", "on", "using", "group", "order", "limit", "union", "select"];
const VARIABLES: &[&str] = &[
    "version",
    "version_comment",
    "sql_mode",
    "max_allowed_packet",
    "lower_case_table_names",
    "transaction_isolation",
    "tx_isolation",
    "autocommit",
    "time_zone",
    "system_time_zone",
    "wait_timeout",
    "interactive_timeout",
    "auto_increment_increment",
    "performance_schema",
    "net_write_timeout",
];

/// Schemas, built-in types, and settings that every Postgres server has. A catalog cell with one
/// of these names says nothing about the database, and a driver needs it to read its types.
const PG_PUBLIC: &str = "pg_catalog information_schema pg_toast public \
    bool bytea char name int8 int2 int2vector int4 regproc text oid tid xid cid oidvector json \
    xml xid8 point lseg path box polygon line float4 float8 unknown circle money macaddr \
    macaddr8 inet cidr aclitem bpchar varchar date time timestamp timestamptz interval timetz \
    bit varbit numeric refcursor regprocedure regoper regoperator regclass regcollation regtype \
    regrole regnamespace uuid txid_snapshot pg_snapshot pg_lsn pg_node_tree pg_ndistinct \
    pg_dependencies pg_mcv_list pg_ddl_command pg_brin_bloom_summary \
    pg_brin_minmax_multi_summary tsvector tsquery gtsvector regconfig regdictionary jsonb \
    jsonpath int4range numrange tsrange tstzrange daterange int8range int4multirange \
    nummultirange tsmultirange tstzmultirange datemultirange int8multirange record void cstring \
    cardinal_number character_data sql_identifier time_stamp yes_or_no on off utf8";
const ISOLATION: [&str; 4] =
    ["read committed", "read uncommitted", "repeatable read", "serializable"];

#[must_use]
pub fn is_catalog(sql: &str) -> bool {
    let words: Vec<(Part, String)> = parts(sql, Protocol::Mysql)
        .into_iter()
        .filter(|(part, ..)| !matches!(part, Part::Space | Part::Comment))
        .map(|(part, from, to)| (part, sql[from..to].to_lowercase()))
        .collect();
    let variable = |name: &str| {
        let name = name.trim_start_matches("session").trim_start_matches("global");
        VARIABLES.contains(&name)
            || name.starts_with("character_set_")
            || name.starts_with("collation_")
    };
    let is_table = |word: &str| word == "information_schema";
    let (mut tables, mut from) = (0, false);
    for (at, (part, word)) in words.iter().enumerate() {
        let next = words.get(at + 1).map_or("", |(_, word)| word.as_str());
        if *part == Part::Word && matches!(word.as_str(), "from" | "join") && next != "(" {
            if !is_table(next) {
                return false;
            }
            tables += 1;
        }
        // `FROM information_schema.tables t, users u`.
        if *part == Part::Word {
            from = word == "from" || from && !CLAUSES.contains(&word.as_str());
        }
        if from && word == "," && next != "(" && !is_table(next) {
            return false;
        }
    }
    let first =
        words.first().is_some_and(|(_, word)| matches!(word.as_str(), "select" | "show" | "with"));
    let identity = |word: &str| {
        matches!(
            word,
            "current_user" | "session_user" | "user" | "current_role" | "current_database"
        )
    };
    if tables > 0 {
        return first && !words.iter().any(|(_, word)| identity(word));
    }
    first
        && words.iter().enumerate().all(|(at, (part, word))| match part {
            // `SELECT 1 AS alias`.
            Part::Word => {
                WORDS.contains(&word.as_str())
                    || at > 0 && words[at - 1].1 == "as"
                    || at > 1 && words[at - 1].1 == "." && variable(word)
            }
            Part::Param => {
                let name = word.trim_start_matches('@');
                name.is_empty() || variable(name) || matches!(name, "session" | "global")
            }
            Part::Number | Part::Symbol => true,
            _ => false,
        })
}

/// The version that a server names, without its build or its owner.
fn number(text: &str) -> &str {
    let end = text.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(text.len());
    &text[..end]
}

impl Scrubber {
    /// A cell of a `MySQL` catalog statement: a name of the schema, or the version of the server.
    pub fn catalog_cell(&mut self, text: &str) -> String {
        if text.contains('.') && text.starts_with(|c: char| c.is_ascii_digit()) {
            let maria = if text.contains("MariaDB") { "-MariaDB" } else { "" };
            return number(text).to_owned() + maria;
        }
        if text.split(',').all(|part| part.is_empty() || self.is_name(part)) {
            text.split(',').map(|part| self.name(part)).collect::<Vec<_>>().join(",")
        } else {
            self.text("", text)
        }
    }

    /// A cell of a Postgres catalog statement. The catalogs name every object of the database,
    /// also those that the request never used, so only two kinds of name stay: the names that
    /// every server has, and the names that the SQL or the columns of the file show already. A
    /// name, an enum label, or a comment of the app becomes a placeholder.
    pub fn pg_catalog_cell(&mut self, column: &str, text: &str, private: bool) -> String {
        if let Some(version) = text.strip_prefix("PostgreSQL ") {
            return format!("PostgreSQL {} on server", number(version));
        }
        let version_column = ["version", "server_version", "current_setting"].contains(&column);
        let dots = number(text).matches('.').count();
        if version_column && (1..=2).contains(&dots) {
            return number(text).to_owned();
        }
        // `typtype` and `typcategory` are one letter.
        let letter = text.len() == 1 && text.starts_with(|c: char| c.is_ascii_alphabetic());
        let item = text.strip_prefix('_').unwrap_or(text);
        let public = PG_PUBLIC.split_ascii_whitespace().any(|known| known == item)
            || ISOLATION.contains(&text);
        if !private && (letter || public || self.is_schema(text) && self.is_name(text)) {
            return text.to_owned();
        }
        self.value(column, text, private)
    }
}
