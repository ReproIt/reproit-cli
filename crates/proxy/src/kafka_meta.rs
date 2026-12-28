//! The `ApiVersions` and `Metadata` messages. In record mode the proxy caps the versions that a
//! broker advertises to the ones it parses, and points every broker of a `Metadata` reply at
//! itself, so that the client never goes around it. In replay mode it synthesizes both.

use crate::ProxyError;
use crate::kafka_codec::{
    API_API_VERSIONS, API_FETCH, API_INIT_PRODUCER_ID, API_METADATA, API_PRODUCE, Put, reader,
    with_size,
};

/// The newest version of each API that the proxy parses.
pub const MAX_PRODUCE: i16 = 8;
pub const MAX_METADATA: i16 = 8;
pub const MAX_INIT_PRODUCER_ID: i16 = 1;
const MAX_API_VERSIONS: i16 = 4;

const UNSUPPORTED_VERSION: i16 = 35;
/// The value of "no authorized operations known".
const NO_OPERATIONS: i32 = i32::MIN;
const BROKER_ID: i32 = 1;
const PRODUCER_ID: i64 = 1000;

/// What replay offers: `(api key, min version, max version)`.
///
/// Replay refuses every `Fetch`, but it must offer one. librdkafka (and so Confluent.Kafka)
/// sends record batches only to a broker with `Produce` 3 or later and `Fetch` 4 or later
/// (`MSGVER2` in its `rd_kafka_feature_map`). Without `Fetch` it falls back to `Produce` 0.
const OFFERED_COUNT: u32 = 5;
const OFFERED: [(i16, i16, i16); OFFERED_COUNT as usize] = [
    (API_PRODUCE, 3, MAX_PRODUCE),
    (API_FETCH, 4, 4),
    (API_METADATA, 0, MAX_METADATA),
    (API_API_VERSIONS, 0, MAX_API_VERSIONS),
    (API_INIT_PRODUCER_ID, 0, MAX_INIT_PRODUCER_ID),
];

fn cap_for(api_key: i16) -> Option<i16> {
    match api_key {
        API_PRODUCE => Some(MAX_PRODUCE),
        API_METADATA => Some(MAX_METADATA),
        API_INIT_PRODUCER_ID => Some(MAX_INIT_PRODUCER_ID),
        _ => None,
    }
}

/// Lowers, in place, the newest version of Produce, Metadata, and `InitProducerId` in an
/// `ApiVersions` reply body (the bytes after the size prefix) to what the proxy parses. The
/// edit is fixed-width, so the size does not change. A reply that refuses the request version
/// (error 35) has the v0 layout, and clients such as franz-go take the versions from it.
///
/// # Errors
/// The body is not an `ApiVersions` reply of `version`.
pub fn cap_api_versions(body: &mut [u8], version: i16) -> Result<(), ProxyError> {
    let mut r = reader(body);
    r.be_i32()?; // correlation id
    let refused = r.be_i16()? == UNSUPPORTED_VERSION;
    let compact = !refused && version >= 3;
    let count = if compact {
        // A compact array stores its length plus one.
        usize::try_from(r.uvarint()?.saturating_sub(1)).map_err(|_| bad("array length"))?
    } else {
        r.count(6)?
    };
    if count > r.rest().len() / 6 {
        return Err(bad("array longer than the input"));
    }
    let mut edits = Vec::new();
    for _ in 0..count {
        let key = r.be_i16()?;
        r.be_i16()?; // min version
        let at = r.pos();
        if r.be_i16()? > cap_for(key).unwrap_or(i16::MAX) {
            edits.push((at, key));
        }
        if compact {
            r.skip_tagged_fields()?;
        }
    }
    for (at, key) in edits {
        let cap = cap_for(key).unwrap_or_default();
        body[at..at + 2].copy_from_slice(&cap.to_be_bytes());
    }
    Ok(())
}

fn bad(why: &'static str) -> ProxyError {
    ProxyError::Malformed(why)
}

/// Copies a `Metadata` reply body (v0 to v8) with every broker's host and port replaced, and
/// returns it as a frame. The rest of the body stays as it was.
///
/// # Errors
/// The body is not a `Metadata` reply of `version`.
pub fn rewrite_metadata(
    body: &[u8],
    version: i16,
    host: &str,
    port: i32,
) -> Result<Vec<u8>, ProxyError> {
    let mut r = reader(body);
    r.be_i32()?; // correlation id
    if version >= 3 {
        r.be_i32()?; // throttle time
    }
    let brokers = r.count(10)?;
    let mut out = body[..r.pos() - 4].to_vec();
    out.put_i32(i32::try_from(brokers).map_err(|_| bad("array length"))?);
    for _ in 0..brokers {
        out.extend_from_slice(r.take(4)?); // node id
        r.string()?;
        r.be_i32()?;
        out.put_string(host);
        out.put_i32(port);
        if version >= 1 {
            let start = r.pos();
            r.nullable_string()?;
            out.extend_from_slice(&body[start..r.pos()]);
        }
    }
    out.extend_from_slice(r.rest());
    Ok(with_size(&out))
}

