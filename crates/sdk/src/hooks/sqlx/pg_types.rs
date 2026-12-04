//! The types of one database in a result. `sqlx` knows each type that
//! Postgres defines by its OID. For another type (an enum, a composite, a
//! domain, an extension type such as `citext`) it asks the catalog of the
//! database, and replay has no database. So record keeps what `sqlx`
//! learned (`types`, next to `fields`), `wire` answers the catalog queries
//! of `sqlx` from it, and `PgTypes::codec` gives the form of the values to
//! record and replay alike, so the two cannot disagree.

use std::collections::HashSet;

use reproit_engine::pg_value::{self, BYTEA, Codec, TEXT, Types};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::postgres::{PgTypeInfo, PgTypeKind};
use sqlx::{Column, Row, TypeInfo};

/// How deep types nest. A deeper or looped description is not valid.
const MAX_DEPTH: usize = 32;
/// The range type of each multirange, which `sqlx` reads as a base type.
const RANGES_SQL: &str = "SELECT rngmultitypid::int8, rngtypid::regtype::text \
    FROM pg_catalog.pg_range WHERE rngmultitypid = ANY($1::int8[]::oid[])";

/// A type of the database, or a type that holds other types.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct PgType {
    pub(super) oid: u32,
    /// The `regtype` text, which `sqlx` uses as the name of the type.
    pub(super) name: String,
    #[serde(flatten)]
    pub(super) kind: PgKind,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub(super) enum PgKind {
    /// A base type, such as `citext` or `hstore`.
    Simple,
    Enum {
        labels: Vec<String>,
    },
    /// The name and the type OID of each field, in order.
    Composite {
        fields: Vec<(String, u32)>,
    },
    Domain {
        base: u32,
    },
    Array {
        element: u32,
    },
    Range {
        subtype: u32,
    },
    Multirange {
        range: u32,
    },
}

