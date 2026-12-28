//! Edits of the strings and numbers in a BSON document. Each length on the way to an edited value is
//! computed again. A document that is not valid stays as it is.

use super::json::Scalar;

/// MongoDB refuses documents nested deeper than this.
const MAX_DEPTH: usize = 100;

/// The bytes after the name of an element, by its type, for the types of a fixed size.
fn fixed_len(kind: u8) -> Option<usize> {
    Some(match kind {
        0x06 | 0x0A | 0x7F | 0xFF => 0,
        0x08 => 1,
        0x07 => 12,
        0x09 | 0x11 => 8,
        0x13 => 16,
        _ => return None,
    })
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(len)?;
        self.0 = rest;
        Some(head)
    }

    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }

    fn cstring(&mut self) -> Option<&'a [u8]> {
        let end = self.0.iter().position(|byte| *byte == 0)?;
        let text = self.take(end)?;
        self.take(1)?;
        Some(text)
    }

    /// The bytes of a string with a length prefix, without its end byte.
    fn string(&mut self) -> Option<&'a [u8]> {
        let len = usize::try_from(i32::from_le_bytes(self.array()?)).ok()?;
        let (end, text) = self.take(len)?.split_last()?;
        (*end == 0).then_some(text)
    }

    /// The bytes of a document that start with its own length.
    fn document(&mut self) -> Option<&'a [u8]> {
        let len = i32::from_le_bytes(*self.0.first_chunk()?);
        self.take(usize::try_from(len).ok()?)
    }
}

/// Runs `edit` on each string and number of the document in `bytes`, with the name of its field. An
/// item of an array has the name of the array. `Some` replaces the value with a string.
pub(super) fn edit_bson(
    bytes: &[u8],
    edit: &mut impl FnMut(&str, Scalar) -> Option<String>,
) -> Option<Vec<u8>> {
    document(bytes, None, 0, edit)
}

fn document(
    bytes: &[u8],
    list: Option<&str>,
    depth: usize,
    edit: &mut impl FnMut(&str, Scalar) -> Option<String>,
) -> Option<Vec<u8>> {
    let len = usize::try_from(i32::from_le_bytes(*bytes.first_chunk()?)).ok()?;
    let (end, body) = bytes.get(4..)?.split_last()?;
    if depth > MAX_DEPTH || len != bytes.len() || *end != 0 {
        return None;
    }
    let (mut from, mut out) = (Reader(body), vec![0; 4]);
    while let Some((&kind, rest)) = from.0.split_first() {
        from.0 = rest;
        let raw_name = from.cstring()?;
        let own = std::str::from_utf8(raw_name).ok()?;
        let name = list.unwrap_or(own);
        let before = from.0;
        let (changed, value) = match kind {
            0x02 => (edit(name, Scalar::Text(std::str::from_utf8(from.string()?).ok()?)), None),
            0x01 | 0x10 | 0x12 => (edit(name, Scalar::Number(&number(kind, &mut from)?)), None),
            0x03 | 0x04 => {
                let list = (kind == 0x04).then_some(name);
                (None, Some(document(from.document()?, list, depth + 1, edit)?))
            }
            _ => {
                skip(kind, &mut from)?;
                (None, None)
            }
        };
        out.push(if changed.is_some() { 0x02 } else { kind });
        out.extend_from_slice(raw_name);
        out.push(0);
        if let Some(text) = changed {
            out.extend(i32::try_from(text.len() + 1).ok()?.to_le_bytes());
            out.extend_from_slice(text.as_bytes());
            out.push(0);
        } else {
            let same = &before[..before.len() - from.0.len()];
            out.extend_from_slice(value.as_deref().unwrap_or(same));
        }
    }
    out.push(0);
    let len = i32::try_from(out.len()).ok()?;
    out[..4].copy_from_slice(&len.to_le_bytes());
    Some(out)
}

fn number(kind: u8, from: &mut Reader) -> Option<String> {
    Some(match kind {
        0x01 => f64::from_le_bytes(from.array()?).to_string(),
        0x10 => i32::from_le_bytes(from.array()?).to_string(),
        _ => i64::from_le_bytes(from.array()?).to_string(),
    })
}

fn skip(kind: u8, from: &mut Reader) -> Option<()> {
    match kind {
        0x05 => {
            let len = usize::try_from(i32::from_le_bytes(from.array()?)).ok()?;
            from.take(len.checked_add(1)?)?;
        }
        0x0B => {
            from.cstring()?;
            from.cstring()?;
        }
        0x0C => {
            from.string()?;
            from.take(12)?;
        }
        0x0D | 0x0E => drop(from.string()?),
        0x0F => drop(from.document()?),
        _ => drop(from.take(fixed_len(kind)?)?),
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::{Scalar, edit_bson};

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
}
