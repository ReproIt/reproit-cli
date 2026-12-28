use std::time::{Duration, Instant};

use reproit_engine::{Control, DEFAULT_COOLDOWN, Dedup, Notifier, Target};
use reproit_record::{Body, ErrorIdentity, Outcome, Ticks, TraceLink};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

use crate::common::{SECRETS, capture, fail, local_store, op, recorder_over, request};

/// A local HTTP server that sends (request line, head, JSON body or null) for each request. It answers
/// 200, or never when `silent`.
pub(crate) async fn mock(
    silent: bool,
) -> (String, mpsc::UnboundedReceiver<(String, String, Value)>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (base, (tx, rx)) =
        (format!("http://{}", listener.local_addr().unwrap()), mpsc::unbounded_channel());
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let (tx, mut buf) = (tx.clone(), Vec::new());
            tokio::spawn(async move {
                let (head, body) = loop {
                    sock.read_buf(&mut buf).await.unwrap();
                    let text = String::from_utf8(buf.clone()).unwrap();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else { continue };
                    if body.len()
                        >= header(head, "content-length").map_or(0, |n| n.parse().unwrap())
                    {
                        break (head.to_owned(), serde_json::from_str(body).unwrap_or(Value::Null));
                    }
                };
                let _ = tx.send((head.lines().next().unwrap().to_owned(), head, body));
                if silent {
                    std::future::pending::<()>().await;
                }
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                    .await;
            });
        }
    });
    (base, rx)
}

fn header(head: &str, name: &str) -> Option<String> {
    let mut lines = head.lines().filter_map(|line| line.split_once(": "));
    lines.find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.to_owned())
}

/// A failed request with secrets in query, header, body, and error. Three targets use the mock,
/// one a server that never answers, one a closed port. Recording must wait for none of them.
#[tokio::test]
async fn notices_are_exact_redacted_and_never_block_recording() {
    let ((base, mut seen), (silent, _held)) = (mock(false).await, mock(true).await);
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let (url, team_id) = (format!("{base}/graphql"), "t1".to_owned());
    let (jira, project, email, token) =
        (format!("{base}/jira/"), "OPS".into(), "me@x.io".into(), "tok".into());
    let store = local_store("notify");
    let recorder = recorder_over(&store);
    let targets = vec![
        Target::Slack { webhook: format!("{base}/slack/hook") },
        Target::Linear { url, api_key: "lin".into(), team_id },
        Target::Jira { url: jira, project, email, token },
        Target::Slack { webhook: format!("{silent}/hook") },
        Target::Slack { webhook: format!("http://{closed}/hook") },
    ];
    let notifier = Notifier::attach(&recorder, targets, DEFAULT_COOLDOWN).unwrap().unwrap();
    let mut req = request();
    let path = format!("/orders/{}", "1".repeat(300));
    req.target = format!("{path}?card=card-secret");
    req.headers.push(("x-trace".to_owned(), "trace-secret".to_owned()));
    req.body = Body::Text("body-secret".to_owned());
    let started = Instant::now();
    recorder.start(op("a"), req, TraceLink::default());
    // App text with Slack, Markdown, and Jira wiki markup must arrive as literal text.
    let message = "auth Bearer sekrit failed <!channel> & ```[x](y) {noformat}".to_owned();
    let kind = "TypeError".to_owned();
    let error = ErrorIdentity { kind, message, frame: Some("server.js:22".to_owned()) };
    recorder.end(op("a"), Outcome::new(500, Some(error)), Ticks::default());
    recorder.flush().await;
    assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
    assert_eq!(recorder.stats().captures, 1);
    let mut got = Vec::new();
    while got.len() < 3 {
        got.push(tokio::time::timeout(Duration::from_secs(5), seen.recv()).await.unwrap().unwrap());
    }
    got.sort_by(|a, b| a.0.cmp(&b.0));
    let lines: Vec<&str> = got.iter().map(|g| g.0.as_str()).collect();
    let jira_line = "POST /jira/rest/api/2/issue HTTP/1.1";
    assert_eq!(lines, ["POST /graphql HTTP/1.1", jira_line, "POST /slack/hook HTTP/1.1"]);
    let auth: Vec<_> = got.iter().map(|g| header(&g.1, "authorization")).collect();
    assert_eq!(auth, [Some("lin".into()), Some("Basic bWVAeC5pbzp0b2s=".into()), None]);
    let title = format!("reproit: GET {path} failed with status 500");
    let id = &store.list().await.unwrap()[0];
    let error = "TypeError: auth Bearer [REDACTED] failed <!channel> & ```[x](y) {noformat}";
    let text = format!("{title}\nError: {error} at server.js:22\nReplay it: reproit {id}");
    let slack = text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let jira = format!("{{noformat}}\n{}\n{{noformat}}", text.replace("{noformat", "(noformat"));
    let summary: String = title.chars().take(255).collect();
    let mutation = "mutation($input: IssueCreateInput!) { issueCreate(input: $input) { success } }";
    let input =
        json!({"teamId": "t1", "title": title, "description": format!("````\n{text}\n````")});
    assert_eq!(got[0].2, json!({"query": mutation, "variables": {"input": input}}));
    let (issue, bug) = (json!({"key": "OPS"}), json!({"name": "Bug"}));
    let fields =
        json!({"project": issue, "summary": summary, "description": jira, "issuetype": bug});
    assert_eq!((&got[1].2, &got[2].2), (&json!({"fields": fields}), &json!({"text": slack})));
    for (_, head, body) in &got {
        assert_eq!(header(head, "content-type").as_deref(), Some("application/json"));
        for secret in ["card-secret", "trace-secret", "body-secret", "sekrit"] {
            assert!(!head.contains(secret) && !body.to_string().contains(secret), "{secret}");
        }
    }
    // Only the closed port has failed. The silent server still holds its post until the 10 s post
    // timeout. Windows refuses a connect to a closed port only after about 2 s of SYN retries.
    let deadline = Instant::now() + Duration::from_secs(5);
    while notifier.errors() == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(notifier.errors(), 1);
    // A proxy that exits drains first: the silent post must end (here by its timeout) before
    // drain returns, so no notice in flight is cut off without a count.
    notifier.drain().await;
    assert_eq!(notifier.errors(), 2);
}