impl PgKind {
    /// The types that a value of this kind holds.
    fn inner(&self) -> Vec<u32> {
        match self {
            PgKind::Simple | PgKind::Enum { .. } => Vec::new(),
            PgKind::Composite { fields } => fields.iter().map(|(_, oid)| *oid).collect(),
            PgKind::Domain { base: oid }
            | PgKind::Array { element: oid }
            | PgKind::Range { subtype: oid }
            | PgKind::Multirange { range: oid } => vec![*oid],
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct PgTypes(Vec<PgType>);

impl PgTypes {
    /// Adds the type of a column at `depth` and each type that it holds,
    /// except a type that the codec reads with no description.
    pub(super) fn add(&mut self, info: &PgTypeInfo, depth: usize) -> Result<(), String> {
        let oid = |info: &PgTypeInfo| info.oid().map_or(0, |oid| oid.0);
        let (id, kind) = (oid(info), info.kind());
        let base = matches!(kind, PgTypeKind::Simple | PgTypeKind::Pseudo);
        if self.get(id).is_some() || base && pg_value::is_builtin(id) {
            return Ok(());
        }
        if depth > MAX_DEPTH {
            return Err(format!(
                "type {} nests more than {MAX_DEPTH} deep",
                info.name()
            ));
        }
        let (kind, inner): (PgKind, Vec<&PgTypeInfo>) = match kind {
            PgTypeKind::Simple | PgTypeKind::Pseudo => (PgKind::Simple, Vec::new()),
            PgTypeKind::Enum(labels) => (
                PgKind::Enum {
                    labels: labels.to_vec(),
                },
                Vec::new(),
            ),
            PgTypeKind::Domain(base) => (PgKind::Domain { base: oid(base) }, vec![base]),
            PgTypeKind::Array(element) => (
                PgKind::Array {
                    element: oid(element),
                },
                vec![element],
            ),
            PgTypeKind::Range(subtype) => (
                PgKind::Range {
                    subtype: oid(subtype),
                },
                vec![subtype],
            ),
            PgTypeKind::Composite(fields) => {
                let named = fields.iter().map(|(name, ty)| (name.clone(), oid(ty)));
                let fields_kind = PgKind::Composite {
                    fields: named.collect(),
                };
                (fields_kind, fields.iter().map(|(_, ty)| ty).collect())
            }
        };
        let name = info.name().to_owned();
        self.0.push(PgType {
            oid: id,
            name,
            kind,
        });
        inner.into_iter().try_for_each(|ty| self.add(ty, depth + 1))
    }

    /// Describes each multirange by its range type, which only the database
    /// knows: `sqlx` reads a multirange as a base type.
    pub(super) async fn add_ranges(&mut self, pool: &sqlx::PgPool) -> Result<(), String> {
        let base = self.0.iter().filter(|ty| ty.kind == PgKind::Simple);
        let oids: Vec<i64> = base.map(|ty| i64::from(ty.oid)).collect();
        if oids.is_empty() {
            return Ok(());
        }
        let failed = |e: &dyn std::fmt::Display| format!("the range type of a multirange: {e}");
        let query = sqlx::query_as::<_, (i64, String)>(RANGES_SQL).bind(oids);
        for (multirange, range) in query.fetch_all(pool).await.map_err(|e| failed(&e))? {
            // `sqlx` describes a type in a column, so one NULL of the type.
            let sql = format!("SELECT NULL::{range}");
            let row = sqlx::query(&sql)
                .fetch_one(pool)
                .await
                .map_err(|e| failed(&e))?;
            let info = row.columns()[0].type_info();
            let range = info.oid().map_or(0, |oid| oid.0);
            let multirange = self.0.iter_mut().find(|ty| i64::from(ty.oid) == multirange);
            if let Some(ty) = multirange {
                ty.kind = PgKind::Multirange { range };
            }
            self.add(info, 1)?;
        }
        Ok(())
    }

    /// The recorded types of a result. A result of built-in types has none.
    pub(super) fn parse(value: &Value) -> Result<PgTypes, String> {
        let wrong = |e: &dyn std::fmt::Display| format!("the recorded column types: {e}");
        let types = PgTypes(match value {
            Value::Null => Vec::new(),
            _ => Vec::deserialize(value).map_err(|e| wrong(&e))?,
        });
        // Each round adds the types that hold only types already added, so
        // a type in a loop is never added.
        let mut valid = HashSet::new();
        for _ in 0..=MAX_DEPTH {
            let holds_valid = |ty: &&PgType| {
                let inner = ty.kind.inner().into_iter();
                inner
                    .into_iter()
                    .all(|o| valid.contains(&o) || types.get(o).is_none())
            };
            let next: Vec<u32> = types
                .0
                .iter()
                .filter(holds_valid)
                .map(|ty| ty.oid)
                .collect();
            valid.extend(next);
        }
        if types.0.iter().any(|ty| !valid.contains(&ty.oid)) {
            return Err(wrong(&format!(
                "types nest more than {MAX_DEPTH} deep, or in a loop"
            )));
        }
        Ok(types)
    }

    pub(super) fn get(&self, oid: u32) -> Option<&PgType> {
        self.0.iter().find(|ty| ty.oid == oid)
    }

    pub(super) fn to_json(&self) -> Option<Value> {
        (!self.0.is_empty()).then(|| json!(self.0))
    }
}

impl Types for PgTypes {
    /// An enum and `citext` are text, a domain is its base type, and `cube`
    /// is exact bytes.
    fn codec(&self, oid: u32) -> Result<Codec<'_>, String> {
        let mut oid = oid;
        // `parse` stops a loop of domains, and the bound is a second guard.
        for _ in 0..=MAX_DEPTH {
            let Some(ty) = self.get(oid) else {
                return Ok(Codec::Builtin(oid));
            };
            let name = ty.name.rsplit('.').next().unwrap_or_default();
            return match &ty.kind {
                PgKind::Domain { base } => {
                    oid = *base;
                    continue;
                }
                PgKind::Enum { .. } => Ok(Codec::Builtin(TEXT)),
                PgKind::Array { element } => Ok(Codec::Array(*element)),
                PgKind::Composite { fields } => Ok(Codec::Composite(fields)),
                PgKind::Range { subtype } => Ok(Codec::Range(*subtype)),
                PgKind::Multirange { range } => Ok(Codec::Multirange(*range)),
                PgKind::Simple if name == "citext" => Ok(Codec::Builtin(TEXT)),
                PgKind::Simple if ["ltree", "lquery", "ltxtquery"].contains(&name) => {
                    Ok(Codec::Versioned)
                }
                PgKind::Simple if name == "hstore" => Ok(Codec::Store),
                PgKind::Simple if name == "cube" => Ok(Codec::Builtin(BYTEA)),
                PgKind::Simple => Err(format!("sqlx does not decode type {}", ty.name)),
            };
        }
        Err(format!("types nest more than {MAX_DEPTH} deep"))
    }
}

#[cfg(test)]
mod tests;
