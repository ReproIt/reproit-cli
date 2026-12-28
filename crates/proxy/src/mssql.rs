//! The SQL Server proxy (TDS 7.4). Record negotiates plaintext with the app and, when the URL
//! asks for encryption, TLS with the server (the TLS handshake travels in PRELOGIN packets, see
//! `mssql_tls`). It records each `SQLBatch`, `sp_executesql` RPC, and transaction request with
//! its reply. Whatever it cannot follow (MARS, bulk load, SSPI, an app that wants TLS itself)
//! is relayed unchanged and unrecorded. Replay is in `mssql_replay`.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use reproit_record::{Body, Call, MssqlKind, Protocol, Reply};
use tokio::io::{AsyncRead, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::activity::within;
use crate::mssql_codec::{
    ATTENTION, DEFAULT_PACKET, ENCRYPT_NOT_SUP, ENCRYPT_OFF, ENCRYPT_ON, ENCRYPT_REQ, LOGIN7,
    Login7, LoginOutcome, Message, PRELOGIN, Prelogin, RESET_CONNECTION, RESPONSE, RPC, SQL_BATCH,
    TRANSACTION_MANAGER, encode_message, ends_with_attention, login_outcome, mssql_message,
};
use crate::mssql_prepared::{Handles, Statement, take_handle, unprepared};
use crate::mssql_request::{Prepared, Request, parse_request};
use crate::mssql_tls::TdsTls;
use crate::mssql_tx::tx_statement;
use crate::pg::relay_both;
use crate::pg_tx::{TxOwner, TxStatement};
use crate::pump::{Direction, Recorder, Step, pump_both, read_frame};
use crate::session::{MSSQL_JDBC_PING, Session};
use crate::{
    Attribution, Hub, Io, Mode, ProxyError, Stats, UpstreamTls, WireProxy, connect_upstream, lock,
    mssql_replay,
};

pub struct MssqlProxy {
    pub mode: Mode,
}

impl WireProxy for MssqlProxy {
    async fn handle(
        self: Arc<Self>,
        client: TcpStream,
        hub: Arc<dyn Hub>,
        stats: Arc<Stats>,
    ) -> std::io::Result<()> {
        match &self.mode {
            Mode::Record { upstream, tls } => {
                record(client, upstream, tls.as_deref(), hub, stats).await
            }
            Mode::Replay => mssql_replay::replay(client, hub, stats).await,
        }
    }
}

/// The `support` call that holds the server's login reply. It has no field of the login
/// message, so a capture never holds a user name or a password.
pub(crate) fn login_call() -> Call {
    Call::Mssql {
        kind: MssqlKind::Login,
        sql: String::new(),
        declared: String::new(),
        params: Vec::new(),
    }
}

/// One line on stderr, because a connection that is not recorded would otherwise be silent.
pub(crate) fn warn(why: &str) {
    eprintln!("reproit: mssql: {why}");
}

/// A message with the bytes it came from, so that a relay can send them on unchanged.
type Raw = (Message, Vec<u8>);

async fn read_message<R: AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
) -> Result<Option<Raw>, ProxyError> {
    read_frame(reader, buf, |bytes| {
        mssql_message(bytes).map(|found| found.map(|(m, used)| ((m, bytes[..used].to_vec()), used)))
    })
    .await
}

enum Handshake {
    Ready {
        server: Box<dyn Io>,
        login_reply: Vec<u8>,
    },
    /// Relay both ways without recording, for this reason.
    Relay {
        server: Box<dyn Io>,
        why: String,
    },
    Closed,
}

