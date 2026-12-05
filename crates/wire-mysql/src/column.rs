//! The recorded form of a result column: what a MySQL server tells a driver
//! about a column, and what the codec needs to read its values. Replay sends
//! the same description again, so the driver decodes the same types.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// MySQL allows at most 4096 columns in a table.
pub const MAX_COLUMNS: usize = 4096;
/// MySQL allows 256 characters in an alias, of at most 4 bytes each.
pub const MAX_NAME_BYTES: usize = 1024;
/// The character set of bytes that are not text.
pub const BINARY_CHARSET: u16 = 63;
pub const UNSIGNED_FLAG: u16 = 32;
pub const BINARY_FLAG: u16 = 128;

/// Defines `ColumnType` and its parse from one list.
macro_rules! column_types {
    ($($name:ident = $byte:literal,)*) => {
        /// The type byte of a column in the protocol: the types that a server
        /// sends in a result. The others, such as `NEWDATE`, are only in the
        /// storage of a table.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(try_from = "u8", into = "u8")]
        pub enum ColumnType {
            $($name = $byte,)*
        }

        impl TryFrom<u8> for ColumnType {
            type Error = String;

            fn try_from(byte: u8) -> Result<Self, String> {
                match byte {
                    $($byte => Ok(ColumnType::$name),)*
                    _ => Err(format!("column type {byte:#04x} is not supported")),
                }
            }
        }

        impl ColumnType {
            /// The type by the name of its variant, which is the name that
            /// `sqlx` gives it too.
            pub fn from_name(name: &str) -> Option<ColumnType> {
                match name {
                    $(stringify!($name) => Some(ColumnType::$name),)*
                    _ => None,
                }
            }
        }
    };
}

column_types! {
    Decimal = 0x00,
    Tiny = 0x01,
    Short = 0x02,
    Long = 0x03,
    Float = 0x04,
    Double = 0x05,
    Null = 0x06,
    Timestamp = 0x07,
    LongLong = 0x08,
    Int24 = 0x09,
    Date = 0x0a,
    Time = 0x0b,
    Datetime = 0x0c,
    Year = 0x0d,
    VarChar = 0x0f,
    Bit = 0x10,
    Json = 0xf5,
    NewDecimal = 0xf6,
    Enum = 0xf7,
    Set = 0xf8,
    TinyBlob = 0xf9,
    MediumBlob = 0xfa,
    LongBlob = 0xfb,
    Blob = 0xfc,
    VarString = 0xfd,
    String = 0xfe,
    Geometry = 0xff,
}

impl From<ColumnType> for u8 {
    fn from(ty: ColumnType) -> u8 {
        ty as u8
    }
}

/// One column of a result, as the record keeps it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Column {
    pub name: String,
    #[serde(rename = "type")]
    pub column_type: ColumnType,
    /// The flags of the column definition, such as `UNSIGNED_FLAG`.
    pub flags: u16,
    /// The collation ID. A driver that does not tell it leaves it out, and
    /// then `BINARY_FLAG` tells bytes from text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charset: Option<u16>,
    #[serde(default)]
    pub decimals: u8,
    /// The display width: `sqlx` names a `TINYINT(1)` `BOOLEAN`.
    #[serde(default)]
    pub max_length: u32,
}

impl Column {
    /// Whether the values of a string or blob column are bytes, not text.
    pub fn is_binary(&self) -> bool {
        match self.charset {
            Some(charset) => charset == BINARY_CHARSET,
            None => self.flags & BINARY_FLAG != 0,
        }
    }

    /// The recorded columns of a result, in order.
    pub fn parse_all(value: &Value) -> Result<Vec<Column>, String> {
        let wrong = |e: &dyn std::fmt::Display| format!("the recorded columns: {e}");
        let items = value.as_array().ok_or_else(|| wrong(&"not an array"))?;
        if items.len() > MAX_COLUMNS {
            return Err(wrong(&format!("more than {MAX_COLUMNS} columns")));
        }
        let parse = |(index, item): (usize, &Value)| {
            let column = Column::deserialize(item).map_err(|e| wrong(&format!("{index}: {e}")))?;
            if column.name.len() > MAX_NAME_BYTES {
                return Err(wrong(&format!("the name of column {index} is too long")));
            }
            Ok(column)
        };
        items.iter().enumerate().map(parse).collect()
    }
}

#[cfg(test)]
mod tests;
