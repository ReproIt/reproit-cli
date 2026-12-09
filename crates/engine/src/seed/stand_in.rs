//! Stand-ins: the values that the seed writes where the capture holds no
//! value of the column type (decisions 319 and 325). Each is valid for the
//! type, differs for each row or original, and is the same for one original.
//! A mask in a typed column gets the stand-in of its number (`StandIns`): the
//! seed writes it, the SDK binds it in place of the masked parameter, and
//! replay reads it as the mask where it compares with the recording.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

use super::{Column, Schema, Table, key_text, seed_value, unique_keys};
use crate::redact::is_masked;

/// The rows of each table by their primary key, as `Plan::seeded` holds them.
pub(super) type Rows = BTreeMap<String, BTreeMap<Vec<String>, Map<String, Value>>>;

/// The value forms of a stand-in. `Number` holds the largest value of the
/// type. `Fixed` is a type with no value for each row (a boolean, an enum,
/// JSON, an array), so the typed zero stays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Form {
    Text,
    Number(u64),
    Uuid,
    Date,
    Timestamp,
    Inet,
    Bytes,
    Fixed,
}

/// The largest whole number that a JSON reader holds without loss.
pub(super) const SAFE_INTEGER: u64 = (1 << 53) - 1;

/// The form of a Postgres type, as `format_type` gives it.
pub(super) fn postgres_form(kind: &str) -> Form {
    let starts = |prefixes: &[&str]| prefixes.iter().any(|p| kind.starts_with(p));
    match kind {
        _ if kind.ends_with("[]") => Form::Fixed,
        _ if starts(&["text", "character", "citext", "name", "bpchar", "varchar"]) => Form::Text,
        _ if starts(&["smallint"]) => Form::Number(i16::MAX as u64),
        _ if starts(&["integer"]) => Form::Number(i32::MAX as u64),
        _ if starts(&["numeric"]) => Form::Number(decimal_max(kind)),
        _ if starts(&["bigint", "real", "double", "money"]) => Form::Number(SAFE_INTEGER),
        "uuid" => Form::Uuid,
        "date" => Form::Date,
        _ if starts(&["timestamp"]) => Form::Timestamp,
        "inet" | "cidr" => Form::Inet,
        "bytea" => Form::Bytes,
        _ => Form::Fixed,
    }
}

/// The largest whole number of `numeric(p, s)` or `decimal(p, s)`.
pub(super) fn decimal_max(kind: &str) -> u64 {
    let digits = kind.split(['(', ')']).nth(1).unwrap_or("15");
    let mut parts = digits
        .split(',')
        .map(|part| part.trim().parse::<u32>().unwrap_or(0));
    let whole = parts
        .next()
        .unwrap_or(15)
        .saturating_sub(parts.next().unwrap_or(0));
    10_u64.pow(whole.min(15)) - 1
}

/// The `n`th stand-in of a form, from 1, or `None` past the range of the form.
pub(super) fn nth(form: Form, n: u64) -> Option<Value> {
    Some(match form {
        Form::Text => json!(format!("reproit-stand-in-{n}")),
        Form::Number(max) => json!(Some(n).filter(|n| *n <= max)?),
        Form::Uuid => json!(format!("00000000-0000-4000-8000-{n:012x}")),
        // Mid-year at noon, so a client in any time zone keeps the year.
        Form::Date | Form::Timestamp => {
            let year = 1970 + Some(n).filter(|n| *n < 8000)?;
            let time = if form == Form::Date { "" } else { " 12:00:00" };
            json!(format!("{year}-07-01{time}"))
        }
        Form::Inet => {
            let n = Some(n).filter(|n| *n < 1 << 24)?;
            json!(format!("10.{}.{}.{}", n >> 16, n >> 8 & 255, n & 255))
        }
        Form::Bytes => json!(format!("\\x{n:016x}")),
        Form::Fixed => return None,
    })
}