/// A synthesized `ApiVersions` reply frame for a request of `version`. A version that replay
/// does not know gets what a broker sends: error 35 in the v0 layout, with the offered versions,
/// so the client retries with one of them (KIP-511).
#[must_use]
pub fn synth_api_versions(correlation_id: i32, version: i16) -> Vec<u8> {
    let mut out = Vec::new();
    out.put_i32(correlation_id);
    let (error, version) =
        if version > MAX_API_VERSIONS { (UNSUPPORTED_VERSION, 0) } else { (0, version) };
    out.put_i16(error);
    let compact = version >= 3;
    if compact {
        out.put_uvarint(OFFERED_COUNT + 1);
    } else {
        out.put_i32(i32::try_from(OFFERED_COUNT).unwrap_or_default());
    }
    for (key, min, max) in OFFERED {
        out.put_i16(key);
        out.put_i16(min);
        out.put_i16(max);
        if compact {
            out.put_uvarint(0);
        }
    }
    if version >= 1 {
        out.put_i32(0); // throttle time
    }
    if compact {
        out.put_uvarint(0);
    }
    with_size(&out)
}

/// The topics that a `Metadata` request names. `None` asks for all of them.
///
/// # Errors
/// The body is cut short or malformed.
pub fn parse_metadata_topics(body: &[u8], version: i16) -> Result<Option<Vec<String>>, ProxyError> {
    let mut r = reader(body);
    let Some(count) = r.nullable_count(2)? else { return Ok(None) };
    // Version 0 asks for all topics with an empty array.
    if version == 0 && count == 0 {
        return Ok(None);
    }
    let mut topics = Vec::with_capacity(count);
    for _ in 0..count {
        topics.push(r.name()?);
    }
    Ok(Some(topics))
}

/// A synthesized `Metadata` reply frame: one broker (the proxy) that leads one partition of
/// every topic.
///
/// # Panics
/// A topic name is over 32 KiB, which a parsed request cannot hold.
#[must_use]
pub fn synth_metadata(
    correlation_id: i32,
    version: i16,
    topics: &[String],
    (host, port): (&str, i32),
) -> Vec<u8> {
    let mut out = Vec::new();
    out.put_i32(correlation_id);
    if version >= 3 {
        out.put_i32(0); // throttle time
    }
    out.put_i32(1);
    out.put_i32(BROKER_ID);
    out.put_string(host);
    out.put_i32(port);
    if version >= 1 {
        out.put_null_string(); // rack
    }
    if version >= 2 {
        out.put_string("reproit");
    }
    if version >= 1 {
        out.put_i32(BROKER_ID); // controller
    }
    out.put_i32(i32::try_from(topics.len()).expect("a request holds fewer topics than i32"));
    for topic in topics {
        topic_entry(&mut out, version, topic);
    }
    if version >= 8 {
        out.put_i32(NO_OPERATIONS);
    }
    with_size(&out)
}

fn topic_entry(out: &mut Vec<u8>, version: i16, topic: &str) {
    out.put_i16(0);
    out.put_string(topic);
    if version >= 1 {
        out.push(0); // is internal
    }
    out.put_i32(1);
    out.put_i16(0);
    out.put_i32(0); // partition index
    out.put_i32(BROKER_ID);
    if version >= 7 {
        out.put_i32(0); // leader epoch
    }
    for _ in 0..2 {
        // The replicas, then the in-sync replicas: the one broker.
        out.put_i32(1);
        out.put_i32(BROKER_ID);
    }
    if version >= 5 {
        out.put_i32(0); // offline replicas
    }
    if version >= 8 {
        out.put_i32(NO_OPERATIONS);
    }
}

/// A synthesized `InitProducerId` reply frame. Replay hands out one producer ID.
#[must_use]
pub fn synth_init_producer_id(correlation_id: i32) -> Vec<u8> {
    let mut out = Vec::new();
    out.put_i32(correlation_id);
    out.put_i32(0); // throttle time
    out.put_i16(0);
    out.put_i64(PRODUCER_ID);
    out.put_i16(0); // epoch
    with_size(&out)
}