async fn record(
    mut client: TcpStream,
    upstream: &str,
    tls: Option<&UpstreamTls>,
    hub: Arc<dyn Hub>,
    stats: Arc<Stats>,
) -> std::io::Result<()> {
    let tcp = connect_upstream(upstream, &stats).await.map_err(std::io::Error::other)?;
    let rec = Arc::new(Recorder::new(Protocol::Mssql, hub, stats));
    let (mut cbuf, mut sbuf) = (Vec::new(), Vec::new());
    match handshake(&mut client, tcp, tls, &mut cbuf, &mut sbuf).await {
        Ok(Handshake::Ready { server, login_reply }) => {
            let reply = Reply::Mssql { wire: Body::from_bytes(&login_reply) };
            rec.record(Attribution::Dropped, login_call(), reply, true);
            let shared = Arc::new(Shared::default());
            let mut up = Requests {
                rec: Arc::clone(&rec),
                shared: Arc::clone(&shared),
                session: Session::default(),
                tx: TxOwner::default(),
            };
            let mut down = Replies { rec: Arc::clone(&rec), shared };
            pump_both(client, server, (cbuf, sbuf), (&mut up, &mut down), &rec).await
        }
        Ok(Handshake::Relay { server, why }) => {
            rec.stop(&why);
            relay_both(client, server, &cbuf, &sbuf, Some(&rec)).await
        }
        Ok(Handshake::Closed) => Ok(()),
        Err(err) => {
            rec.stats.warn_connect(upstream, &err);
            Err(std::io::Error::other(err))
        }
    }
}

/// Negotiates with the app and the server, forwards LOGIN7, and reads the login reply.
async fn handshake(
    client: &mut TcpStream,
    mut tcp: TcpStream,
    tls: Option<&UpstreamTls>,
    cbuf: &mut Vec<u8>,
    sbuf: &mut Vec<u8>,
) -> Result<Handshake, ProxyError> {
    // Before the server has seen anything, a raw relay would send the app's plaintext to a
    // server that the URL says needs TLS. So with TLS configured, these cases are errors.
    let early = |tcp: TcpStream, why: String| match tls {
        Some(_) => Err(ProxyError::Tls(format!("{why}, and the URL asks for TLS upstream"))),
        None => Ok(Handshake::Relay { server: Box::new(tcp), why }),
    };
    let hello = match read_message(client, cbuf).await {
        Ok(Some(hello)) => hello,
        Ok(None) => return Ok(Handshake::Closed),
        Err(err) => return early(tcp, err.to_string()),
    };
    let mut prelogin = match client_prelogin(&hello.0) {
        Ok(prelogin) => prelogin,
        Err(why) => {
            cbuf.splice(0..0, hello.1);
            return early(tcp, why);
        }
    };
    prelogin.set_encryption(if tls.is_some() { ENCRYPT_ON } else { ENCRYPT_NOT_SUP });
    prelogin.clear_mars();
    tcp.write_all(&encode_message(PRELOGIN, &prelogin.encode(), DEFAULT_PACKET, 0)).await?;
    let Some((answer, _)) = within(read_message(&mut tcp, sbuf)).await? else {
        warn("the server closed the connection during PRELOGIN");
        return Ok(Handshake::Closed);
    };
    let mut answer = server_prelogin(&answer, tls.is_some())?;
    let server: Box<dyn Io> = match tls {
        Some(tls) => {
            let mut stream = within(tls.connect(TdsTls::new(tcp))).await?;
            stream.flush().await?;
            stream.get_mut().0.wrap_off();
            Box::new(stream)
        }
        None => Box::new(tcp),
    };
    answer.set_encryption(ENCRYPT_NOT_SUP);
    answer.clear_mars();
    client.write_all(&encode_message(RESPONSE, &answer.encode(), DEFAULT_PACKET, 0)).await?;
    login(client, server, cbuf, sbuf).await
}

/// The app's PRELOGIN, or the reason that the proxy cannot follow this connection.
fn client_prelogin(message: &Message) -> Result<Prelogin, String> {
    if message.kind != PRELOGIN {
        return Err("the first message is not PRELOGIN".to_owned());
    }
    let prelogin = Prelogin::parse(&message.payload).map_err(|e| e.to_string())?;
    match prelogin.encryption() {
        Some(ENCRYPT_OFF | ENCRYPT_NOT_SUP) if !prelogin.wants_mars() => Ok(prelogin),
        Some(ENCRYPT_OFF | ENCRYPT_NOT_SUP) => Err("the app asked for MARS".to_owned()),
        _ => Err("the app asked for TLS (set Encrypt=False toward the proxy)".to_owned()),
    }
}

