//! Whole connections through the proxies with a fake `Hub`. A test calls `handle` itself, so a
//! panic in a proxy fails the seed and is not lost in a spawned task.

use std::sync::Arc;
use std::time::Duration;

use bson::rawdoc;
use reproit_proxy::kafka_meta::{synth_api_versions, synth_metadata};
use reproit_proxy::kafka_produce::encode_produce_response;
use reproit_proxy::mongo_wire::{Header, OP_MSG, encode_op_msg, encode_reply};
use reproit_proxy::mssql_codec::{LOGIN7, Prelogin, RESPONSE, RPC, SQL_BATCH, encode_message};
use reproit_proxy::mssql_tokens::{done, login_reply};
use reproit_proxy::{
    AmqpProxy, Attribution, Backend, HttpMode, Hub, KafkaProxy, Mode, MongoProxy, MssqlProxy,
    MysqlProxy, NatsProxy, PostgresProxy, QueueProxy, RedisProxy, Stats, WireProxy, amqp_codec,
    encode_msg, encode_packet, error_response, strip_sql_tag, strip_tag,
};
use reproit_record::{Body, Call, Reply};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::bodies::{mongo_doc, mysql_reply};
use crate::common::{FakeHub, encode_command, http_proxy, pg_bind, pg_parse, pg_startup_message};
use crate::dst::Rng;
use crate::frames::{blob, encode_chunks, mutate};
use crate::mssql_wire::{batch_payload, login7, prelogin, sp_executesql};
use crate::sql::{Dialect, op_id, query};

/// Far over any run time, so that only a connection that hangs fails.
const HANG: Duration = Duration::from_secs(60);

fn block_on(work: impl Future<Output = ()>) {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async { tokio::time::timeout(HANG, work).await.expect("a connection hangs") });
}

/// Runs `proxy` on one connection while `client` uses the other end.
async fn run<P: WireProxy, T>(
    proxy: P,
    hub: &Arc<FakeHub>,
    client: impl AsyncFnOnce(TcpStream) -> T,
) -> T {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
    let (accepted, _) = listener.accept().await.unwrap();
    let hub: Arc<dyn Hub> = Arc::<FakeHub>::clone(hub);
    let served = Arc::new(proxy).handle(accepted, hub, Arc::new(Stats::default()));
    // A bad connection ends with an error, which is no failure here.
    let (got, _) = tokio::join!(client(app), served);
    got
}

/// Sends `pieces`, ends the stream, and returns every byte that came back.
async fn send(mut socket: TcpStream, wire: &[u8], split: usize) -> Vec<u8> {
    let (first, rest) = wire.split_at(split.min(wire.len()));
    let mut got = Vec::new();
    for piece in [first, rest] {
        // The proxy can close first, and then the rest has nowhere to go.
        let _ = socket.write_all(piece).await;
        tokio::task::yield_now().await;
    }
    let _ = socket.shutdown().await;
    let _ = socket.read_to_end(&mut got).await;
    got
}

pub fn check(rng: &mut Rng) {
    block_on(async {
        database(rng).await;
        http(rng).await;
        any_bytes(rng).await;
    });
}

/// One call on a database connection.
struct Exchange {
    /// What each side sends to log in: the server first, then the app.
    login: Vec<(Vec<u8>, Vec<u8>)>,
    request: Vec<u8>,
    /// The request as the server must get it, without the tag.
    forwarded: Vec<u8>,
    reply: Vec<u8>,
    /// The reply as the capture must hold it.
    recorded: Reply,
}

fn postgres(rng: &mut Rng) -> Exchange {
    // SQL of only comments is a ping: it is no effect, and a server sends no rows for it.
    let sql = query(rng, Dialect::Postgres).sql.replace('\0', "0") + "SELECT a";
    let text = |sql: &str| encode_msg(b'Q', format!("{sql}\0").as_bytes());
    let mut reply = if rng.chance(20) {
        error_response("42601", "no")
    } else {
        let cells: Vec<_> = (0..2).map(|_| rng.chance(80).then(|| blob(rng))).collect();
        let columns = ["a".to_owned(), "b".to_owned()];
        let rows = Backend::data_row(&cells).repeat(rng.between(0, 3));
        [
            Backend::typed_row_description(&columns, &[], &[]),
            rows,
            Backend::command_complete("SELECT"),
        ]
        .concat()
    };
    reply.extend(Backend::ready(b'I'));
    let welcome = [Backend::auth_ok(), Backend::backend_key(1, 0), Backend::ready(b'I')].concat();
    Exchange {
        login: vec![(vec![], pg_startup_message()), (welcome, vec![])],
        request: text(&sql),
        forwarded: text(&strip_sql_tag(&sql).1),
        recorded: Reply::Postgres { wire: Body::from_bytes(&reply) },
        reply,
    }
}

