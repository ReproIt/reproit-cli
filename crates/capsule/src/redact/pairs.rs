//! `name=value` pairs joined by `&`, as in a query or a form body, and the body kinds by content
//! type.

use super::is_blocked_field;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BodyKind {
    /// gRPC and protobuf: length prefixed bytes that a rewrite would break. Kept exact.
    Opaque,
    Form,
    Other,
}

pub(super) fn body_kind(headers: &[(String, String)]) -> BodyKind {
    let found = headers.iter().find(|(name, _)| name.eq_ignore_ascii_case("content-type"));
    let value = found.map_or("", |(_, v)| v);
    let mime = value.split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
    match mime.as_str() {
        "application/x-www-form-urlencoded" => BodyKind::Form,
        "application/protobuf" | "application/x-protobuf" | "application/vnd.google.protobuf" => {
            BodyKind::Opaque
        }
        m if m.starts_with("application/grpc") || m.ends_with("+proto") => BodyKind::Opaque,
        _ => BodyKind::Other,
    }
}

/// `pairs` with the value of each blocked name rewritten by `with`. Names match percent decoded.
/// Every other byte stays.
pub(super) fn mask_pairs(
    fields: &[String],
    pairs: &str,
    mut with: impl FnMut(&str) -> String,
) -> String {
    let pair = |pair: &str| match pair.split_once('=') {
        Some((name, value))
            if !value.is_empty() && is_blocked_field(fields, &percent_decode(name)) =>
        {
            format!("{name}={}", with(value))
        }
        _ => pair.to_owned(),
    };
    pairs.split('&').map(pair).collect::<Vec<_>>().join("&")
}

/// Form decoding: `+` is a space, and a `%` with no two hex digits stays.
pub(super) fn percent_decode(text: &str) -> String {
    let hex = |byte: u8| (byte as char).to_digit(16);
    let bytes = text.as_bytes();
    let (mut out, mut at) = (Vec::with_capacity(bytes.len()), 0);
    while let Some(&byte) = bytes.get(at) {
        let pair = bytes.get(at + 1..at + 3).filter(|_| byte == b'%');
        if let Some((high, low)) = pair.and_then(|p| Some((hex(p[0])?, hex(p[1])?))) {
            out.push(u8::try_from(high * 16 + low).unwrap_or(byte));
            at += 3;
        } else {
            out.push(if byte == b'+' { b' ' } else { byte });
            at += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}
