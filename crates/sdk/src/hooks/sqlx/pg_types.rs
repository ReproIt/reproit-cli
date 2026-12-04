//! The types of one database in a result. `sqlx` knows each type that
//! Postgres defines by its OID. For another type (an enum, a composite, a
//! domain, an extension type such as `citext`) it asks the catalog of the
//! database, and replay has no database. So record keeps what `sqlx`
//! learned (`types`, next to `fields`), `wire` answers the catalog queries
//! of `sqlx` from it, and `PgTypes::codec` gives the form of the values to
//! record and replay alike, so the two cannot disagree.

use reproit_engine::pg_value::{BYTEA, Codec, TEXT, TEXTS, Types};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::TypeInfo;
use sqlx::postgres::{PgTypeInfo, PgTypeKind};

/// Postgres gives each type that it does not define an OID from here.
const FIRST_USER_OID: u32 = 16_384;
/// The most types that one result describes.
const MAX_TYPES: usize = 64;

/// A type of the database, or an array, which names its element type.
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
}

#[derive(Debug, Default)]
pub(super) struct PgTypes(Vec<PgType>);

impl PgTypes {
    /// Adds the type of a column and each type that it holds.
    pub(super) fn add(&mut self, info: &PgTypeInfo) -> Result<(), String> {
        let oid = |info: &PgTypeInfo| info.oid().map_or(0, |oid| oid.0);
        let id = oid(info);
        if self.get(id).is_some() {
            return Ok(());
        }
        let kind = match info.kind() {
            PgTypeKind::Array(element) => PgKind::Array {
                element: oid(element),
            },
            _ if id < FIRST_USER_OID => return Ok(()),
            PgTypeKind::Simple => PgKind::Simple,
            PgTypeKind::Pseudo => return Err(format!("type {} is not supported", info.name())),
            PgTypeKind::Enum(labels) => PgKind::Enum {
                labels: labels.to_vec(),
            },
            PgTypeKind::Domain(base) => PgKind::Domain { base: oid(base) },
            PgTypeKind::Range(subtype) => PgKind::Range {
                subtype: oid(subtype),
            },
            PgTypeKind::Composite(fields) => {
                let fields = fields.iter().map(|(name, ty)| (name.clone(), oid(ty)));
                PgKind::Composite {
                    fields: fields.collect(),
                }
            }
        };
        if self.0.len() == MAX_TYPES {
            return Err(format!("the columns have more than {MAX_TYPES} types"));
        }
        let name = info.name().to_owned();
        self.0.push(PgType {
            oid: id,
            name,
            kind,
        });
        match info.kind() {
            PgTypeKind::Array(inner) | PgTypeKind::Domain(inner) | PgTypeKind::Range(inner) => {
                self.add(inner)
            }
            PgTypeKind::Composite(fields) => fields.iter().try_for_each(|(_, ty)| self.add(ty)),
            _ => Ok(()),
        }
    }

    /// The recorded types of a result. A result of built-in types has none.
    pub(super) fn parse(value: &Value) -> Result<PgTypes, String> {
        let wrong = |e: &dyn std::fmt::Display| format!("the recorded column types: {e}");
        let types = match value {
            Value::Null => Vec::new(),
            _ => Vec::deserialize(value).map_err(|e| wrong(&e))?,
        };
        if types.len() > MAX_TYPES {
            return Err(wrong(&format!("more than {MAX_TYPES}")));
        }
        Ok(PgTypes(types))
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
    /// and a range are exact bytes.
    fn codec(&self, oid: u32) -> Result<Codec<'_>, String> {
        let mut oid = oid;
        // The bound stops a loop of domains in a damaged capture.
        for _ in 0..=self.0.len() {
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
                // Hex would hide text bounds from redaction.
                PgKind::Range { subtype }
                    if *subtype < FIRST_USER_OID && !TEXTS.contains(subtype) =>
                {
                    Ok(Codec::Builtin(BYTEA))
                }
                PgKind::Simple if name == "citext" => Ok(Codec::Builtin(TEXT)),
                PgKind::Simple if ["ltree", "lquery", "ltxtquery"].contains(&name) => {
                    Ok(Codec::Versioned)
                }
                PgKind::Simple if name == "hstore" => Ok(Codec::Store),
                PgKind::Simple if name == "cube" => Ok(Codec::Builtin(BYTEA)),
                PgKind::Simple | PgKind::Range { .. } => {
                    Err(format!("type {} is not supported", ty.name))
                }
            };
        }
        Err("a domain is its own base type".into())
    }
}

#[cfg(test)]
mod tests;