fn mysql(rng: &mut Rng) -> Exchange {
    let request = [b"\x03", query(rng, Dialect::Mysql).sql.as_bytes()].concat();
    let forwarded = strip_tag(&request).2.unwrap_or_else(|| request.clone());
    // `CLIENT_DEPRECATE_EOF` and `CLIENT_PROTOCOL_41`, in the two halves of the flags.
    let deprecate_eof = rng.chance(50);
    let flags = [0, 2, 0, u8::from(deprecate_eof)];
    let greeting = [&b"\x0a8.4\0"[..], &[1; 13], &flags[..2], &[255, 2, 0], &flags[2..], &[0; 20]];
    let response = [&flags[..], &[0; 40]].concat();
    let ok = encode_packet(2, &[0, 0, 0, 2, 0, 0, 0]);
    let packets = mysql_reply(rng, false, deprecate_eof);
    let reply: Vec<u8> = (1..).zip(&packets).flat_map(|(seq, p)| encode_packet(seq, p)).collect();
    Exchange {
        login: vec![
            (encode_packet(0, &greeting.concat()), encode_packet(1, &response)),
            (ok, vec![]),
        ],
        request: encode_packet(0, &request),
        forwarded: encode_packet(0, &forwarded),
        recorded: Reply::Mysql { wire: Body::from_bytes(&reply) },
        reply,
    }
}

fn mongo(rng: &mut Rng) -> Exchange {
    let head = Header { request_id: 9, response_to: 0, op_code: OP_MSG };
    let request = encode_op_msg(head, 0, mongo_doc(rng).as_bytes(), &[]);
    let doc = rawdoc! {"ok": 1.0, "text": rng.text("ab", 20)};
    Exchange {
        login: vec![],
        forwarded: request.clone(),
        request,
        reply: encode_reply(OP_MSG, 1, 9, doc.as_bytes()),
        recorded: Reply::Mongo { wire: Body::from_bytes(doc.as_bytes()) },
    }
}

fn redis(rng: &mut Rng) -> Exchange {
    let request = encode_command(&[b"GET", &blob(rng)]);
    let value = blob(rng);
    let bulk = [format!("${}\r\n", value.len()).as_bytes(), &value, b"\r\n"].concat();
    let reply = rng.pick(&[bulk.clone(), [b"*2\r\n:1\r\n", &bulk[..]].concat()]).clone();
    let recorded = Reply::Redis { wire: Body::from_bytes(&reply) };
    Exchange { login: vec![], forwarded: request.clone(), request, reply, recorded }
}

/// The calls that the hub got, without the logins.
fn app_calls(hub: &FakeHub) -> Vec<Reply> {
    let login = |call: &Call| match call {
        Call::Postgres { steps } => steps.is_empty(),
        Call::Mysql { execute, .. } => !execute,
        _ => false,
    };
    let effects = hub.effects().into_iter().map(|(_, effect, _)| effect);
    effects.filter(|effect| !login(&effect.call)).map(|effect| effect.reply).collect()
}

/// A reply that stops at any byte reaches the app as it is and is never in a capture. A corrupt
/// one also reaches the app as it is.
async fn database(rng: &mut Rng) {
    let kind = rng.below(4);
    let mut exchange = [postgres, mysql, mongo, redis][kind](rng);
    let corrupt = rng.chance(20);
    if corrupt {
        exchange.reply = mutate(rng, &exchange.reply);
        exchange.reply.push(0);
    }
    let Exchange { login, request, forwarded, reply, recorded } = &exchange;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = listener.local_addr().unwrap().to_string();
    let cut = if rng.chance(20) { reply.len() } else { rng.below(reply.len()) };
    let (split, request_split) = (rng.below(cut + 1), rng.below(request.len()));
    let server = async {
        let (mut socket, _) = listener.accept().await.unwrap();
        for (ours, theirs) in login {
            socket.write_all(ours).await.unwrap();
            socket.read_exact(&mut vec![0; theirs.len()]).await.unwrap();
        }
        let mut got = vec![0; forwarded.len()];
        socket.read_exact(&mut got).await.unwrap();
        assert_eq!(got.escape_ascii().to_string(), forwarded.escape_ascii().to_string());
        socket.write_all(&reply[..split]).await.unwrap();
        tokio::task::yield_now().await;
        socket.write_all(&reply[split..cut]).await.unwrap();
    };
    let client = async |mut socket: TcpStream| {
        for (theirs, ours) in login {
            socket.read_exact(&mut vec![0; theirs.len()]).await.unwrap();
            socket.write_all(ours).await.unwrap();
        }
        socket.write_all(&request[..request_split]).await.unwrap();
        tokio::task::yield_now().await;
        socket.write_all(&request[request_split..]).await.unwrap();
        let mut got = Vec::new();
        socket.read_to_end(&mut got).await.unwrap();
        got
    };
    let (hub, mode) = (Arc::default(), Mode::Record { upstream, tls: None });
    let proxied = async {
        match kind {
            0 => run(PostgresProxy::new(mode), &hub, client).await,
            1 => run(MysqlProxy { mode }, &hub, client).await,
            2 => run(MongoProxy { mode }, &hub, client).await,
            _ => run(RedisProxy { mode }, &hub, client).await,
        }
    };
    let (got, ()) = tokio::join!(proxied, server);
    assert_eq!(got, reply[..cut], "the app gets the bytes of the server");
    assert_eq!(hub.settled_open_calls().await, 0);
    if corrupt {
        return;
    }
    let expected = if cut == reply.len() { vec![recorded.clone()] } else { vec![] };
    assert_eq!(app_calls(&hub), expected, "{cut} of {} bytes", reply.len());
}

