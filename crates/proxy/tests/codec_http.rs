//! HTTP/1.1 framing: heads, request and response body kinds, chunked decoding, header cleanup.

use reproit_proxy::{
    BodyKind, clean_headers, decode_chunked, encode_request, encode_response, parse_request_head,
    parse_response_head, request_body_kind, response_body_kind,
};

fn headers(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs.iter().map(|(n, v)| ((*n).to_owned(), (*v).to_owned())).collect()
}

#[test]
fn heads() {
    let request =
        b"GET http://a.test:8080/x?q=1 HTTP/1.1\r\nHost: a.test\r\nX-Reproit-Op: op1\r\n\r\nrest";
    let (head, used) = parse_request_head(request).unwrap().unwrap();
    assert_eq!(used, request.len() - 4);
    assert_eq!((head.method.as_str(), head.target.as_str()), ("GET", "http://a.test:8080/x?q=1"));
    assert_eq!(head.version, 1);
    assert_eq!(head.headers, headers(&[("Host", "a.test"), ("X-Reproit-Op", "op1")]));
    assert_eq!(parse_request_head(&request[..20]).unwrap(), None, "partial");
    assert!(parse_request_head(b"GET / HTTP/1.1\r\nBad Header\r\n\r\n").is_err());
    let response = b"HTTP/1.0 204 No Content\r\nA: b\r\n\r\n";
    let (head, used) = parse_response_head(response).unwrap().unwrap();
    assert_eq!((head.status, head.version, used), (204, 0, response.len()));
}

#[test]
fn body_kinds() {
    type Case = (&'static str, u16, &'static [(&'static str, &'static str)], Option<BodyKind>);
    const CASES: &[Case] = &[
        ("GET", 200, &[("Content-Length", "12")], Some(BodyKind::Length(12))),
        ("GET", 200, &[("transfer-encoding", "chunked")], Some(BodyKind::Chunked)),
        ("GET", 200, &[], Some(BodyKind::UntilClose)),
        ("HEAD", 200, &[("Content-Length", "12")], Some(BodyKind::Empty)),
        ("GET", 204, &[("Content-Length", "12")], Some(BodyKind::Empty)),
        ("GET", 304, &[], Some(BodyKind::Empty)),
        ("GET", 100, &[], Some(BodyKind::Empty)),
        (
            "GET",
            200,
            &[("content-length", "1"), ("content-length", "1")],
            Some(BodyKind::Length(1)),
        ),
        ("GET", 200, &[("content-length", "1"), ("content-length", "2")], None),
        ("GET", 200, &[("content-length", "x")], None),
        ("GET", 200, &[("transfer-encoding", "gzip")], None),
        ("GET", 200, &[("content-length", "99999999")], None),
    ];
    for (method, status, pairs, want) in CASES {
        let got = response_body_kind(method, *status, &headers(pairs)).ok();
        assert_eq!(got, *want, "{method} {status} {pairs:?}");
    }
    assert_eq!(request_body_kind(&[]).unwrap(), BodyKind::Empty, "a request without length");
    let chunked = headers(&[("Transfer-Encoding", "chunked")]);
    assert_eq!(request_body_kind(&chunked).unwrap(), BodyKind::Chunked);
}

#[test]
fn chunked_bodies() {
    type Case = (&'static [u8], Result<Option<(&'static [u8], usize)>, ()>);
    const CASES: &[Case] = &[
        (b"3\r\nabc\r\n0\r\n\r\n", Ok(Some((b"abc", 13)))),
        (b"3;ext=1\r\nabc\r\n2\r\nde\r\n0\r\n\r\nNEXT", Ok(Some((b"abcde", 26)))),
        (b"0\r\nTrailer: x\r\n\r\n", Ok(Some((b"", 17)))),
        (b"A\r\n0123456789\r\n0\r\n\r\n", Ok(Some((b"0123456789", 20)))),
        (b"3\r\nabc\r\n", Ok(None)),
        (b"3\r\nab", Ok(None)),
        (b"0\r\nTrailer: x\r\n", Ok(None)),
        (b"zz\r\n", Err(())),
        (b"3\r\nabcXX", Err(())),
    ];
    for (bytes, want) in CASES {
        let got = decode_chunked(bytes).map_err(drop);
        let want = want.map(|done| done.map(|(body, used)| (body.to_vec(), used)));
        assert_eq!(got, want, "{}", String::from_utf8_lossy(bytes));
    }
}

#[test]
fn header_cleanup_and_encoding() {
    let raw = headers(&[
        ("Host", "a.test"),
        ("x-reproit-op", "op-9"),
        ("Connection", "keep-alive, X-Secret"),
        ("X-Secret", "1"),
        ("Proxy-Connection", "keep-alive"),
        ("Transfer-Encoding", "chunked"),
        ("Accept", "*/*"),
    ]);
    let (tag, kept) = clean_headers(&raw);
    assert_eq!(tag.unwrap().as_str(), "op-9");
    assert_eq!(kept, headers(&[("Host", "a.test"), ("Accept", "*/*")]));
    let (tag, _) = clean_headers(&headers(&[("x-reproit-op", "not valid!")]));
    assert!(tag.is_none(), "an invalid op ID gives no tag");

    let cases: Vec<(Vec<u8>, &str)> = vec![
        (
            encode_request("POST", "/x", &headers(&[("Content-Length", "9")]), b""),
            "POST /x HTTP/1.1\r\ncontent-length: 0\r\n\r\n",
        ),
        (
            encode_request("GET", "/x", &kept, b""),
            "GET /x HTTP/1.1\r\nHost: a.test\r\nAccept: */*\r\n\r\n",
        ),
        (
            encode_response(200, &headers(&[("content-length", "3")]), b"abc", false),
            "HTTP/1.1 200 OK\r\ncontent-length: 3\r\n\r\nabc",
        ),
        (
            encode_response(200, &headers(&[("content-length", "3")]), b"", true),
            "HTTP/1.1 200 OK\r\ncontent-length: 3\r\n\r\n",
        ),
        (encode_response(304, &[], b"", true), "HTTP/1.1 304 Not Modified\r\n\r\n"),
    ];
    for (got, want) in cases {
        assert_eq!(String::from_utf8(got).unwrap(), want);
    }
}
