//! Postgres, `MySQL`, and Redis replies: a value that does not change keeps its bytes, and cut or
//! damaged bytes are refused without a panic.

use reproit_capsule::wire::{mysql, pg, resp};
use serde_json::json;

fn pg_message(tag: u8, body: &[u8]) -> Vec<u8> {
    let len = u32::try_from(body.len() + 4).unwrap().to_be_bytes();
    [&[tag], &len[..], body].concat()
}

fn pg_columns(columns: &[(&str, u32, u16)]) -> Vec<u8> {
    let mut body = u16::try_from(columns.len()).unwrap().to_be_bytes().to_vec();
    for (name, oid, format) in columns {
        body.extend([name.as_bytes(), &[0; 7], &oid.to_be_bytes(), &[0; 6]].concat());
        body.extend(format.to_be_bytes());
    }
    pg_message(b'T', &body)
}

fn pg_row(cells: &[Option<&[u8]>]) -> Vec<u8> {
    let mut body = u16::try_from(cells.len()).unwrap().to_be_bytes().to_vec();
    for cell in cells {
        let len = cell.map_or(-1, |cell| i32::try_from(cell.len()).unwrap());
        body.extend([&len.to_be_bytes()[..], cell.unwrap_or_default()].concat());
    }
    pg_message(b'D', &body)
}

fn damaged(wire: &[u8], mut read: impl FnMut(&[u8])) {
    for len in 0..wire.len() {
        read(&wire[..len]);
    }
    for at in 0..wire.len() {
        for byte in [0, 1, 0x7F, 0xFB, 0xFF] {
            let mut bad = wire.to_vec();
            bad[at] = byte;
            read(&bad);
        }
    }
}

#[test]
fn postgres_rows_belong_to_their_statement() {
    let wire = [
        pg_columns(&[("id", 23, 1), ("name", 25, 0)]),
        pg_row(&[Some(&[0, 0, 0, 7]), Some(b"ann")]),
        pg_message(b's', b""),
        pg_row(&[Some(&[0, 0, 0, 8]), None]),
        pg_message(b'C', b"SELECT 1\0"),
        pg_row(&[Some(b"x")]),
        pg_message(b'C', b"SELECT 1\0"),
        pg_message(b'C', b"SET\0"),
    ]
    .concat();
    let reply = pg::read(&wire, None).unwrap().decoded().unwrap();
    let rows: Vec<_> = reply.results.iter().map(|set| json!(set.rows)).collect();
    assert_eq!(rows, [json!([[7, "ann"]]), json!([[8, null]]), json!([["x"]]), json!([])]);
    let names = |at: usize| reply.results[at].columns.as_ref().map(|c| c[0].name.clone());
    assert_eq!(
        [names(0), names(1), names(2), names(3)].map(Option::unwrap_or_default),
        ["id", "id", "column1", ""]
    );
    assert!(reply.unnamed);
    damaged(&wire, |bad| drop(pg::read(bad, None).and_then(pg::Reply::decoded)));
}

/// Each binary cell that a writer reads as text and writes again has the same bytes.
#[test]
fn a_postgres_cell_survives_its_text_form() {
    let uuid: Vec<u8> = (0..16).collect();
    let cells: [(u32, &[u8]); 9] = [
        (20, &[0, 0, 0, 0, 0, 0, 1, 0]),
        (21, &[0xFF, 0xFE]),
        (23, &[0, 0, 1, 0]),
        (26, &[0, 0, 1, 0]),
        (700, &1.5_f32.to_be_bytes()),
        (701, &2.25_f64.to_be_bytes()),
        (2950, &uuid),
        (3802, b"\x01{\"a\": 1}"),
        (25, "ä text".as_bytes()),
    ];
    for (oid, cell) in cells {
        let field = pg::Field { name: String::new(), oid, binary: Some(true) };
        let text = field.text(cell).unwrap();
        assert_eq!(field.cell(&text).as_deref(), Some(cell), "{oid}: {text}");
    }
}

