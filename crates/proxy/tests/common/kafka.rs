//! Kafka request builders. The engine tests include this file too.

#![allow(dead_code)] // Each test binary uses a different part of this module.

use reproit_proxy::kafka_codec::{Put, with_size};

pub fn varint(out: &mut Vec<u8>, value: i64) {
    let mut zig = ((value << 1) ^ (value >> 63)).cast_unsigned();
    while zig >= 0x80 {
        out.push(u8::try_from(zig & 0x7f).unwrap() | 0x80);
        zig >>= 7;
    }
    out.push(u8::try_from(zig).unwrap());
}

fn varint_bytes(out: &mut Vec<u8>, bytes: Option<&[u8]>) {
    varint(out, bytes.map_or(-1, |b| i64::try_from(b.len()).unwrap()));
    out.extend(bytes.unwrap_or_default());
}

/// One record: key, value, and headers.
pub fn record(key: Option<&str>, value: &str, headers: &[(&str, &str)]) -> Vec<u8> {
    let mut body = vec![0u8, 0, 0]; // attributes, timestamp delta, offset delta
    varint_bytes(&mut body, key.map(str::as_bytes));
    varint_bytes(&mut body, Some(value.as_bytes()));
    varint(&mut body, i64::try_from(headers.len()).unwrap());
    for (name, val) in headers {
        varint_bytes(&mut body, Some(name.as_bytes()));
        varint_bytes(&mut body, Some(val.as_bytes()));
    }
    let mut out = Vec::new();
    varint(&mut out, i64::try_from(body.len()).unwrap());
    [out, body].concat()
}

/// A magic 2 batch with the compression bits `codec` and magic `magic`.
pub fn batch_with(records: &[Vec<u8>], codec: i16, magic: i8) -> Vec<u8> {
    let mut body = Vec::new();
    body.put_i32(-1); // partition leader epoch
    body.push(magic.cast_unsigned());
    body.put_i32(0); // crc: the proxy does not check it
    body.put_i16(codec);
    body.extend([0u8; 20]); // last offset delta, first and max timestamp
    body.put_i64(-1);
    body.put_i16(-1);
    body.put_i32(-1);
    body.put_i32(i32::try_from(records.len()).unwrap());
    body.extend(records.concat());
    let mut out = Vec::new();
    out.put_i64(0);
    out.put_i32(i32::try_from(body.len()).unwrap());
    [out, body].concat()
}

pub fn batch(records: &[Vec<u8>]) -> Vec<u8> {
    batch_with(records, 0, 2)
}

pub fn header(api: i16, version: i16, corr: i32) -> Vec<u8> {
    let mut out = Vec::new();
    out.put_i16(api);
    out.put_i16(version);
    out.put_i32(corr);
    out.put_string("test");
    out
}

/// A Produce request frame for one topic. Each partition holds one batch of records.
pub fn produce_to(
    version: i16,
    corr: i32,
    acks: i16,
    topic: &str,
    partitions: &[(i32, Vec<u8>)],
) -> Vec<u8> {
    let mut out = header(0, version, corr);
    out.put_null_string();
    out.put_i16(acks);
    out.put_i32(1000);
    out.put_i32(1);
    out.put_string(topic);
    out.put_i32(i32::try_from(partitions.len()).unwrap());
    for (partition, blob) in partitions {
        out.put_i32(*partition);
        out.put_i32(i32::try_from(blob.len()).unwrap());
        out.extend(blob);
    }
    with_size(&out)
}

/// A Produce request frame for one topic and partition holding `blob`.
pub fn produce(
    version: i16,
    corr: i32,
    acks: i16,
    topic: &str,
    partition: i32,
    blob: &[u8],
) -> Vec<u8> {
    produce_to(version, corr, acks, topic, &[(partition, blob.to_vec())])
}

/// A record whose key and value are `key`, with one `reproit-op` header for each of `ops`.
pub fn tagged(key: &str, ops: &[&str]) -> Vec<u8> {
    let headers: Vec<(&str, &str)> = ops.iter().map(|op| ("reproit-op", *op)).collect();
    record(Some(key), key, &headers)
}
