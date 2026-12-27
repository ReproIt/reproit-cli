//! The bugs that the fuzzer found, each with the shortest input that shows it. A seed means
//! another case when a generator changes, and these inputs stay.

use std::sync::Arc;

use reproit_proxy::kafka_meta::parse_metadata_topics;
use reproit_proxy::kafka_produce::parse_produce;
use reproit_proxy::mssql_codec::{RPC, encode_message};
use reproit_proxy::mssql_request::{parse_request, strip_mssql_tag};
use reproit_proxy::{
    KafkaProxy, Mode, PgFrame, is_session_sql, parse_client, parse_command, parse_frontend,
    parse_request_head, parse_response_head, placeholder_count, reply_frame, request_body_kind,
    strip_sql_tag,
};
use reproit_record::OpId;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::common::{FakeHub, start};
use crate::mssql_wire::{NVARCHAR_MAX_INFO, all_headers, nvarchar_plp, param};

#[test]
fn a_tag_text_in_a_value_stays() {
    for sql in [
        // MySQL and MariaDB run the text of these comments, so the literal holds the first `*/`.
        "/*!40101 SET x = '*/ /*reproit:a*/' */",
        "/*M!100100 SET x = '*/ /*reproit:a*/' */",
        // Postgres ends the comment at the CR, so a literal starts there.
        "-- x\r'\n/*reproit:a*/'",
        // MySQL takes a no-break space for no space, so this is `- -` and a literal.
        "5--\u{a0}'\n/*reproit:a*/'",
    ] {
        assert_eq!(strip_sql_tag(sql), (None, sql.to_owned()));
    }
    let name = "[a]]/*reproit:a*/]";
    assert_eq!(strip_mssql_tag(name), (None, name.to_owned()));
    let tag = OpId::try_from("a".to_owned()).unwrap();
    assert_eq!(strip_mssql_tag("[a]]'] /*reproit:a*/ x"), (Some(tag.clone()), "[a]]'] x".into()));
    assert_eq!(
        strip_sql_tag("/*My*/ -- it's\r\n/*reproit:a*/ x"),
        (Some(tag), "/*My*/ -- it's\r\nx".into())
    );
}

#[test]
fn a_comment_does_not_end_at_the_star_that_opens_it() {
    assert_eq!(placeholder_count("/*/ ? */ ?"), 1);
    assert_eq!(placeholder_count("/*My ? */ ?"), 1);
    assert!(is_session_sql("/*/ note */ SET NAMES utf8mb4", false));
}

#[test]
fn a_postgres_message_with_missing_or_extra_bytes_is_malformed() {
    let frame = |tag, body: &[u8]| parse_frontend(&PgFrame { tag, body: body.to_vec() }).is_ok();
    assert!(frame(b'Q', b"SELECT 1\0"));
    assert!(!frame(b'Q', b"SELECT 1\0; DROP TABLE t\0"));
    assert!(frame(b'P', b"\0SELECT $1\0\0\x01\0\0\0\x17"));
    assert!(!frame(b'P', b"\0SELECT $1\0\0\x01\0\0"));
    assert!(frame(b'E', b"\0\0\0\0\0"));
    assert!(!frame(b'E', b"\0"));
}

#[test]
fn a_length_with_a_sign_is_malformed() {
    assert!(reproit_proxy::decode_chunked(b"+3\r\nabc\r\n0\r\n\r\n").is_err());
    assert!(reply_frame(b"$+3\r\nabc\r\n").is_err());
    assert!(parse_command(b"*1\r\n$+3\r\nabc\r\n").is_err());
    assert!(parse_client(b"PUB a +3\r\nabc\r\n").is_err());
    let kind = |headers: &[(&str, &str)]| {
        let headers: Vec<_> = headers.iter().map(|(n, v)| ((*n).into(), (*v).into())).collect();
        request_body_kind(&headers)
    };
    assert!(kind(&[("content-length", "+3")]).is_err());
    let twice = [("transfer-encoding", "chunked"), ("transfer-encoding", "gzip")];
    assert!(kind(&twice[..1]).is_ok() && kind(&twice).is_err());
}

#[test]
fn a_limit_does_not_depend_on_how_the_bytes_arrive() {
    let long = "a".repeat(65 * 1024);
    let head = |first: &str| format!("{first}\r\nx: {long}\r\n\r\n");
    assert!(parse_request_head(head("GET / HTTP/1.1").as_bytes()).is_err());
    assert!(parse_response_head(head("HTTP/1.1 200 OK").as_bytes()).is_err());
    // A NATS line of 64 KiB, whose CR comes before its LF.
    let line = format!("CONNECT {}\r\n", "a".repeat(64 * 1024 - 8));
    assert!(parse_client(line.as_bytes()).unwrap().is_some());
    assert_eq!(parse_client(&line.as_bytes()[..line.len() - 1]).unwrap(), None);
}

#[test]
fn a_long_sql_server_message_resets_the_connection_once() {
    // The packet ID is one byte, so packet 257 has the ID of the first one.
    let wire = encode_message(1, &vec![0; 257 * 504], 512, 0x08);
    let resets: Vec<_> = wire.chunks(512).map(|packet| packet[1] & 0x08 != 0).collect();
    assert_eq!((resets.len(), resets.iter().filter(|reset| **reset).count()), (257, 1));
}

#[test]
fn a_sql_server_value_shorter_than_it_says_is_malformed() {
    let mut value = nvarchar_plp("abcd");
    value[0] = 6;
    let call =
        [all_headers(0), vec![1, 0, b'p', 0, 0, 0], param("", 0, &NVARCHAR_MAX_INFO, &value)];
    assert!(parse_request(RPC, &call.concat()).is_err());
}

/// The text form of such a name is three times as long, which its field cannot hold.
#[tokio::test]
async fn a_kafka_topic_that_is_not_utf8_ends_the_connection() {
    let topic = [&12_000u16.to_be_bytes()[..], &[0xFF; 12_000]].concat();
    let metadata = [&[0, 0, 0, 1][..], &topic].concat();
    assert!(parse_metadata_topics(&metadata, 1).is_err());
    let (addr, _) = start(KafkaProxy { mode: Mode::Replay }, &Arc::<FakeHub>::default()).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    let request = [&[0, 3, 0, 1, 0, 0, 0, 1, 0, 1, b'c'][..], &metadata].concat();
    client.write_all(&reproit_proxy::kafka_codec::with_size(&request)).await.unwrap();
    let mut reply = Vec::new();
    client.read_to_end(&mut reply).await.unwrap();
    assert_eq!(reply, b"");
}

#[test]
fn kafka_bytes_that_no_count_covers_are_malformed() {
    let batch = |count: u8| {
        let record = [12, 0, 0, 0, 1, 1, 0];
        let body = [&[0; 4][..], &[2], &[0; 40], &[0, 0, 0, count], &record].concat();
        [&[0; 8][..], &[0, 0, 0, 56], &body].concat()
    };
    let head = [255, 255, 0, 1, 0, 0, 0, 9, 0, 0, 0, 1, 0, 1, b't', 0, 0, 0, 1, 0, 0, 0, 0];
    let produce = |count| [&head[..], &[0, 0, 0, 68], &batch(count)].concat();
    assert_eq!(parse_produce(&produce(1)).unwrap().records.len(), 1);
    assert!(parse_produce(&produce(0)).is_err(), "a record after the last one");
    assert!(parse_produce(&[produce(1), vec![0]].concat()).is_err());
}
