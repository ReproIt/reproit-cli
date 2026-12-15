//! BSON on top of the raw documents of the `bson` crate, which check every length and give an
//! error, not a panic, on bad input. The proxy only removes top-level fields and zeros
//! `ObjectId` values, so it never decodes values it does not need.

use bson::oid::ObjectId;
use bson::raw::{RawArrayBuf, RawBsonRef, RawDocument, RawDocumentBuf};

use crate::ProxyError;

/// The nesting limit for documents and arrays. MongoDB refuses documents nested deeper than 100.
pub const MAX_BSON_DEPTH: usize = 100;

pub(crate) fn bad(_: impl std::fmt::Display) -> ProxyError {
    ProxyError::Malformed("bson")
}

/// `bytes` as one document.
///
/// # Errors
/// The length field is not the length of `bytes`, or the terminator is missing.
pub fn raw(bytes: &[u8]) -> Result<&RawDocument, ProxyError> {
    RawDocument::from_bytes(bytes).map_err(bad)
}

/// `doc` without the top-level fields named in `names`.
///
/// # Errors
/// An element of `doc` is not valid.
pub fn without(doc: &RawDocument, names: &[&str]) -> Result<RawDocumentBuf, ProxyError> {
    let mut out = RawDocumentBuf::new();
    for element in doc {
        let (name, value) = element.map_err(bad)?;
        if !names.contains(&name.as_str()) {
            out.append(name, value);
        }
    }
    Ok(out)
}

/// `doc` with every `ObjectId` set to zeros, at every depth. Drivers make `_id` values from the
/// clock and random bytes, so they differ in every run.
///
/// # Errors
/// An element is not valid, or `doc` is nested deeper than `MAX_BSON_DEPTH`.
pub fn mask_object_ids(doc: &RawDocument, depth: usize) -> Result<RawDocumentBuf, ProxyError> {
    if depth > MAX_BSON_DEPTH {
        return Err(ProxyError::Unsupported("bson nested too deep"));
    }
    let mut out = RawDocumentBuf::new();
    for element in doc {
        match element.map_err(bad)? {
            (name, RawBsonRef::ObjectId(_)) => out.append(name, ObjectId::from_bytes([0; 12])),
            (name, RawBsonRef::Document(inner)) => {
                out.append(name, mask_object_ids(inner, depth + 1)?);
            }
            (name, RawBsonRef::Array(items)) => {
                let mut array = RawArrayBuf::new();
                for item in &mask_object_ids(raw(items.as_bytes())?, depth + 1)? {
                    array.push(item.map_err(bad)?.1);
                }
                out.append(name, array);
            }
            (name, value) => out.append(name, value),
        }
    }
    Ok(out)
}