#[test]
fn dedup_lets_one_notice_per_kind_through_each_cooldown() {
    let dedup = Dedup::new(Duration::from_secs(300));
    let t0 = Instant::now();
    let failure = |target: &str, status: u16, kind: Option<&str>| {
        let mut c = capture(vec![], vec![], vec![]);
        c.request.target = target.to_owned();
        let error =
            kind.map(|k| ErrorIdentity { kind: k.into(), message: target.into(), frame: None });
        c.outcome = Outcome::new(status, error);
        c
    };
    assert!(dedup.admit(&failure("/pay?a=1", 500, Some("TypeError")), t0));
    // Same method, path (the query does not count), status, and kind: held back.
    assert!(
        !dedup.admit(&failure("/pay?a=2", 500, Some("TypeError")), t0 + Duration::from_secs(299))
    );
    // A different path, status, or kind is a new failure.
    assert!(dedup.admit(&failure("/refund", 500, Some("TypeError")), t0));
    assert!(dedup.admit(&failure("/pay", 502, Some("TypeError")), t0));
    assert!(dedup.admit(&failure("/pay", 500, None), t0));
    // After the cooldown the same failure notifies again, once.
    assert!(dedup.admit(&failure("/pay", 500, Some("TypeError")), t0 + Duration::from_secs(300)));
    assert!(!dedup.admit(&failure("/pay", 500, Some("TypeError")), t0 + Duration::from_secs(301)));
}

#[test]
fn dedup_keys_on_the_capture_reason_and_can_forget() {
    let dedup = Dedup::new(Duration::from_secs(60));
    let t0 = Instant::now();
    let assert_failed = |reason: &str| {
        let mut c = capture(vec![], vec![], vec![]);
        c.outcome = Outcome::new(200, None);
        c.outcome.capture_reason = Some(reason.to_owned());
        c
    };
    assert!(dedup.admit(&assert_failed("total mismatch"), t0));
    assert!(!dedup.admit(&assert_failed("total mismatch"), t0));
    assert!(dedup.admit(&assert_failed("stock below zero"), t0));
    // A capture that was not written ends its cooldown.
    dedup.forget(dedup.shape(&assert_failed("total mismatch")));
    assert!(dedup.admit(&assert_failed("total mismatch"), t0));
    // A zero cooldown lets every failure through.
    let off = Dedup::new(Duration::ZERO);
    assert!(off.admit(&assert_failed("x"), t0) && off.admit(&assert_failed("x"), t0));
}