fn server_prelogin(message: &Message, tls: bool) -> Result<Prelogin, ProxyError> {
    if message.kind != RESPONSE {
        return Err(ProxyError::Malformed("mssql prelogin reply"));
    }
    let prelogin = Prelogin::parse(&message.payload)?;
    match (prelogin.encryption(), tls) {
        (Some(ENCRYPT_ON | ENCRYPT_REQ), true) | (Some(ENCRYPT_NOT_SUP), false) => Ok(prelogin),
        (_, true) => Err(ProxyError::Unsupported("the server does not offer TLS")),
        (_, false) => Err(ProxyError::Unsupported(
            "the server needs TLS: add Encrypt=True to the connection string, so that the \
             proxy opens TLS to it",
        )),
    }
}

async fn login(
    client: &mut TcpStream,
    mut server: Box<dyn Io>,
    cbuf: &mut Vec<u8>,
    sbuf: &mut Vec<u8>,
) -> Result<Handshake, ProxyError> {
    let relay = |server, why: &str| Ok(Handshake::Relay { server, why: why.to_owned() });
    let first = match read_message(client, cbuf).await {
        Ok(Some(first)) => first,
        Ok(None) => return Ok(Handshake::Closed),
        Err(err) => return relay(server, &err.to_string()),
    };
    // Only the fields that the proxy needs are read, and the message goes on as it came.
    let usable = first.0.kind == LOGIN7
        && Login7::parse(&first.0.payload).is_ok_and(|login| !login.multi_round);
    if !usable {
        cbuf.splice(0..0, first.1);
        return relay(server, "the login uses SSPI, federated authentication, or is not LOGIN7");
    }
    server.write_all(&first.1).await?;
    let Some((reply, raw)) = within(read_message(&mut server, sbuf)).await? else {
        warn("the server closed the connection during login");
        return Ok(Handshake::Closed);
    };
    client.write_all(&raw).await?;
    match login_outcome(&reply.payload) {
        LoginOutcome::Accepted => Ok(Handshake::Ready { server, login_reply: reply.payload }),
        LoginOutcome::Refused => {
            warn("the server refused the login");
            Ok(Handshake::Closed)
        }
        LoginOutcome::Continues => relay(server, "the login needs more than one round trip"),
    }
}

/// Attentions that the app sent and the server has not acknowledged, and how many replies the
/// proxy skipped for them.
#[derive(Default)]
struct Shared {
    handles: Mutex<Handles>,
    /// The statement of a `sp_prepexec` whose reply has not come. A connection without MARS
    /// has one request at a time, so it is the next reply.
    preparing: Mutex<Option<Statement>>,
    attentions: AtomicU32,
    skipped: AtomicU32,
}

/// The most replies that a cancelled call may leave before the proxy gives up on pairing.
const MAX_SKIPPED: u32 = 8;

/// Client to server: queues the call of each request, and forwards it without its tag.
struct Requests {
    rec: Arc<Recorder>,
    shared: Arc<Shared>,
    session: Session,
    tx: TxOwner,
}

