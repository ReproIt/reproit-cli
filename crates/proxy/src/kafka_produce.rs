//! Produce v3 to v8: the request (what the app publishes) and the reply (what replay sends
//! back, in the layout of the version that the app asks for now).

use reproit_record::{KafkaRecord, OpId};

use crate::ProxyError;
use crate::kafka_codec::{Put, parse_records, reader, with_size};

pub const MIN_PRODUCE: i16 = 3;
pub use crate::kafka_meta::MAX_PRODUCE;

/// Error 2 of the Kafka protocol, `CORRUPT_MESSAGE`. Replay uses it to refuse a publish.
pub const CORRUPT_MESSAGE: i16 = 2;

#[derive(Debug, PartialEq, Eq)]
pub struct ProduceRequest {
    pub acks: i16,
    /// Each topic with its partition indexes, in request order. The reply repeats the layout.
    pub topics: Vec<(String, Vec<i32>)>,
    pub records: Vec<KafkaRecord>,
}

/// Reads a Produce request body (the bytes after the request header).
///
/// # Errors
/// `Malformed` for bytes that are not a Produce request and `Unsupported` for records that the
/// proxy does not read (compressed, or not magic 2).
pub fn parse_produce(body: &[u8]) -> Result<ProduceRequest, ProxyError> {
    let mut r = reader(body);
    r.nullable_string()?; // transactional ID
    let acks = r.be_i16()?;
    r.be_i32()?; // timeout
    let mut topics = Vec::new();
    let mut records = Vec::new();
    for _ in 0..r.count(6)? {
        let name = r.name()?;
        let mut partitions = Vec::new();
        for _ in 0..r.count(8)? {
            let index = r.be_i32()?;
            partitions.push(index);
            if let Some(blob) = r.nullable_bytes()? {
                parse_records(blob, &name, index, &mut records)?;
            }
        }
        topics.push((name, partitions));
    }
    if !r.rest().is_empty() {
        return Err(ProxyError::Malformed("bytes after the topics"));
    }
    Ok(ProduceRequest { acks, topics, records })
}

/// What the headers of one record say about its operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecordTag {
    /// No header holds an op ID.
    Untagged,
    /// Every header that holds an op ID holds this one.
    Op(OpId),
    /// The headers name two or more operations, so the record can belong to each of them.
    Conflict(Vec<OpId>),
}

/// The op IDs that the app put in the headers of `record`.
#[must_use]
pub fn record_tag(record: &KafkaRecord) -> RecordTag {
    let mut ops: Vec<OpId> = Vec::new();
    for header in &record.headers {
        if let Some(op) = crate::header_op(std::iter::once(header))
            && !ops.contains(&op)
        {
            ops.push(op);
        }
    }
    match ops.len() {
        0 => RecordTag::Untagged,
        1 => ops.pop().map_or(RecordTag::Untagged, RecordTag::Op),
        _ => RecordTag::Conflict(ops),
    }
}

/// The outcome of one partition: its error code and base offset.
pub type PartitionResult = (i16, i64);

/// The result of one partition with its place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartitionReply {
    pub topic: String,
    pub partition: i32,
    pub result: PartitionResult,
}

/// Reads the partition results of a Produce reply body (the bytes after the size prefix) of
/// `version`, in reply order.
///
/// # Errors
/// The body is not a Produce reply of `version`.
pub fn parse_produce_response(
    body: &[u8],
    version: i16,
) -> Result<Vec<PartitionResult>, ProxyError> {
    Ok(parse_produce_partitions(body, version)?.into_iter().map(|reply| reply.result).collect())
}

/// As `parse_produce_response`, with the topic and index of each partition.
///
/// # Errors
/// The body is not a Produce reply of `version`.
pub fn parse_produce_partitions(
    body: &[u8],
    version: i16,
) -> Result<Vec<PartitionReply>, ProxyError> {
    let mut r = reader(body);
    r.be_i32()?; // correlation id
    let mut replies = Vec::new();
    for _ in 0..r.count(6)? {
        let topic = r.name()?;
        for _ in 0..r.count(14)? {
            let partition = r.be_i32()?;
            let error = r.be_i16()?;
            let offset = r.be_i64()?;
            if version >= 2 {
                r.be_i64()?; // log append time
            }
            if version >= 5 {
                r.be_i64()?; // log start offset
            }
            if version >= 8 {
                for _ in 0..r.count(4)? {
                    r.be_i32()?; // batch index
                    r.nullable_string()?;
                }
                r.nullable_string()?; // error message
            }
            replies.push(PartitionReply {
                topic: topic.clone(),
                partition,
                result: (error, offset),
            });
        }
    }
    Ok(replies)
}

/// A Produce reply frame of `version` for the request layout `topics`. The partition at flat
/// position `n` gets `results[n]`, or `fallback` past the end.
///
/// # Panics
/// A count or name is over what the request had, which a parsed request cannot do.
#[must_use]
pub fn encode_produce_response(
    correlation_id: i32,
    version: i16,
    topics: &[(String, Vec<i32>)],
    results: &[PartitionResult],
    fallback: PartitionResult,
) -> Vec<u8> {
    let mut out = Vec::new();
    out.put_i32(correlation_id);
    out.put_i32(i32::try_from(topics.len()).expect("a request holds fewer topics than i32"));
    let mut flat = 0;
    for (name, partitions) in topics {
        out.put_string(name);
        out.put_i32(i32::try_from(partitions.len()).expect("fewer partitions than i32"));
        for index in partitions {
            let (error, offset) = results.get(flat).copied().unwrap_or(fallback);
            flat += 1;
            out.put_i32(*index);
            out.put_i16(error);
            out.put_i64(offset);
            out.put_i64(-1); // log append time
            if version >= 5 {
                out.put_i64(-1); // log start offset
            }
            if version >= 8 {
                out.put_i32(0); // no record errors
                out.put_null_string(); // error message
            }
        }
    }
    out.put_i32(0); // throttle time
    with_size(&out)
}
