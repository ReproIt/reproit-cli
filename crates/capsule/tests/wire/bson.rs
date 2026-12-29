//! Edits of BSON documents in place.

use reproit_capsule::wire::bson::edit_bson;
use reproit_capsule::wire::json::Scalar;

fn element(kind: u8, name: &str, value: &[u8]) -> Vec<u8> {
    [&[kind], name.as_bytes(), &[0], value].concat()
}

fn doc(elements: &[Vec<u8>]) -> Vec<u8> {
    let body = elements.concat();
    let len = i32::try_from(body.len() + 5).unwrap().to_le_bytes();
    [&len[..], &body, &[0]].concat()
}

fn string(text: &str) -> Vec<u8> {
    let len = i32::try_from(text.len() + 1).unwrap().to_le_bytes();
    [&len[..], text.as_bytes(), &[0]].concat()
}

/// One element of each type around the edited ones.
fn sample(text: &[u8], kind: u8) -> Vec<u8> {
    let scope = {
        let inner = [string("f()"), doc(&[])].concat();
        [&i32::try_from(inner.len() + 4).unwrap().to_le_bytes()[..], &inner].concat()
    };
    let items = doc(&[element(kind, "0", text), element(0x10, "1", &7_i32.to_le_bytes())]);
    doc(&[
        element(0x02, "find", &string("a")),
        element(0x03, "f", &doc(&[element(0x04, "in", &items)])),
        element(0x05, "b", &[2, 0, 0, 0, 0, 9, 9]),
        element(0x07, "o", &[1; 12]),
        element(0x08, "t", &[1]),
        element(0x09, "d", &[2; 8]),
        element(0x0A, "n", &[]),
        element(0x0B, "r", b"a\0i\0"),
        element(0x0D, "j", &string("x")),
        element(0x0F, "c", &scope),
        element(0x13, "e", &[3; 16]),
        element(0x01, "g", &1.5_f64.to_le_bytes()),
        element(0x12, "l", &9_i64.to_le_bytes()),
    ])
}

#[test]
fn an_edited_string_and_number_get_new_lengths() {
    let long = sample(&string("a long secret value"), 0x02);
    assert_eq!(edit_bson(&long, &mut |_, _| None).as_ref(), Some(&long));
    let edited = edit_bson(&long, &mut |name, scalar| {
        matches!(scalar, Scalar::Text(text) if name == "in" && text.starts_with("a long"))
            .then(|| "tok".to_owned())
    });
    assert_eq!(edited, Some(sample(&string("tok"), 0x02)));
    let number = sample(&123_456_i32.to_le_bytes(), 0x10);
    let edited = edit_bson(&number, &mut |_, scalar| {
        matches!(scalar, Scalar::Number("123456")).then(|| "tok".to_owned())
    });
    assert_eq!(edited, Some(sample(&string("tok"), 0x02)));
}

#[test]
fn a_cut_or_deep_document_is_refused_and_never_panics() {
    let whole = sample(&string("a"), 0x02);
    for len in 0..whole.len() {
        assert_eq!(edit_bson(&whole[..len], &mut |_, _| None), None, "{len}");
    }
    for at in 0..whole.len() {
        for byte in [0, 0x7F, 0xFF] {
            let mut bad = whole.clone();
            bad[at] = byte;
            let _ = edit_bson(&bad, &mut |_, _| Some(String::new()));
        }
    }
    let nested = |depth| (0..depth).fold(doc(&[]), |inner, _| doc(&[element(3, "a", &inner)]));
    assert!(edit_bson(&nested(100), &mut |_, _| None).is_some());
    assert!(edit_bson(&nested(101), &mut |_, _| None).is_none());
}
