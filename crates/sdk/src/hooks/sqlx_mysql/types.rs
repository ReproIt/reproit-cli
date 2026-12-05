//! The recorded form of a `sqlx` column (`reproit_wire_mysql::Column`).
//! `sqlx` keeps the fields of a column private, so record reads the serde
//! form that its `offline` feature adds: the type and flags by name.

use reproit_wire_mysql::{Column, ColumnType};
use sqlx::Column as _;
use sqlx::mysql::MySqlColumn;

/// The column flags by the names that `sqlx` gives them. `sqlx` drops each
/// other bit when it reads a column.
const FLAGS: [(&str, u16); 15] = [
    ("NOT_NULL", 1),
    ("PRIMARY_KEY", 2),
    ("UNIQUE_KEY", 4),
    ("MULTIPLE_KEY", 8),
    ("BLOB", 16),
    ("UNSIGNED", 32),
    ("ZEROFILL", 64),
    ("BINARY", 128),
    ("ENUM", 256),
    ("AUTO_INCREMENT", 512),
    ("TIMESTAMP", 1024),
    ("SET", 2048),
    ("NO_DEFAULT_VALUE", 4096),
    ("ON_UPDATE_NOW", 8192),
    ("NUM", 32768),
];

/// `sqlx` keeps no collation, so `BINARY` tells bytes from text, as in `sqlx`.
pub(super) fn column(column: &MySqlColumn) -> Result<Column, String> {
    let info = serde_json::to_value(column.type_info()).map_err(|e| e.to_string())?;
    let name = info["type"].as_str();
    let column_type = name.and_then(ColumnType::from_name);
    let column_type = column_type.ok_or_else(|| format!("type {} is not known", info["type"]))?;
    let flags = flags(info["flags"].as_str().ok_or("the column has no flags")?)?;
    let max_length = match info["max_size"].as_u64() {
        Some(size) => u32::try_from(size).map_err(|_| format!("the width {size} is too large"))?,
        None => 0,
    };
    Ok(Column {
        name: column.name().to_owned(),
        column_type,
        flags,
        charset: None,
        decimals: 0,
        max_length,
    })
}

/// Flags as `bitflags` writes them: names joined by ` | `.
pub(super) fn flags(text: &str) -> Result<u16, String> {
    let mut parts = text
        .split('|')
        .map(str::trim)
        .filter(|part| !part.is_empty());
    parts.try_fold(0, |all, part| {
        let found = FLAGS.iter().find(|(name, _)| *name == part);
        let bits = found.map(|(_, bits)| *bits);
        bits.map(|bits| all | bits)
            .ok_or_else(|| format!("the flag {part} is not known"))
    })
}
