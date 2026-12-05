use serde_json::json;

use super::*;

#[test]
fn recorded_columns_parse_with_defaults_and_serialize_back() {
    let recorded = json!([
        {"name": "id", "type": 8, "flags": 32},
        {"name": "body", "type": 0xfc, "flags": 144, "charset": 63, "decimals": 0,
            "max_length": 65_535},
    ]);
    let columns = Column::parse_all(&recorded).unwrap();
    assert_eq!(columns[0].column_type, ColumnType::LongLong);
    assert_eq!((columns[0].charset, columns[0].max_length), (None, 0));
    assert!(columns[1].is_binary());
    assert_eq!(Column::parse_all(&json!(columns)), Ok(columns));
    assert_eq!(json!(ColumnType::Geometry), json!(255));
}

#[test]
fn bad_recorded_columns_fail_with_the_reason() {
    let column = |extra: Value| {
        let mut item = json!({"name": "a", "type": 3, "flags": 0});
        item.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        Column::parse_all(&json!([item])).unwrap_err()
    };
    let newdate = column(json!({"type": 0x0e}));
    assert!(
        newdate.contains("column type 0x0e is not supported"),
        "{newdate}"
    );
    let unknown = column(json!({"collation": 8}));
    assert!(unknown.contains("unknown field `collation`"), "{unknown}");
    let flags = column(json!({"flags": 70_000}));
    assert!(flags.starts_with("the recorded columns: 0: "), "{flags}");
    let long = column(json!({"name": "x".repeat(MAX_NAME_BYTES + 1)}));
    assert!(long.contains("the name of column 0 is too long"), "{long}");
    let missing = Column::parse_all(&json!([{"name": "a", "type": 3}])).unwrap_err();
    assert!(missing.contains("missing field `flags`"), "{missing}");
    let object = Column::parse_all(&json!({"name": "a"})).unwrap_err();
    assert!(object.contains("not an array"), "{object}");
    let many = vec![json!({"name": "a", "type": 3, "flags": 0}); MAX_COLUMNS + 1];
    let many = Column::parse_all(&json!(many)).unwrap_err();
    assert!(many.contains("more than 4096 columns"), "{many}");
}

#[test]
fn a_type_is_found_by_its_variant_name() {
    assert_eq!(
        ColumnType::from_name("LongLong"),
        Some(ColumnType::LongLong)
    );
    assert_eq!(
        ColumnType::from_name("NewDecimal"),
        Some(ColumnType::NewDecimal)
    );
    assert_eq!(ColumnType::from_name("longlong"), None);
    assert_eq!(ColumnType::from_name("NewDate"), None);
}