/// An HTTP response, the body it holds, and whether the proxy may record it.
struct Response {
    wire: Vec<u8>,
    body: Vec<u8>,
    whole: bool,
}

fn http_reply(rng: &mut Rng) -> Response {
    let body = blob(rng);
    let (extra, clean) = match rng.below(6) {
        0 => (b"X-Name: caf\xe9\r\n".to_vec(), false),
        1 => (
            (129..=rng.between(258, 300))
                .flat_map(|i| [&b"X-"[..], i.to_string().as_bytes(), b": a\r\n"].concat())
                .collect(),
            false,
        ),
        2 => (b"Upgrade: h2c\r\n".to_vec(), true),
        _ => (vec![], true),
    };
    let head =
        |framing: &str| [b"HTTP/1.1 200 OK\r\n", &extra[..], framing.as_bytes(), b"\r\n"].concat();
    let mut wire = if rng.chance(50) {
        [head("Transfer-Encoding: chunked\r\n"), encode_chunks(rng, &body)].concat()
    } else {
        [head(&format!("Content-Length: {}\r\n", body.len())), body.clone()].concat()
    };
    match rng.below(10) {
        0..=5 => wire.truncate(rng.below(wire.len())),
        6 => {
            let wire = [head("Transfer-Encoding: chunked\r\n"), b"+3\r\nabc\r\n0\r\n\r\n".to_vec()]
                .concat();
            return Response { wire, body, whole: false };
        }
        7 => {
            let wire = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: x\r\n\r\nraw".to_vec();
            return Response { wire, body, whole: false };
        }
        _ => return Response { wire, body, whole: clean },
    }
    Response { wire, body, whole: false }
}

/// A call whose request or response is cut or cannot be followed is lost for its op.
async fn http(rng: &mut Rng) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = listener.local_addr().unwrap();
    let Response { wire, body, whole } = http_reply(rng);
    let (op, sent) = (op_id(rng), blob(rng));
    let cut_request = !sent.is_empty() && rng.chance(20);
    let kept = if cut_request { rng.below(sent.len()) } else { sent.len() };
    let request = [
        format!(
            "POST http://{upstream}/x HTTP/1.1\r\nx-reproit-op: {op}\r\nContent-Length: {}\r\n\r\n",
            sent.len()
        )
        .as_bytes(),
        &sent[..kept],
    ]
    .concat();
    let server = async {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut got = Vec::new();
        // The whole request, or its end when the app cut it.
        while got
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .is_none_or(|at| got.len() < at + 4 + sent.len())
        {
            if socket.read_buf(&mut got).await.unwrap() == 0 {
                break;
            }
        }
        assert!(!got.windows(12).any(|w| w.eq_ignore_ascii_case(b"x-reproit-op")));
        // The proxy can stop at a bad byte and close first.
        let _ = socket.write_all(&wire).await;
    };
    let (hub, split) = (Arc::default(), rng.below(request.len()));
    let client = async |socket| send(socket, &request, split).await;
    let (_, ()) = tokio::join!(run(http_proxy(HttpMode::Record, None), &hub, client), server);
    assert_eq!(hub.settled_open_calls().await, 0);
    let op = Attribution::Op(op);
    let effects = hub.effects();
    if whole && !cut_request {
        let [(attribution, effect, false)] = &effects[..] else { panic!("{effects:?}") };
        let Reply::Http { status: 200, body: got, .. } = &effect.reply else {
            panic!("{effect:?}")
        };
        assert_eq!((attribution, got), (&op, &Body::from_bytes(&body)));
        let Call::Http { body: got, .. } = &effect.call else { panic!("{effect:?}") };
        assert_eq!(got, &Body::from_bytes(&sent));
        assert!(hub.lost_calls.lock().unwrap().is_empty());
    } else {
        assert_eq!(effects, [], "from {:?}", wire.escape_ascii().to_string());
        assert_eq!(*hub.lost_calls.lock().unwrap(), [op]);
    }
}

