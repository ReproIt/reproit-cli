//! The recorded types of a result, from what `sqlx` learned of them
//! (`reproit_wire_postgres::types`). `sqlx` reads a multirange as a base
//! type, so record asks the database for its range type.

use reproit_wire_postgres::types::{MAX_DEPTH, PgKind, PgType, PgTypes};
use reproit_wire_postgres::value;
use sqlx::postgres::{PgTypeInfo, PgTypeKind};
use sqlx::{Column, Row, TypeInfo};

/// The range type of each multirange, which `sqlx` reads as a base type.
const RANGES_SQL: &str = "SELECT rngmultitypid::int8, rngtypid::regtype::text \
    FROM pg_catalog.pg_range WHERE rngmultitypid = ANY($1::int8[]::oid[])";

/// Adds to the recorded types what `sqlx` knows of a type.
pub(super) trait Describe {
    fn add(&mut self, info: &PgTypeInfo, depth: usize) -> Result<(), String>;

    async fn add_ranges(&mut self, connection: &mut sqlx::PgConnection) -> Result<(), String>;
}

impl Describe for PgTypes {
    /// Adds the type of a column at `depth` and each type that it holds,
    /// except a type that the codec reads with no description.
    fn add(&mut self, info: &PgTypeInfo, depth: usize) -> Result<(), String> {
        let oid = |info: &PgTypeInfo| info.oid().map_or(0, |oid| oid.0);
        let (id, kind) = (oid(info), info.kind());
        let base = matches!(kind, PgTypeKind::Simple | PgTypeKind::Pseudo);
        if self.get(id).is_some() || base && value::is_builtin(id) {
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
    async fn add_ranges(&mut self, connection: &mut sqlx::PgConnection) -> Result<(), String> {
        let base = self.0.iter().filter(|ty| ty.kind == PgKind::Simple);
        let oids: Vec<i64> = base.map(|ty| i64::from(ty.oid)).collect();
        if oids.is_empty() {
            return Ok(());
        }
        let failed = |e: &dyn std::fmt::Display| format!("the range type of a multirange: {e}");
        let query = sqlx::query_as::<_, (i64, String)>(RANGES_SQL).bind(oids);
        for (multirange, range) in query
            .fetch_all(&mut *connection)
            .await
            .map_err(|e| failed(&e))?
        {
            // `sqlx` describes a type in a column, so one NULL of the type.
            let sql = format!("SELECT NULL::{range}");
            let row = sqlx::query(&sql)
                .fetch_one(&mut *connection)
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
}

#[cfg(test)]
mod tests;
