//! `mongo_srv::pin` against a DNS server and fake mongod hosts on loopback. The `+srv` cases
//! use `loadBalanced=true`, which needs no probe, because their host names do not resolve.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use hickory_resolver::TokioResolver;
use hickory_resolver::config::{NameServerConfig, ResolverConfig};
use hickory_resolver::net::runtime::TokioRuntimeProvider;
use hickory_resolver::proto::op::{Message, OpCode, ResponseCode};
use hickory_resolver::proto::rr::rdata::{SRV, TXT};
use hickory_resolver::proto::rr::{Name, RData, Record};
use reproit_cli::mongo_srv::{needs_pin, pin};
use reproit_cli::urls::DepUrl;
use reproit_proxy::mongo_wire::{Header, OP_MSG, encode_op_msg};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};

const SRV_NAME: &str = "_mongodb._tcp.c0.ab.example.net.";
const TXT_NAME: &str = "c0.ab.example.net.";

fn srv(name: &str, target: &str) -> (String, RData) {
    let target = Name::from_ascii(target).unwrap();
    (name.to_owned(), RData::SRV(SRV::new(0, 0, 27017, target)))
}

fn txt(name: &str, strings: &[&str]) -> (String, RData) {
    let strings = strings.iter().map(|s| s.as_bytes().to_vec());
    (name.to_owned(), RData::TXT(TXT::try_new(strings).unwrap()))
}

/// A resolver that asks a DNS server that knows only `zone`.
async fn dns(zone: Vec<(String, RData)>) -> TokioResolver {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = [0; 1500];
        loop {
            let (len, from) = socket.recv_from(&mut buf).await.unwrap();
            let request = Message::from_vec(&buf[..len]).unwrap();
            let query = request.queries[0].clone();
            let mut reply = Message::response(request.metadata.id, OpCode::Query);
            reply.add_query(query.clone());
            let name = query.name().to_ascii().to_ascii_lowercase();
            let known: Vec<&RData> = zone.iter().filter(|r| r.0 == name).map(|r| &r.1).collect();
            if known.is_empty() {
                reply.metadata.response_code = ResponseCode::NXDomain;
            }
            for data in known.into_iter().filter(|d| d.record_type() == query.query_type()) {
                reply.add_answer(Record::from_rdata(query.name().clone(), 60, data.clone()));
            }
            socket.send_to(&reply.to_vec().unwrap(), from).await.unwrap();
        }
    });
    let mut server = NameServerConfig::udp(addr.ip());
    server.connections[0].port = addr.port();
    let config = ResolverConfig::from_parts(None, vec![], vec![server]);
    let provider = TokioRuntimeProvider::default();
    TokioResolver::builder_with_config(config, provider).build().unwrap()
}

/// A host that answers every `hello` as a primary or not, and names `primary`.
async fn mongod(writable: bool, primary: Option<SocketAddr>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut doc = bson::rawdoc! {"isWritablePrimary": writable, "ok": 1.0};
    if let Some(primary) = primary {
        doc.append(bson::raw::cstr!("primary"), primary.to_string());
    }
    let head = Header { request_id: 1, response_to: 1, op_code: OP_MSG };
    let reply = encode_op_msg(head, 0, doc.as_bytes(), &[]);
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            socket.write_all(&reply).await.unwrap();
        }
    });
    addr
}

#[test]
fn only_srv_and_host_lists_need_a_pin() {
    for (url, want) in [
        ("mongodb+srv://u:p@c0.ab.example.net/s", true),
        ("mongodb://u:p@a:1,b:2/s?x=1", true),
        ("mongodb://u:a,b@a:1/s", false),
        ("mongodb://a/s?readPreferenceTags=dc:ny,rack:1", false),
        ("postgres://a,b/s", false),
        ("nonsense", false),
    ] {
        assert_eq!(needs_pin(url), want, "{url}");
    }
}

/// The TXT options join the URL, the URL wins, TLS is on unless the URL says no, and the login
/// and the other options stay byte for byte.
#[tokio::test]
async fn srv_and_txt_records_give_a_plain_url() {
    let host = "a.ab.example.net:27017";
    // (TXT strings, URL after the host, path and query of the result)
    let table: &[(&[&str], &str, &str)] = &[
        (&[], "/shop?loadBalanced=true&w=a%20b#f", "/shop?loadBalanced=true&w=a%20b&tls=true#f"),
        (
            &["authSource=admin&replica", "Set=rs0&loadBalanced=true"],
            "",
            "/?authSource=admin&replicaSet=rs0&loadBalanced=true&tls=true",
        ),
        (
            &["authSource=admin&replicaSet=rs0"],
            "/s?AUTHSOURCE=mine&loadBalanced=true&srvMaxHosts=2",
            "/s?AUTHSOURCE=mine&loadBalanced=true&replicaSet=rs0&tls=true",
        ),
        (&[], "/?loadBalanced=true&tls=false", "/?loadBalanced=true&tls=false"),
        (&[], "/?SSL=FALSE&loadBalanced=true", "/?loadBalanced=true&tls=false"),
        (&[], "/?tls=True&loadBalanced=true", "/?loadBalanced=true&tls=true"),
    ];
    for (strings, after, want) in table {
        let mut zone = vec![srv(SRV_NAME, "a.AB.example.net.")];
        zone.extend((!strings.is_empty()).then(|| txt(TXT_NAME, strings)));
        let url = format!("mongodb+srv://al:p%40ss:w@c0.ab.example.net{after}");
        let pinned = pin(&url, &dns(zone).await, None).await.unwrap();
        let want = format!("mongodb://al:p%40ss:w@a.AB.example.net:27017{want}");
        assert_eq!(pinned, want, "{after}");
    }
    let zone = vec![
        srv("_other._tcp.example.net.", "a.example.net."),
        txt("example.net.", &["loadBalanced=true"]),
    ];
    let url = "mongodb+srv://example.net./s?srvServiceName=other";
    let pinned = pin(url, &dns(zone).await, None).await.unwrap();
    assert_eq!(pinned, "mongodb://a.example.net:27017/s?loadBalanced=true&tls=true");
    let zone = vec![srv(SRV_NAME, host.split(':').next().unwrap())];
    let url = "mongodb+srv://c0.ab.example.net?loadBalanced=true";
    let pinned = pin(url, &dns(zone).await, None).await.unwrap();
    assert_eq!(pinned, format!("mongodb://{host}/?loadBalanced=true&tls=true"));
}