fn amqp_publish(rng: &mut Rng) -> Vec<u8> {
    let (body, method) =
        (blob(rng), |id: [u16; 2], args: &[u8]| amqp_codec::amqp_method(1, id[0], id[1], args));
    let table = amqp_codec::encode_amqp_table(&[("reproit-op", amqp_codec::AmqpField::Str("a"))]);
    let header = [
        &[0, 60, 0, 0, 0, 0, 0, 0, 0, 0, 0][..],
        &[u8::try_from(body.len()).unwrap(), 0x20, 0],
        &table,
    ]
    .concat();
    [
        amqp_codec::AMQP_HEADER.to_vec(),
        method([20, 10], &[0]),
        method([85, 10], &[0]),
        method([50, 10], b"\0\0\x01q\0\0\0\0\0"),
        method([60, 20], b"\0\0\x01q\x02\xff\xff\0\0\0\0\0"),
        method([60, 40], b"\0\0\x01e\x01k\0"),
        amqp_codec::encode_amqp_frame(2, 1, &header),
        amqp_codec::encode_amqp_frame(3, 1, &body),
    ]
    .concat()
}

/// What an app sends on a connection of protocol `kind`, up to the requests of one op.
fn app_bytes(rng: &mut Rng, kind: usize) -> Vec<u8> {
    match kind {
        0 => {
            let sql = query(rng, Dialect::Postgres).sql.replace('\0', "0");
            let bind = pg_bind("s", &[Some("1"), None], &[1]);
            let end = [encode_msg(b'D', b"Ss\0"), encode_msg(b'E', b"\0\0\0\0\0"), encode_msg(b'S', b"")];
            [pg_startup_message(), pg_parse("s", &sql), bind, end.concat()].concat()
        }
        1 => {
            let login = encode_packet(1, &[&[0, 2, 0, 0][..], &[0; 40]].concat());
            let sql = query(rng, Dialect::Mysql).sql;
            let send = |code: u8, body: &[u8]| encode_packet(0, &[&[code], body].concat());
            let run = [1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 8, 0, 9, 9, 9, 9, 9, 9, 9, 9];
            [login, send(3, sql.as_bytes()), send(0x16, b"SELECT ?"), send(0x17, &run)].concat()
        }
        2 => mongo(rng).request,
        3 | 8 => {
            let hold = encode_command(&[b"REPROIT.OP", op_id(rng).as_str().as_bytes()]);
            let commands = [&[&b"HELLO"[..], b"3"][..], &[b"LPUSH", b"q", b"x"], &[b"BLPOP", b"q", b"0"], &[b"MULTI"], &[b"EVAL", b"return 1", b"0"], &[b"EXEC"]];
            [hold, commands.map(encode_command).concat(), redis(rng).request].concat()
        }
        4 => {
            let sql = query(rng, Dialect::Mssql).sql;
            let message = |kind, payload: &[u8]| encode_message(kind, payload, 512, 8);
            let login = [prelogin(2, 0), message(LOGIN7, &login7("sa", "pw", "shop", |_| {}))].concat();
            [login, message(SQL_BATCH, &batch_payload(&sql)), message(RPC, &sp_executesql(&sql, "@a int", &[]))].concat()
        }
        5 => b"CONNECT {}\r\nSUB _INBOX.* 1\r\nHPUB a _INBOX.1 12 13\r\nNATS/1.0\r\n\r\nx\r\nPING\r\n".to_vec(),
        6 => amqp_publish(rng),
        7 => {
            let topic = vec![if rng.chance(50) { b'a' } else { 0xFF }; *rng.pick(&[3, 12_000])];
            let len = i16::try_from(topic.len()).unwrap().to_be_bytes();
            let named = |api: u8, version: u8, body: &[&[u8]]| {
                let head = [0, api, 0, version, 0, 0, 0, 1, 0, 1, b'c'];
                reproit_proxy::kafka_codec::with_size(&[&head, &body.concat()[..]].concat())
            };
            let produce: [&[u8]; 4] = [&[255, 255, 0, 1, 0, 0, 0, 9, 0, 0, 0, 1], &len, &topic, &[0; 4]];
            [named(18, 0, &[]), named(3, 1, &[&[0, 0, 0, 1], &len, &topic]), named(0, 3, &produce)].concat()
        }
        _ => {
            let target = rng.pick(&["http://h/a", "/a", "https://[::1]:9/?q"]).to_string();
            let headers = *rng.pick(&["Host: h\r\n", "Host: h\r\nX: \u{e9}\r\nB d: 1\r\n", "Upgrade: x\r\nHost: h\r\n"]);
            let chunks = encode_chunks(rng, b"hello");
            [format!("PUT {target} HTTP/1.1\r\n{headers}Transfer-Encoding: chunked\r\n\r\n").as_bytes(), &chunks].concat()
        }
    }
}

