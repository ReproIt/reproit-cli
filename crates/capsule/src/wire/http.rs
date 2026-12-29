//! Headers, content types, and `name=value` pairs of HTTP messages.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyKind {
    /// gRPC and protobuf: length prefixed bytes that a rewrite would break. Kept exact.
    Opaque,
    Form,
    Other,
}

#[must_use]
pub fn header<'a>(headers: &'a [(String, String)], wanted: &str) -> Option<&'a str> {
    let found = headers.iter().find(|(name, _)| name.eq_ignore_ascii_case(wanted));
    found.map(|(_, value)| value.as_str())
}

/// The content type in lower case, without its parameters.
#[must_use]
pub fn mime(headers: &[(String, String)]) -> String {
    let value = header(headers, "content-type").unwrap_or_default();
    value.split(';').next().unwrap_or_default().trim().to_ascii_lowercase()
}

#[must_use]
pub fn body_kind(headers: &[(String, String)]) -> BodyKind {
    match mime(headers).as_str() {
        "application/x-www-form-urlencoded" => BodyKind::Form,
        "application/protobuf" | "application/x-protobuf" | "application/vnd.google.protobuf" => {
            BodyKind::Opaque
        }
        m if m.starts_with("application/grpc") || m.ends_with("+proto") => BodyKind::Opaque,
        _ => BodyKind::Other,
    }
}

/// The path and the query of an absolute URL.
#[must_use]
pub fn path_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.find(['/', '?']).map_or("/", |at| &rest[at..])
}

/// Runs `edit` on the raw name and the raw value of each pair in a query or a form body, and joins
/// the results. A part with no `=` has no value.
pub fn edit_pairs(pairs: &str, mut edit: impl FnMut(&str, Option<&str>) -> String) -> String {
    let edited = pairs.split('&').map(|pair| match pair.split_once('=') {
        Some((name, value)) => edit(name, Some(value)),
        None => edit(pair, None),
    });
    edited.collect::<Vec<_>>().join("&")
}

/// The text of one part of a URL or a form. A `+` is a space in a query and a form only, and a `%`
/// with no two hex digits stays.
#[must_use]
pub fn percent_decode(text: &str, plus_is_space: bool) -> String {
    let bytes = text.as_bytes();
    let (mut out, mut at) = (Vec::with_capacity(bytes.len()), 0);
    while let Some(&byte) = bytes.get(at) {
        if let Some(escaped) = escaped_byte(&bytes[at..]) {
            out.push(escaped);
            at += 3;
        } else {
            out.push(if byte == b'+' && plus_is_space { b' ' } else { byte });
            at += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The byte of the `%XX` at the start of `bytes`.
#[must_use]
pub fn escaped_byte(bytes: &[u8]) -> Option<u8> {
    let [b'%', high, low, ..] = *bytes else { return None };
    let digit = |byte: u8| char::from(byte).to_digit(16);
    u8::try_from(digit(high)? * 16 + digit(low)?).ok()
}
