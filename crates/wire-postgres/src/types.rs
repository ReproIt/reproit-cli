//! The types of one database in a result. A driver knows each type that
//! Postgres defines by its OID. For another type (an enum, a composite, a
//! domain, an extension type such as `citext`) it asks the catalog of the
//! database, and replay has no database. So record keeps what the driver
//! learned (`types`, next to `fields`), the server answers the catalog
//! queries of the driver from it, and `PgTypes::codec` gives the form of the
//! values to record and replay alike, so the two cannot disagree.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::value::{BYTEA, Codec, TEXT, Types};

/// How deep types nest. A deeper or looped description is not valid.
pub const MAX_DEPTH: usize = 32;

/// A type of the database, or a type that holds other types.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PgType {
    pub oid: u32,
    /// The `regtype` text, which the driver uses as the name of the type.
    pub name: String,
    #[serde(flatten)]
    pub kind: PgKind,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum PgKind {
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
pub struct PgTypes(pub Vec<PgType>);

impl PgTypes {
    /// The recorded types of a result. A result of built-in types has none.
    pub fn parse(value: &Value) -> Result<PgTypes, String> {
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

    pub fn get(&self, oid: u32) -> Option<&PgType> {
        self.0.iter().find(|ty| ty.oid == oid)
    }

    pub fn to_json(&self) -> Option<Value> {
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