#[test]
fn the_items_of_a_postgres_array_change_in_both_formats() {
    let mut upper = |_: &pg::Field, item: &[u8]| Some(item.to_ascii_uppercase());
    let field = |oid, binary| pg::Field { name: String::new(), oid, binary: Some(binary) };
    let text = r#"{a,"b \"c\\",NULL,{d}}"#;
    let edited = field(1009, false).edit_items(text.as_bytes(), &mut upper);
    assert_eq!(edited.as_deref(), Some(&br#"{A,"B \"C\\",NULL,{D}}"#[..]));
    let array = |items: &[&[u8]]| {
        let mut out = [1_i32, 0, 25, 2, 1].map(i32::to_be_bytes).concat();
        for item in items {
            out.extend(i32::try_from(item.len()).unwrap().to_be_bytes());
            out.extend(*item);
        }
        out.extend((-1_i32).to_be_bytes());
        out
    };
    let edited = field(1009, true).edit_items(&array(&[b"ab"]), &mut upper);
    assert_eq!(edited, Some(array(&[b"AB"])));
    assert_eq!(field(25, false).edit_items(b"{a}", &mut upper), None);
    assert_eq!(field(1009, false).edit_items(b"{\"a", &mut upper), None);
    damaged(&array(&[b"ab"]), |bad| drop(field(1009, true).edit_items(bad, &mut upper)));
}

fn mysql_packets(payloads: &[Vec<u8>]) -> Vec<u8> {
    let packet = |(seq, payload): (usize, &Vec<u8>)| {
        let len = u32::try_from(payload.len()).unwrap().to_le_bytes();
        [&len[..3], &[u8::try_from(seq + 1).unwrap()], payload].concat()
    };
    payloads.iter().enumerate().flat_map(packet).collect()
}

fn mysql_column(name: &str, kind: u8) -> Vec<u8> {
    let mut out = Vec::new();
    for part in ["def", "db", "t", "t", name, name] {
        out.push(u8::try_from(part.len()).unwrap());
        out.extend(part.as_bytes());
    }
    [&out[..], &[0x0C, 0x21, 0, 0, 0, 0, 0, kind, 0, 0, 0, 0, 0]].concat()
}

#[test]
fn a_mysql_row_keeps_its_bytes_in_both_protocols() {
    let columns = [mysql_column("id", 0x03), mysql_column("at", 0x0A), mysql_column("name", 0xFD)];
    let eof = vec![0xFE, 0, 0, 2, 0];
    let long = [&[0xFC, 0x2C, 0x01][..], &[b'x'; 300]].concat();
    let text = [&b"\x02-7"[..], b"\x0A2026-01-05", &long].concat();
    let nulls = b"\xFB\xFB\x00".to_vec();
    let binary = [&[0, 0, 0xF9, 0xFF, 0xFF, 0xFF, 4, 0xEA, 7, 1, 5][..], &long].concat();
    let binary_nulls = vec![0, 0b1_1100];
    for rows in [[text, nulls], [binary, binary_nulls]] {
        let payloads = [
            &[vec![3]],
            &columns[..],
            std::slice::from_ref(&eof),
            &rows,
            std::slice::from_ref(&eof),
        ]
        .concat();
        let wire = mysql_packets(&payloads);
        let parts = mysql::read(&wire).unwrap();
        let mysql::Part::Table(table) = &parts[0] else { panic!("rows") };
        for (row, (_, cells)) in rows.iter().zip(&table.rows) {
            assert_eq!(&table.row(cells), row);
        }
        for (field, cell) in table.fields.iter().zip(&table.rows[0].1).take(1) {
            let cell = cell.as_deref().unwrap();
            assert_eq!(field.text(table.binary, cell), "-7");
            assert_eq!(field.cell(table.binary, "-7").as_deref(), Some(cell));
        }
        let decoded = mysql::decode(&wire).unwrap();
        let first = json!(decoded.results[0].rows[0]);
        assert_eq!(first, json!([-7, "2026-01-05", "x".repeat(300)]));
        damaged(&wire[..80.min(wire.len())], |bad| {
            drop(mysql::decode(bad));
        });
    }
}

#[test]
fn a_redis_reply_keeps_its_bytes() {
    let wire = b"|1\r\n+ttl\r\n:3\r\n%1\r\n$1\r\na\r\n*3\r\n:1\r\n$-1\r\n_\r\n!5\r\nERR x\r\n#t\r\n,1.5\r\n";
    let values = resp::read(wire).unwrap();
    let mut out = Vec::new();
    for value in &values {
        value.write(&mut out);
    }
    assert_eq!(out, wire);
    let deep = |depth| [b"*1\r\n".repeat(depth), b":1\r\n".to_vec()].concat();
    assert!(resp::read(&deep(64)).is_some() && resp::read(&deep(65)).is_none());
    let inside = b"*1\r\n|1\r\n+a\r\n:1\r\n:2\r\n";
    assert_eq!(resp::read(inside).unwrap().len(), 1);
    assert!(resp::read(b"*99999999999\r\n:1\r\n").is_none());
    damaged(wire, |bad| drop(resp::read(bad)));
}
