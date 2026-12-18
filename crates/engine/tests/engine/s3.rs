use reproit_engine::{SigningInput, sigv4_authorization};

type Pair = (String, String);

const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// AWS Signature Version 4 test suite vectors (`get-vanilla`, `get-vanilla-query-order-key-case`).
#[test]
fn sigv4_matches_the_aws_test_suite() {
    let query =
        [("Param2".to_owned(), "value2".to_owned()), ("Param1".to_owned(), "value1".to_owned())];
    let cases: [(&str, &[Pair], &str); 2] = [
        ("get-vanilla", &[], "5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"),
        (
            "get-vanilla-query-order-key-case",
            &query,
            "b97d918cfa904a5beff61c982a1b6f458b799221646efd99d3219ec94cdf2500",
        ),
    ];
    let headers = [
        ("Host".to_owned(), "example.amazonaws.com".to_owned()),
        ("X-Amz-Date".to_owned(), "20150830T123600Z".to_owned()),
    ];
    for (name, query, signature) in cases {
        let got = sigv4_authorization(&SigningInput {
            method: "GET",
            path: "/",
            query,
            headers: &headers,
            payload_sha256: EMPTY_SHA256,
            amz_date: "20150830T123600Z",
            region: "us-east-1",
            service: "service",
            access_key_id: "AKIDEXAMPLE",
            secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
        });
        let want = format!(
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, \
             SignedHeaders=host;x-amz-date, Signature={signature}"
        );
        assert_eq!(got, want, "{name}");
    }
}