/// Regression: each broken rule is an error that shows no part of the login or the query.
#[tokio::test]
async fn bad_urls_and_records_are_errors_without_secrets() {
    let good = || srv(SRV_NAME, "a.ab.example.net.");
    let two = "example.net";
    let two_srv = "_mongodb._tcp.example.net.";
    let url = |host: &str, query: &str| {
        format!("mongodb+srv://alice:hunter2@{host}/s?loadBalanced=true&appName=hidden{query}")
    };
    let base = url("c0.ab.example.net", "");
    let table = [
        (vec![srv(SRV_NAME, "a.cd.example.net.")], base.clone(), "outside its domain"),
        (vec![srv(SRV_NAME, "a.evilab.example.net.")], base.clone(), "outside its domain"),
        (vec![srv(two_srv, "example.net.")], url(two, ""), "outside its domain"),
        (vec![srv(two_srv, "a.other.net.")], url(two, ""), "outside its domain"),
        (vec![], base.clone(), "no SRV records"),
        (vec![good(), txt(TXT_NAME, &[""]), txt(TXT_NAME, &["a"])], base.clone(), "more than one"),
        (vec![good(), txt(TXT_NAME, &["tls=false"])], base.clone(), "not allowed"),
        (vec![good(), txt(TXT_NAME, &["authSource=a@evil"])], base.clone(), "not allowed"),
        (vec![good()], url("c0.ab.example.net:27017", ""), "one host name"),
        (vec![good()], url("a.example.net,b.example.net", ""), "one host name"),
        (vec![good()], url("c0.ab.example.net", "&tls=hunter2"), "true or false"),
        (vec![good()], url("c0.ab.example.net", "&tls=true&ssl=false"), "disagree"),
        (vec![], "mongodb+srv://alice:hunter2/x@c0.ab.example.net".into(), "percent-encode"),
        (vec![], "mongodb+srv://alice:hu@nter2?x@c0.ab.example.net".into(), "percent-encode"),
        (vec![], "mongodb+srv://alice:hunter2".into(), "one host name"),
        (vec![], "mongodb://alice:hunter2,b".into(), "not host:port"),
        (vec![], "mongodb://alice:hunter2@a:1,:2".into(), "not host:port"),
        (vec![], "redis://alice:hunter2@a".into(), "not a MongoDB URL"),
    ];
    for (zone, url, want) in table {
        let err = pin(&url, &dns(zone).await, None).await.unwrap_err();
        let err = format!("{err:#}");
        assert!(err.contains(want), "{url}: {err}");
        for secret in ["alice", "hunter2", "nter2", "hidden"] {
            assert!(!err.contains(secret), "{url}: {err}");
        }
    }
    let hosts: Vec<String> = (1..=50).map(|port| format!("h:{port}")).collect();
    let url = format!("mongodb://{}/?loadBalanced=true", hosts.join(","));
    let resolver = dns(vec![]).await;
    assert_eq!(pin(&url, &resolver, None).await.unwrap(), "mongodb://h:1/?loadBalanced=true");
    let url = url.replace("h:1,", "h:1,h:51,");
    assert!(pin(&url, &resolver, None).await.is_err());
}

/// The primary of a host list is found, also when only a `hello` reply names it, and the app
/// URL then has no replica set name.
#[tokio::test]
async fn a_host_list_is_pinned_to_the_primary() {
    let primary = mongod(true, None).await;
    let other = mongod(false, None).await;
    let naming = mongod(false, Some(primary)).await;
    let resolver = dns(vec![]).await;
    for hosts in [format!("{other},{primary},{naming}"), format!("{other},{naming}")] {
        let url = format!("mongodb://u:p@{hosts}/s?replicaSet=rs0");
        let pinned = pin(&url, &resolver, None).await.unwrap();
        assert_eq!(pinned, format!("mongodb://u:p@{primary}/s?replicaSet=rs0"));
        let proxy = "127.0.0.1:7412".parse().unwrap();
        let app = DepUrl::parse(&pinned).unwrap().app_url(proxy);
        assert_eq!(app, "mongodb://u:p@127.0.0.1:7412/s?directConnection=true");
    }
}

/// No primary is an error within the probe bound, also with a host that never answers.
#[tokio::test]
async fn no_primary_is_an_error_in_time() {
    let secondary = mongod(false, None).await;
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let silent_addr = silent.local_addr().unwrap();
    let url = format!("mongodb://alice:hunter2@{secondary},{silent_addr}/s");
    let start = Instant::now();
    let err = pin(&url, &dns(vec![]).await, None).await.unwrap_err();
    assert!(start.elapsed() < Duration::from_secs(8));
    let err = format!("{err:#}");
    assert!(err.contains("no MongoDB host answered as the primary"), "{err}");
    assert!(err.contains("did not answer in time"), "{err}");
    assert!(!err.contains("alice") && !err.contains("hunter2"), "{err}");
}
