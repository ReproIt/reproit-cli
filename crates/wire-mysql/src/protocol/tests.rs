use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

use super::*;

#[test]
fn length_encoded_integers_use_the_shortest_form() {
    let encoded = |n| {
        let mut out = Vec::new();
        put_int(&mut out, n);
        out
    };
    assert_eq!(encoded(250), [250]);
    assert_eq!(encoded(251), [0xfc, 251, 0]);
    assert_eq!(encoded(0xffff), [0xfc, 0xff, 0xff]);
    assert_eq!(encoded(0x1_0000), [0xfd, 0, 0, 1]);
    assert_eq!(encoded(0x100_0000), [0xfe, 0, 0, 0, 1, 0, 0, 0, 0]);
}

#[test]
fn a_reader_fails_on_a_short_or_long_value() {
    let mut r = Reader(&[1, 2, 3]);
    assert_eq!(r.u8(), Ok(1));
    assert_eq!(r.u32(), Err("a value is too short".into()));
    assert_eq!(r.end(), Err("a value is too long".into()));
}

#[tokio::test]
async fn a_large_payload_goes_in_parts_that_end_with_a_short_one() {
    let (client, server) = duplex(1 << 26);
    let mut packets = Packets::new(server);
    packets.sequence = 5;
    packets.write(&vec![7; MAX_PART]);
    packets.write(&[]);
    packets.flush().await.unwrap();
    drop(packets);
    let mut sent = Vec::new();
    let mut client = client;
    client.read_to_end(&mut sent).await.unwrap();
    assert_eq!(sent.len(), 4 + MAX_PART + 4 + 4);
    assert_eq!(sent[..4], [0xff, 0xff, 0xff, 5]);
    assert_eq!(sent[4 + MAX_PART..], [0, 0, 0, 6, 0, 0, 0, 7]);
}

#[tokio::test]
async fn a_read_takes_one_bounded_packet_and_answers_in_its_sequence() {
    let (mut client, server) = duplex(1024);
    let mut packets = Packets::new(server);
    client
        .write_all(&[3, 0, 0, 9, b'a', b'b', b'c'])
        .await
        .unwrap();
    assert_eq!(packets.read(16).await, Ok(b"abc".to_vec()));
    packets.write(b"x");
    packets.flush().await.unwrap();
    let mut answer = [0; 5];
    client.read_exact(&mut answer).await.unwrap();
    assert_eq!(answer, [1, 0, 0, 10, b'x']);
    client.write_all(&[17, 0, 0, 0]).await.unwrap();
    let large = packets.read(16).await.unwrap_err();
    assert_eq!(large, "a client packet has more than 16 bytes");
    // A payload that goes on in the next packet is never taken.
    client.write_all(&[0xff, 0xff, 0xff, 0]).await.unwrap();
    assert!(packets.read(usize::MAX).await.is_err());
    drop(client);
    let closed = packets.read(16).await.unwrap_err();
    assert!(closed.starts_with("the client connection: "), "{closed}");
}
