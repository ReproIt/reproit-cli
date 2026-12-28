//! Statements that a driver sends to learn about the server: its version, settings, and types. A
//! driver fails without real answers, and their cells are names of the schema and not data.

use super::scrubber::Scrubber;
use crate::show::tokens::{Part, parts};

const TABLES: &[&str] = &[
    "pg_type",
    "pg_namespace",
    "pg_class",
    "pg_attribute",
    "pg_index",
    "pg_constraint",
    "pg_range",
    "pg_enum",
    "pg_collation",
    "information_schema",
];
/// The words of a statement with no table.
const WORDS: &[&str] = &[
    "select",
    "show",
    "as",
    "pg_catalog",
    "version",
    "current_schema",
    "transaction",
    "isolation",
    "level",
    "standard_conforming_strings",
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

#[must_use]
pub fn is_catalog(sql: &str, mysql: bool) -> bool {
    let words: Vec<(Part, String)> = parts(sql, mysql)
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
    let is_table = |word: &str| TABLES.contains(&word) || word == "pg_catalog";
    let (mut tables, mut from) = (0, false);
    for (at, (part, word)) in words.iter().enumerate() {
        let next = words.get(at + 1).map_or("", |(_, word)| word.as_str());
        if *part == Part::Word && matches!(word.as_str(), "from" | "join") && next != "(" {
            if !is_table(next) {
                return false;
            }
            tables += 1;
        }
        // `FROM pg_class c, users u`.
        if *part == Part::Word {
            from = word == "from" || from && !CLAUSES.contains(&word.as_str());
        }
        if from && word == "," && next != "(" && !is_table(next) {
            return false;
        }
        let known = is_table(word) || word.starts_with("pg_get_") || word == "pg_table_is_visible";
        if word.starts_with("pg_") && !known {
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

impl Scrubber {
    /// A cell of a catalog statement: a name of the schema, or the version of the server.
    pub fn catalog_cell(&mut self, text: &str) -> String {
        let number = |text: &str| {
            let end = text.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(text.len());
            text[..end].to_owned()
        };
        if let Some(version) = text.strip_prefix("PostgreSQL ") {
            return format!("PostgreSQL {} on server", number(version));
        }
        if text.contains('.') && text.starts_with(|c: char| c.is_ascii_digit()) {
            let maria = if text.contains("MariaDB") { "-MariaDB" } else { "" };
            return number(text) + maria;
        }
        if text.split(',').all(|part| part.is_empty() || self.is_name(part)) {
            text.split(',').map(|part| self.name(part)).collect::<Vec<_>>().join(",")
        } else {
            self.text("", text)
        }
    }
}