impl Requests {
    /// Queues the call of `request` for the op that its tag names. A transaction statement
    /// without a tag goes to the op that owns the transaction, as for Postgres.
    fn push(&mut self, mut request: Request, reset: bool) -> Result<(), ProxyError> {
        if let Some(handles) = unprepared(&request) {
            let mut known = lock(&self.shared.handles);
            for handle in handles {
                known.remove(handle);
            }
            // Its reply is paired and not recorded.
            return self.rec.push(None, None, false);
        }
        lock(&self.shared.handles).resolve(&mut request)?;
        if let Some(Prepared::Prepare { old }) = request.prepared {
            lock(&self.shared.handles).remove(old);
            *lock(&self.shared.preparing) = Statement::of(&request);
        }
        let Request { call, tag, .. } = request;
        let resets = matches!(&call, Call::Mssql { kind: MssqlKind::Rpc, sql, .. }
            if sql.eq_ignore_ascii_case("sp_reset_connection"));
        if reset || resets {
            self.tx.forget();
        }
        let tx = tx_statement(&call);
        let session = matches!(&call, Call::Mssql { kind, sql, params, .. }
            if matches!(kind, MssqlKind::Batch | MssqlKind::Executesql)
                && params.is_empty()
                && (self.session.is_support(sql, &[], tag.is_some())
                    || tag.is_none() && sql == MSSQL_JDBC_PING));
        if !session
            && tx.is_none()
            && !matches!(&call, Call::Mssql { kind, .. }
            if *kind == MssqlKind::Transaction)
        {
            self.session.ran_app_sql();
        }
        let (tag, unowned) = self.tx.own(tx.map(|(statement, _)| statement), tag);
        if matches!(tx, Some((TxStatement::Commit | TxStatement::Rollback, _))) {
            self.tx.forget();
        }
        // A name can hold a value of the request, so such a call is never support.
        let support = session || unowned && tx.is_some_and(|(_, plain)| plain);
        self.rec.push(Some(call), tag.as_ref(), support)
    }
}

impl Direction for Requests {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let Some((message, used)) = mssql_message(buf).inspect_err(log)? else {
            return Ok(Step::More);
        };
        match message.kind {
            ATTENTION => {
                self.shared.attentions.fetch_add(1, Ordering::AcqRel);
            }
            SQL_BATCH | RPC | TRANSACTION_MANAGER => {
                let mut request = parse_request(message.kind, &message.payload).inspect_err(log)?;
                let rewritten = request.rewritten.take();
                self.push(request, message.reset_bits & RESET_CONNECTION != 0)?;
                if let Some(payload) = rewritten {
                    let packets = encode_message(
                        message.kind,
                        &payload,
                        message.packet_len,
                        message.reset_bits,
                    );
                    out.extend(packets);
                    return Ok(Step::Consumed(used));
                }
            }
            _ => return Err(ProxyError::Unsupported("mssql packet type")).inspect_err(log),
        }
        out.extend_from_slice(&buf[..used]);
        Ok(Step::Consumed(used))
    }
}

fn log(err: &ProxyError) {
    warn(&format!("{err}, so this connection is relayed without recording"));
}

/// Server to client: forwards each reply and records it against the oldest pending call.
struct Replies {
    rec: Arc<Recorder>,
    shared: Arc<Shared>,
}

impl Direction for Replies {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let Some((message, used)) = mssql_message(buf).inspect_err(log)? else {
            return Ok(Step::More);
        };
        if message.kind != RESPONSE {
            return Err(ProxyError::Malformed("mssql reply type")).inspect_err(log);
        }
        let preparing = lock(&self.shared.preparing).take();
        // A `DONE` with the attention bit answers a cancel. It is dropped even if this task read
        // it before the other one counted the `Attention`, because a server sends it for no
        // other reason.
        if ends_with_attention(&message.payload) {
            self.rec.give_up();
            let _ = self
                .shared
                .attentions
                .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1));
            self.shared.skipped.store(0, Ordering::Release);
        } else if self.shared.attentions.load(Ordering::Acquire) > 0 {
            // The app cancelled the call, so its reply is cut short and not worth keeping.
            self.rec.give_up();
            if self.shared.skipped.fetch_add(1, Ordering::AcqRel) >= MAX_SKIPPED {
                return Err(ProxyError::Unsupported("mssql attention without an answer"))
                    .inspect_err(log);
            }
        } else {
            let mut payload = message.payload;
            if let Some(statement) = preparing
                && let Some(handle) = take_handle(&mut payload)
            {
                lock(&self.shared.handles).insert(handle, statement).inspect_err(log)?;
            }
            let wire = Body::from_bytes(&payload);
            self.rec.finish(Reply::Mssql { wire }).inspect_err(log)?;
        }
        out.extend_from_slice(&buf[..used]);
        Ok(Step::Consumed(used))
    }
}