/// The stand-ins of the unread `NOT NULL` columns with no default that a
/// unique key holds, for each seeded row. A column of no other key keeps its
/// typed zero: a zero is valid, and no key needs it to differ.
pub(super) fn unread(schema: &Schema, seeded: &Rows, form: fn(&str) -> Form) -> Rows {
    let mut stand_ins = Rows::new();
    for (name, rows) in seeded {
        let Some(table) = schema.tables.get(name) else {
            continue;
        };
        for column in keyed_columns(table) {
            let kind = form(&column.type_name);
            let held: BTreeSet<String> = rows
                .values()
                .filter_map(|row| key_text(row.get(&column.name)?))
                .collect();
            let mut n = 0_u64;
            for (key, _) in rows
                .iter()
                .filter(|(_, row)| !row.contains_key(&column.name))
            {
                let value = loop {
                    n += 1;
                    match nth(kind, n) {
                        Some(value) if key_text(&value).is_some_and(|t| held.contains(&t)) => {}
                        other => break other,
                    }
                };
                let Some(value) = value else { break };
                let row = stand_ins
                    .entry(name.clone())
                    .or_default()
                    .entry(key.clone());
                row.or_default().insert(column.name.clone(), value);
            }
        }
    }
    stand_ins
}

/// The columns of a unique key that the seed must fill when no read gave them.
fn keyed_columns(table: &Table) -> impl Iterator<Item = &Column> {
    let keyed: BTreeSet<&String> = unique_keys(table).into_iter().flatten().collect();
    let filled = |c: &&Column| c.not_null && !c.has_default && !c.generated;
    (table.columns.iter()).filter(move |c| filled(c) && keyed.contains(&c.name))
}

/// The stand-in of each mask that a typed column holds (decision 325): its
/// number and the form of the first such column. A mask stays the value
/// that the app and the recording see. Only the seeded database holds the
/// stand-in, so a typed column keeps its type, its order, and its keys.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StandIns(BTreeMap<String, (u64, Form)>);

/// True for a form that cannot hold the text of a mask.
fn typed(form: Form) -> bool {
    !matches!(form, Form::Text | Form::Fixed)
}

/// The text of the `n`th stand-in of a form, as a parameter or a text column takes it.
fn text(form: Form, n: u64) -> Option<String> {
    nth(form, n).and_then(|value| key_text(&value))
}

impl StandIns {
    /// Gives each mask that a typed column of `seeded` or `created` holds a
    /// number, from 1 in mask order, past each number whose value a row
    /// holds. Then writes the stand-ins into `seeded`. A text column takes the
    /// text of the stand-in too, so one original has one value everywhere.
    pub(super) fn fill(
        schema: &Schema,
        seeded: &mut Rows,
        created: &[(String, Map<String, Value>)],
        form: fn(&str) -> Form,
    ) -> Result<StandIns, String> {
        let column = |table: &str, name: &str| {
            let columns = &schema.tables.get(table)?.columns;
            columns.iter().find(|c| c.name == name)
        };
        let rows = seeded
            .iter()
            .flat_map(|(t, rows)| rows.values().map(move |r| (t, r)));
        let (mut masks, mut held) = (BTreeMap::new(), BTreeSet::new());
        for (table, row) in rows.chain(created.iter().map(|(t, r)| (t, r))) {
            for (name, value) in row {
                let kind = column(table, name).map(|c| form(&c.type_name));
                let mask = value.as_str().filter(|text| is_masked(text));
                match (mask, kind.filter(|f| typed(*f))) {
                    (Some(mask), Some(kind)) => _ = masks.entry(mask).or_insert(kind),
                    (Some(_), None) => {}
                    (None, _) => held.extend(key_text(value)),
                }
            }
        }
        let mut stand_ins = StandIns::default();
        let mut n = 0_u64;
        for (mask, kind) in masks {
            // Each pass takes the next number, so the loop ends at the range of the form.
            let value = loop {
                n += 1;
                match nth(kind, n) {
                    Some(value) if key_text(&value).is_some_and(|t| held.contains(&t)) => {}
                    other => break other,
                }
            };
            let many = "the capture holds more masked values than a column type has stand-ins";
            value.ok_or_else(|| many.to_owned())?;
            stand_ins.0.insert(mask.to_owned(), (n, kind));
        }
        for (table, rows) in seeded.iter_mut() {
            for (name, value) in rows.values_mut().flat_map(|row| row.iter_mut()) {
                let Some(column) = column(table, name) else {
                    continue;
                };
                let never = |()| format!("{table}.{name} cannot hold the stand-in of a mask");
                if let Some(stand_in) = stand_ins
                    .value(form(&column.type_name), value)
                    .map_err(never)?
                {
                    *value = stand_in;
                }
            }
        }
        Ok(stand_ins)
    }