/// What a server of protocol `kind` sends, from its login on.
fn server_bytes(rng: &mut Rng, kind: usize) -> Vec<u8> {
    let answer = |exchange: Exchange| {
        let login: Vec<u8> = exchange.login.into_iter().flat_map(|(server, _)| server).collect();
        [login, exchange.reply].concat()
    };
    match kind {
        0 => answer(postgres(rng)),
        1 => answer(mysql(rng)),
        2 => answer(mongo(rng)),
        3 => [redis(rng).reply, redis(rng).reply].concat(),
        4 => {
            let hello = encode_message(RESPONSE, &Prelogin::replay_response().encode(), 512, 0);
            let login = login_reply("shop", 4096, 0x7400_0004);
            let rows = [login, done(0x10, 0xC1, 1)].map(|t| encode_message(RESPONSE, &t, 512, 0));
            [hello, rows.concat()].concat()
        }
        5 => b"INFO {}\r\nMSG _INBOX.1 1 2\r\nok\r\nPONG\r\n".to_vec(),
        6 => {
            let method = |class, id, args: &[u8]| amqp_codec::amqp_method(1, class, id, args);
            [method(20, 11, &[0; 4]), method(85, 11, &[]), amqp_codec::confirm_frame(1, 1, true)]
                .concat()
        }
        _ => {
            let layout = [("a".to_owned(), vec![0])];
            let versions = synth_api_versions(1, 0);
            let metadata = synth_metadata(1, 1, &["a".to_owned()], ("h", 1));
            [versions, metadata, encode_produce_response(1, 3, &layout, &[], (0, 0))].concat()
        }
    }
}

/// Changed bytes of the app, and in record mode of the server too, must end the connection or get
/// an answer. No proxy may panic, hang, or leave a call open.
async fn any_bytes(rng: &mut Rng) {
    let kind = rng.below(10);
    let sent = app_bytes(rng, kind);
    let sent = if rng.chance(20) { sent } else { mutate(rng, &sent) };
    let replays = kind > 7 || rng.chance(50);
    let mut answer = if replays { vec![] } else { server_bytes(rng, kind) };
    if rng.chance(50) {
        answer = mutate(rng, &answer);
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = listener.local_addr().unwrap().to_string();
    let server = async {
        send(listener.accept().await.unwrap().0, &answer, 0).await;
        // The connection of the app decides when this ends.
        std::future::pending::<()>().await;
    };
    let mode = if replays { Mode::Replay } else { Mode::Record { upstream, tls: None } };
    let (hub, split) = (Arc::default(), rng.below(sent.len() + 1));
    let client = async |socket| send(socket, &sent, split).await;
    let proxied = async {
        match kind {
            0 => run(PostgresProxy::new(mode), &hub, client).await,
            1 => run(MysqlProxy { mode }, &hub, client).await,
            2 => run(MongoProxy { mode }, &hub, client).await,
            3 => run(RedisProxy { mode }, &hub, client).await,
            4 => run(MssqlProxy { mode }, &hub, client).await,
            5 => run(NatsProxy { mode }, &hub, client).await,
            6 => run(AmqpProxy { mode }, &hub, client).await,
            7 => run(KafkaProxy { mode }, &hub, client).await,
            8 => run(QueueProxy::new(|t| format!("{:040x}", t.len())), &hub, client).await,
            _ => run(http_proxy(HttpMode::Replay, None), &hub, client).await,
        }
    };
    tokio::select! {
        _ = proxied => {}
        () = server => {}
    }
    assert_eq!(hub.settled_open_calls().await, 0);
    assert!(!replays || hub.effects().is_empty(), "replay records nothing");
}
