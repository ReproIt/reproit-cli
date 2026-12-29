//! Replies of Postgres and `MySQL` with synthetic values. Each cell keeps its type, its format, and
//! its NULL. A cell that cannot be read stops the export.

use super::scrubber::Scrubber;
use crate::show::mask::{Holds, Statement};
use crate::show::masker::Masker;
use crate::show::tokens::{Part, parts};
use reproit_engine::wire::{Class, Column};
use reproit_record::Protocol;

/// What the statement of a reply says about its cells.
pub struct Source<'a> {
    pub sql: &'a str,
    pub protocol: Protocol,
    pub catalog: bool,
}

impl Source<'_> {
    /// The name of a column in the reply. `MySQL` names a column with no alias after its text, so
    /// the name can be a value: `SELECT 'Ann'` has the column `Ann`.
    pub fn column(&self, s: &mut Scrubber, name: &str) -> String {
        let all = parts(self.sql, self.protocol);
        let literal = |part: &Part| matches!(part, Part::Literal | Part::Comment);
        let value = all.iter().filter(|(part, ..)| literal(part)).any(|(_, from, to)| {
            let text = &self.sql[*from..*to];
            let text = text.trim_matches(|c: char| c.is_whitespace() || "'\"$".contains(c));
            text.eq_ignore_ascii_case(name.trim())
        });
        if name == "?column?" || !value && s.is_name(name) {
            s.schema_name(name);
            return name.to_owned();
        }
        let quoted = |part: &Part, text: &str| {
            *part == Part::Quoted && text.get(1..text.len() - 1) == Some(name)
        };
        // A quoted alias can be any text. It stays as the SQL keeps it, or becomes what the SQL
        // gets, so that a driver finds the column by its name.
        if !value && all.iter().any(|(part, from, to)| quoted(part, &self.sql[*from..*to])) {
            let plain = s.is_name(&name.replace(' ', "_"));
            return if plain { name.to_owned() } else { s.opaque(name) };
        }
        let code = !value
            && all
                .iter()
                .any(|(part, from, _)| !literal(part) && self.sql[*from..].starts_with(name));
        if code { s.sql(name, self.protocol).0 } else { s.opaque(name) }
    }

    /// Whether each column can hold a private number, also behind an alias.
    pub fn private(&self, columns: &[Column], unnamed: bool, s: &Scrubber) -> Vec<bool> {
        let masker = Masker::new(&s.redactor, std::collections::BTreeSet::new());
        let statement = Statement::read(self.sql, self.protocol, &masker);
        let holds = statement.secret_columns(columns, unnamed, &masker);
        let counts = |name: &str| s.redactor.blocks(name) && !s.is_private(name);
        holds.iter().zip(columns).map(|(h, c)| *h != Holds::Data && !counts(&c.name)).collect()
    }
}

/// The column of a cell, and what its statement says about it.
pub struct Cell<'a> {
    pub column: &'a Column,
    pub class: Class,
    pub private: bool,
}

impl Scrubber {
    /// True for a cell that the user keeps. Its `text` then stays wherever the capture holds it.
    pub fn keeps_cell(&mut self, column: &Column, text: Option<&str>) -> bool {
        let kept = self.keeps_column(&column.name) || self.keeps_column(&column.origin);
        if kept {
            self.keep_value(&column.name, text.unwrap_or_default());
        }
        kept
    }

    /// The new text of a cell whose text form is `text`.
    pub fn cell(&mut self, source: &Source, cell: &Cell, text: &str) -> String {
        let Cell { column: Column { name, .. }, class, private } = cell;
        match class {
            Class::Number => self.number(text, *private, true).unwrap_or_else(|| text.to_owned()),
            Class::Date if *private => {
                format!("2000-01-01{}", text.get(10..).unwrap_or_default())
            }
            Class::Date | Class::Plain => text.to_owned(),
            Class::Bytes => self.opaque(text),
            Class::Uuid => self.text(name, text),
            Class::Text | Class::Network if !source.catalog => self.value(name, text, *private),
            _ if source.protocol == Protocol::Mysql => self.catalog_cell(text),
            _ => self.pg_catalog_cell(name, text, *private),
        }
    }
}
