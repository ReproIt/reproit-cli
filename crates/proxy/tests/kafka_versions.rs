//! Replay of the `ApiVersions` versions, over a socket. A client sends its newest version first,
//! before it knows what the broker reads.

mod common;

use std::sync::Arc;

use common::{FakeHub, start};
use reproit_proxy::kafka_codec::{Put, with_size};
use reproit_proxy::kafka_meta::cap_api_versions;
use reproit_proxy::{KafkaProxy, Mode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const OFFERED: [(i16, i16, i16); 5] = [(0, 3, 8), (1, 4, 4), (3, 0, 8), (18, 0, 4), (22, 0, 1)];

async fn replay() -> TcpStream {
    let (addr, _) = start(KafkaProxy { mode: Mode::Replay }, &Arc::new(FakeHub::default())).await;
    TcpStream::connect(addr).await.unwrap()
}

/// Sends a flexible `ApiVersions` request and returns the reply frame's body.
async fn api_versions(client: &mut TcpStream, version: i16) -> Vec<u8> {
    let mut request = Vec::new();
    request.put_i16(18);
    request.put_i16(version);
    request.put_i32(7);
    request.put_string("test");
    request.put_uvarint(0); // header tags
    for name in ["client", "1.0"] {
        request.put_uvarint(u32::try_from(name.len()).unwrap() + 1);
        request.extend(name.as_bytes());
    }
    request.put_uvarint(0); // body tags
    client.write_all(&with_size(&request)).await.unwrap();
    let mut size = [0; 4];
    client.read_exact(&mut size).await.expect("no reply");
    let mut body = vec![0; usize::try_from(i32::from_be_bytes(size)).unwrap()];
    client.read_exact(&mut body).await.unwrap();
    body
}

/// The body of a v3 or v4 reply.
fn flexible_reply() -> Vec<u8> {
    let mut want = vec![0, 0, 0, 7, 0, 0, 6];
    for (key, min, max) in OFFERED {
        want.extend([key, min, max].map(i16::to_be_bytes).concat());
        want.push(0);
    }
    want.extend([0, 0, 0, 0, 0]); // throttle time and tags
    want
}

#[tokio::test]
async fn replay_answers_api_versions_3_and_4_alike() {
    let mut client = replay().await;
    for version in [4, 3] {
        assert_eq!(api_versions(&mut client, version).await, flexible_reply(), "v{version}");
    }
}

/// As a broker does (KIP-511): error 35 in the v0 layout, so the client can read it and retry
/// on the same connection with a version from the list.
#[tokio::test]
async fn replay_refuses_a_newer_api_versions_in_the_v0_layout() {
    let mut want = vec![0, 0, 0, 7, 0, 35, 0, 0, 0, 5];
    for (key, min, max) in OFFERED {
        want.extend([key, min, max].map(i16::to_be_bytes).concat());
    }
    let mut client = replay().await;
    for version in [5, 6, i16::MAX] {
        let mut got = api_versions(&mut client, version).await;
        assert_eq!(got, want, "v{version}");
        // Record passes such a reply through its cap unchanged.
        cap_api_versions(&mut got, version).unwrap();
        assert_eq!(got, want);
    }
    assert_eq!(api_versions(&mut client, 4).await, flexible_reply());
}

/// A broker that refuses a newer `ApiVersions` (franz-go sends v5) lists its versions in the
/// error reply, and the client uses that list. So record caps it as any other.
#[test]
fn the_versions_in_a_refusal_are_capped_too() {
    let entry = |(key, max): (i16, i16)| [key, 0, max].map(i16::to_be_bytes).concat();
    let refusal = |produce, metadata| {
        let mut body = vec![0, 0, 0, 7, 0, 35, 0, 0, 0, 2];
        body.extend([(0, produce), (3, metadata)].map(entry).concat());
        body
    };
    let mut body = refusal(12, 13);
    cap_api_versions(&mut body, 5).unwrap();
    assert_eq!(body, refusal(8, 8));
}
