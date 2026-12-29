//! Edits of JSON text in place.

use reproit_capsule::wire::json::{Scalar, edit_scalars, edit_values, requote};

#[test]
fn a_changed_string_keeps_the_escapes_of_its_writer() {
    let cases = [
        (r#""ma\u00f1ana KEY""#, "mañana tok", r#""ma\u00f1ana tok""#),
        (r#""mañana KEY""#, "mañana tok", r#""mañana tok""#),
        (r#""\u0027a\/b\ud83d\ude00 KEY""#, "'a/b😀 tok", r#""\u0027a\/b\ud83d\ude00 tok""#),
        (r#""\u0022q\u005C KEY""#, "\"q\\ tok", r#""\u0022q\u005C tok""#),
        (r#""a\nb KEY""#, "a\nb\ttok\"", r#""a\nb\ttok\"""#),
        ("12", "tok", r#""tok""#),
    ];
    for (raw, changed, want) in cases {
        assert_eq!(requote(raw, changed), want, "{raw}");
    }
}

#[test]
fn only_the_edited_value_changes() {
    let text = " {\"z\" : 1.50,\t\"a\":[ \"x\", {\"b\":-2e+3} ],\"\\u0061\":true , \"k\": \"x\"}\n";
    let same = edit_scalars(text, |_, _| None);
    assert_eq!(same.as_deref(), Some(text));
    let mut seen = Vec::new();
    let edited = edit_scalars(text, |name, scalar| match scalar {
        Scalar::Text(value) => {
            seen.push((name.map(str::to_owned), value.to_owned()));
            (value == "x" && name == Some("k")).then(|| "y".to_owned())
        }
        Scalar::Number(value) => (value == "-2e+3").then(|| "n".to_owned()),
    });
    let want = text.replace("-2e+3", "\"n\"").replace(": \"x\"", ": \"y\"");
    assert_eq!(edited, Some(want));
    assert!(seen.contains(&(None, "x".to_owned())), "a list has no name: {seen:?}");
}

#[test]
fn a_whole_value_goes_with_all_that_it_holds() {
    let text = r#"{"b": {"x": ["}", 1]}, "c": null, "d": [ ] }"#;
    let edited = edit_values(text, |place, _| (place.field() == Some("b")).then(|| "0".to_owned()));
    assert_eq!(edited.as_deref(), Some(r#"{"b": 0, "c": null, "d": [ ] }"#));
    assert_eq!(edit_values("\"text\"", |_, _| None), None);
    assert_eq!(edit_values("{\"a\":", |_, _| None), None);
}

#[test]
fn a_place_knows_the_names_around_it() {
    let text = r#"{"a": {"b": [1, {"c": 2}], "d": 3}, "e": [[4]], "f": 5}"#;
    let mut seen = Vec::new();
    edit_values(text, |place, raw| {
        if raw.first().is_ascii_digit() {
            seen.push(format!("{}={}{}", place.names.join("."), raw.text(), place.in_list));
        }
        None
    });
    assert_eq!(seen, ["a.b=1true", "a.b.c=2false", "a.d=3false", "e=4true", "f=5false"]);
}