    /// The stand-in that a column of `form` holds for `value`, or `None` when
    /// `value` stays. An error is a number past the range of the form.
    fn value(&self, form: Form, value: &Value) -> Result<Option<Value>, ()> {
        let Some(&(n, own)) = value.as_str().and_then(|mask| self.0.get(mask)) else {
            return Ok(None);
        };
        let stand_in = match form {
            Form::Fixed => return Ok(None),
            Form::Text => text(own, n).map(Value::String),
            typed => nth(typed, n),
        };
        stand_in.map(Some).ok_or(())
    }

    /// The text of each stand-in by its mask. The SDK binds it in place of a
    /// masked parameter in seeded replay (`serve::seeded_stand_in`).
    pub fn parameters(&self) -> BTreeMap<&str, String> {
        let pairs = self.0.iter();
        pairs
            .filter_map(|(mask, &(n, form))| Some((mask.as_str(), text(form, n)?)))
            .collect()
    }

    /// `live` with the mask of `recorded` at each place where `live` holds
    /// the stand-in of that mask, so a seeded value reads as the recorded one.
    pub fn adopt(&self, recorded: &Value, live: &mut Value) {
        self.adopt_at(recorded, live, 0);
    }

    fn adopt_at(&self, recorded: &Value, live: &mut Value, depth: usize) {
        // The nesting limit of `serde_json`: a value that came in as JSON is read in full.
        if depth > 128 {
            return;
        }
        // A tagged value of the Node.js SDK holds its mask inside the tag.
        if let Value::String(mask) = seed_value(recorded)
            && self.renders(&mask, live)
        {
            *live = recorded.clone();
            return;
        }
        match (recorded, live) {
            (Value::Array(before), Value::Array(after)) => {
                for (before, after) in before.iter().zip(after) {
                    self.adopt_at(before, after, depth + 1);
                }
            }
            (Value::Object(before), Value::Object(after)) => {
                for (name, after) in after.iter_mut() {
                    if let Some(before) = before.get(name) {
                        self.adopt_at(before, after, depth + 1);
                    }
                }
            }
            _ => {}
        }
    }

    /// True when `live` is the stand-in of `mask` as a driver or the app
    /// gives it: the same number, the same text (an address with its prefix
    /// length), or for a date or a time a value on its day or a day next to
    /// it, because a client in another time zone moves it.
    fn renders(&self, mask: &str, live: &Value) -> bool {
        let Some(&(n, form)) = self.0.get(mask) else {
            return false;
        };
        let (Some(live), Some(stand_in)) = (key_text(live), text(form, n)) else {
            return false;
        };
        match form {
            Form::Number(_) => live.parse::<f64>().ok() == stand_in.parse::<f64>().ok(),
            Form::Date | Form::Timestamp => ["06-30", "07-01", "07-02"]
                .iter()
                .any(|day| live.starts_with(&format!("{}-{day}", &stand_in[..4]))),
            _ => live.split('/').next() == Some(stand_in.as_str()),
        }
    }
}

#[cfg(test)]
mod tests;