/// A failed assert has no exception, so the notice says which assert failed.
#[tokio::test]
async fn notices_name_the_failed_assert() {
    let (base, mut seen) = mock(false).await;
    let recorder = recorder_over(&local_store("assert"));
    let targets = vec![Target::Slack { webhook: format!("{base}/hook") }];
    let _notifier = Notifier::attach(&recorder, targets, DEFAULT_COOLDOWN).unwrap().unwrap();
    fail(&recorder, "a", 200, Some("total mismatch"));
    recorder.flush().await;
    let got = tokio::time::timeout(Duration::from_secs(5), seen.recv()).await.unwrap().unwrap();
    let text = got.2["text"].as_str().unwrap();
    assert!(text.contains("\nError: assertion failed: total mismatch\n"), "{text}");
    assert!(!text.contains("Capture: "), "{text}");
}

/// Free-text secrets of each class leave neither the Slack notice nor the stored capture, in the
/// error message or in the assert reason. Each canary has its own class.
#[tokio::test]
async fn notices_and_stored_captures_mask_each_free_text_secret_class() {
    let (base, mut seen) = mock(false).await;
    let store = local_store("free-text");
    let recorder = recorder_over(&store);
    let target = Target::Slack { webhook: format!("{base}/hook") };
    let _notifier = Notifier::attach(&recorder, vec![target], DEFAULT_COOLDOWN).unwrap().unwrap();
    recorder.start(op("a"), request(), TraceLink::default());
    let error =
        ErrorIdentity { kind: "TypeError".to_owned(), message: SECRETS.join(" and "), frame: None };
    let mut outcome = Outcome::new(500, Some(error));
    outcome.capture_reason = Some(SECRETS.join(" "));
    recorder.end(op("a"), outcome, Ticks::default());
    recorder.flush().await;
    let got = tokio::time::timeout(Duration::from_secs(5), seen.recv()).await.unwrap().unwrap();
    let id = &store.list().await.unwrap()[0];
    let stored = String::from_utf8(store.load(id).await.unwrap().to_json().unwrap()).unwrap();
    assert!(!got.2.to_string().contains("CANARY"), "{}", got.2);
    assert!(!stored.contains("CANARY"), "{stored}");
}

/// A claim stays exact for replay, and the notice and the Cloud metadata still do not show it.
#[tokio::test]
async fn a_verify_auth_claim_reaches_no_notice() {
    let (base, mut seen) = mock(false).await;
    let store = local_store("claim-notice");
    let recorder = recorder_over(&store);
    let target = Target::Slack { webhook: format!("{base}/hook") };
    let _notifier = Notifier::attach(&recorder, vec![target], DEFAULT_COOLDOWN).unwrap().unwrap();
    recorder.start(op("a"), request(), TraceLink::default());
    let id = "7f3a1c9e-2b4d-4e8a-9c1f-5a6b7c8d9e0f";
    let message = format!("no identity {id}");
    let error = ErrorIdentity { kind: "Error".to_owned(), message, frame: None };
    let ticks = Ticks { auth: vec![json!({"identityAccessTokenId": id})], ..Ticks::default() };
    recorder.end(op("a"), Outcome::new(500, Some(error)), ticks);
    recorder.flush().await;
    let got = tokio::time::timeout(Duration::from_secs(5), seen.recv()).await.unwrap().unwrap();
    let saved = store.load(&store.list().await.unwrap()[0]).await.unwrap();
    assert_eq!(saved.ticks.auth[0]["identityAccessTokenId"], id);
    assert!(got.2.to_string().contains("no identity tok_"), "{}", got.2);
    assert!(!got.2.to_string().contains(id), "{}", got.2);
}
