use serde_json::json;

use super::*;
use crate::column::ColumnType;

fn column(name: &str, column_type: ColumnType) -> Column {
    Column {
        name: name.into(),
        column_type,
        flags: 0,
        charset: None,
        decimals: 0,
        max_length: 0,
    }
}

#[test]
fn only_set_statements_set_up_the_session() {
    let setup = [
        "SET NAMES utf8mb4",
        "  set time_zone='+00:00';",
        "Set\tsql_mode=''",
    ];
    for sql in setup {
        assert!(is_session_setup(sql.as_bytes()), "{sql}");
    }
    for sql in ["SELECT 1", "SETTINGS", "SET", " ", "", "UPDATE t SET a = 1"] {
        assert!(!is_session_setup(sql.as_bytes()), "{sql}");
    }
}

#[test]
fn rows_mark_null_in_the_bitmap_and_with_the_text_mark() {
    // Ten columns: the NULL bitmap of a binary row has two bytes.
    let columns: Vec<Column> = (0..10)
        .map(|i| column(&format!("c{i}"), ColumnType::Tiny))
        .collect();
    let mut row: Vec<Value> = (1..=10).map(|i| json!(i)).collect();
    (row[0], row[9]) = (Value::Null, Value::Null);
    let (binary, text) = encode_row(&columns, &row).unwrap();
    // The header, bits 2 and 11, and the eight values.
    assert_eq!(binary[..3], [0, 0b100, 0b1000]);
    assert_eq!(binary[3..], [2, 3, 4, 5, 6, 7, 8, 9]);
    assert_eq!(text[0], 0xfb);
    assert_eq!(text[1..3], [1, b'2']);
    assert_eq!(*text.last().unwrap(), 0xfb);
}

#[test]
fn a_definition_holds_the_recorded_description() {
    let mut id = column("id", ColumnType::LongLong);
    (id.flags, id.max_length, id.decimals) = (32, 20, 0);
    let id = definition(&id);
    let names = [&[3][..], b"def", &[0, 0, 0], &[2], b"id", &[2], b"id"].concat();
    assert_eq!(id[..names.len()], names);
    // The size of the fixed fields, binary, the width, the type, the flags,
    // the decimals, and the filler.
    let fixed = [0x0c, 63, 0, 20, 0, 0, 0, 0x08, 32, 0, 0, 0, 0];
    assert_eq!(id[names.len()..], fixed);
    let text = definition(&column("t", ColumnType::VarChar));
    assert_eq!(text[12..14], [255, 0]);
}

#[test]
fn replies_that_cannot_replay_fail_before_a_connection() {
    let error = |columns: &[Column], rows: &[Vec<Value>]| match Reply::rows(columns, rows) {
        Ok(_) => panic!("the reply was made"),
        Err(error) => error,
    };
    assert_eq!(error(&[], &[]), "rows have 1 to 4096 columns");
    let id = [column("id", ColumnType::Long)];
    let short = error(&id, &[vec![]]);
    assert_eq!(short, "a recorded row has 0 values");
    let wide = error(&id, &[vec![json!(1u64 << 40)]]);
    assert!(
        wide.starts_with("column id: 1099511627776 is not"),
        "{wide}"
    );
    // Two columns can have one name, because a row is a list.
    let twice = [
        column("id", ColumnType::Long),
        column("id", ColumnType::Long),
    ];
    assert!(Reply::rows(&twice, &[vec![json!(1), json!(2)]]).is_ok());
}

#[test]
fn the_greeting_offers_the_plugin_and_no_tls() {
    let greeting = greeting();
    assert_eq!(greeting[0], 10);
    assert!(greeting.starts_with(b"\x0a8.0.36\0"));
    assert!(greeting.ends_with(b"mysql_native_password\0"));
    assert_eq!(CAPABILITIES & CLIENT_SSL, 0);
    assert_ne!(CAPABILITIES & CLIENT_DEPRECATE_EOF, 0);
}
