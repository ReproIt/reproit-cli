//! The MySQL proxy. Record relays the greeting and authentication, then pumps commands
//! (without tags) and replies. Replay is in `mysql_replay`.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use reproit_record::{Body, Call, Protocol, Reply};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

use crate::mysql_codec::{
    CLIENT_DEPRECATE_EOF, CLIENT_PROTOCOL_41, CLIENT_SSL, Command, LAST_PREPARED, MAX_STATEMENTS,
    Packet, ReplyCut, Statement, UNMASKABLE_CAPS, client_caps, command_call, encode_packet,
    mask_response, mysql_command, mysql_packet, prepare_ok, rewrite_greeting,
};
use crate::pg::relay_both;
use crate::pg_tx::{TxOwner, TxStatement};
use crate::pump::{Direction, Recorder, Step, pump_both, read_frame, reason};
use crate::session::{Session, has_comment_value, has_literal};
use crate::{Attribution, Hub, Io, Mode, ProxyError, Stats, UpstreamTls, WireProxy, check_size};
use crate::{connect_upstream, handshake, lock, mysql_replay};

pub struct MysqlProxy {
    pub mode: Mode,
}

impl WireProxy for MysqlProxy {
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
            Mode::Replay => mysql_replay::replay(client, hub, stats).await,
        }
    }
}

/// The `support` call that holds the greeting, which replay gives to every connection.
pub(crate) fn greeting_call() -> Call {
    Call::Mysql { sql: String::new(), params: Vec::new(), execute: false }
}

async fn record(
    mut client: TcpStream,
    upstream: &str,
    tls: Option<&UpstreamTls>,
    hub: Arc<dyn Hub>,
    stats: Arc<Stats>,
) -> std::io::Result<()> {
    let mut tcp = connect_upstream(upstream, &stats).await.map_err(std::io::Error::other)?;
    let rec = Arc::new(Recorder::new(Protocol::Mysql, hub, stats));
    let (mut cbuf, mut sbuf) = (Vec::new(), Vec::new());
    let (greeting, server_caps, response) =
        match greet(&mut client, &mut tcp, &mut cbuf, &mut sbuf).await {
            Ok(Some(hello)) => hello,
            Ok(None) => return Ok(()),
            // With TLS upstream, a raw relay would send the app's credentials in plaintext.
            Err(err) if tls.is_some() => return Err(std::io::Error::other(err)),
            Err(err) => {
                rec.stop(reason(&err));
                return relay_both(client, Box::new(tcp), &cbuf, &sbuf, Some(&rec)).await;
            }
        };
    let seq = response.seq;
    // With TLS: an `SSLRequest` (the first 32 bytes of the response with the TLS flag), the TLS
    // handshake, then the response. The server sees one more sequence ID than the app.
    let (mut server, shift): (Box<dyn Io>, u8) = if let Some(tls) = tls {
        let mut payload = response.payload.clone();
        let caps = client_caps(&payload) | CLIENT_SSL;
        payload[..4].copy_from_slice(&caps.to_le_bytes());
        tcp.write_all(&encode_packet(seq, &payload[..32])).await?;
        let stream = handshake(upstream, &rec.stats, tls.connect(tcp)).await;
        let mut stream = stream.map_err(std::io::Error::other)?;
        stream.write_all(&encode_packet(seq.wrapping_add(1), &payload)).await?;
        (Box::new(stream), 1)
    } else {
        tcp.write_all(&encode_packet(seq, &response.payload)).await?;
        (Box::new(tcp), 0)
    };
    match relay_auth(&mut client, &mut server, &mut cbuf, &mut sbuf, shift).await {
        Ok(true) => {
            let reply = Reply::Mysql { wire: Body::from_bytes(&greeting) };
            rec.record(Attribution::Dropped, greeting_call(), reply, true);
        }
        // Authentication failed or a side closed: nothing to record.
        Ok(false) => return relay_both(client, server, &cbuf, &sbuf, None).await,
        // With TLS the two sides use different sequence IDs, so a raw relay cannot work.
        Err(err) if shift != 0 => return Err(std::io::Error::other(err)),
        Err(err) => {
            rec.stop(reason(&err));
            return relay_both(client, server, &cbuf, &sbuf, Some(&rec)).await;
        }
    }
    let eof = client_caps(&response.payload) & server_caps & CLIENT_DEPRECATE_EOF != 0;
    let shared = Arc::new(Shared::default());
    let mut up = Commands {
        rec: Arc::clone(&rec),
        shared: Arc::clone(&shared),
        tx: TxOwner::default(),
        session: Session::default(),
        count: 0,
    };
    let mut down = Replies { rec: Arc::clone(&rec), shared, eof, current: None, wire: vec![] };
    pump_both(client, server, (cbuf, sbuf), (&mut up, &mut down), &rec).await
}

/// Relays the greeting and reads the app's handshake response. On an error the packet goes
/// back in its buffer, so that a raw relay loses no bytes.
async fn greet(
    client: &mut TcpStream,
    server: &mut TcpStream,
    cbuf: &mut Vec<u8>,
    sbuf: &mut Vec<u8>,
) -> Result<Option<(Vec<u8>, u32, Packet)>, ProxyError> {
    let Some(greeting) = read_frame(server, sbuf, mysql_packet).await? else { return Ok(None) };
    let (payload, server_caps) = rewrite_greeting(&greeting.payload).inspect_err(|_| {
        sbuf.splice(0..0, encode_packet(greeting.seq, &greeting.payload));
    })?;
    let greeting = encode_packet(greeting.seq, &payload);
    client.write_all(&greeting).await?;
    let Some(response) = read_frame(client, cbuf, mysql_packet).await? else { return Ok(None) };
    // TLS and compression change the stream after the handshake, so an app that sets them
    // anyway, or a pre-4.1 client, is relayed unchanged. That is consistent: both sides agree.
    let caps = client_caps(&response.payload);
    if caps & UNMASKABLE_CAPS != 0 || caps & CLIENT_PROTOCOL_41 == 0 || response.payload.len() < 32
    {
        cbuf.splice(0..0, encode_packet(response.seq, &response.payload));
        return Err(ProxyError::Unsupported("mysql handshake response"));
    }
    // The app saw a greeting without the other cleared flags, but some drivers (mysql2) set
    // them anyway. Relaying them would make the server use features the app does not expect.
    let response = mask_response(response);
    Ok(Some((greeting, server_caps, response)))
}

/// Relays authentication (auth switch, `caching_sha2_password`) until OK (true) or ERR
/// (false). `shift` is the sequence ID offset that TLS adds upstream.
async fn relay_auth(
    client: &mut TcpStream,
    server: &mut Box<dyn Io>,
    cbuf: &mut Vec<u8>,
    sbuf: &mut Vec<u8>,
    shift: u8,
) -> Result<bool, ProxyError> {
    for _ in 0..16 {
        let Some(packet) = read_frame(server, sbuf, mysql_packet).await? else { return Ok(false) };
        client.write_all(&encode_packet(packet.seq.wrapping_sub(shift), &packet.payload)).await?;
        match packet.payload.as_slice() {
            [0x00, ..] => return Ok(true),
            [0xFF, ..] => return Ok(false),
            [0x01, 0x03] => {} // Fast authentication passed: OK follows.
            // Auth switch or more auth data: the app answers.
            [0x01 | 0xFE, ..] => {
                let Some(answer) = read_frame(client, cbuf, mysql_packet).await? else {
                    return Ok(false);
                };
                let answer = encode_packet(answer.seq.wrapping_add(shift), &answer.payload);
                server.write_all(&answer).await?;
            }
            _ => return Err(ProxyError::Unsupported("mysql authentication packet")),
        }
    }
    // Bounded, so that a broken server cannot loop forever.
    Err(ProxyError::Unsupported("mysql authentication is too long"))
}

/// One entry per pending reply (`Some` for a prepare, whose reply has the statement ID), and
/// the prepared statements by ID.
#[derive(Default)]
struct Shared {
    expect: Mutex<VecDeque<Option<Statement>>>,
    stmts: Mutex<HashMap<u32, Statement>>,
}

/// Client to server: forwards each command without its tag and queues its call.
struct Commands {
    rec: Arc<Recorder>,
    shared: Arc<Shared>,
    tx: TxOwner,
    session: Session,
    /// The commands that the app sent on this connection.
    count: u64,
}

/// The commands that must pass without a use of a tagged statement before the proxy may close
/// it. The app can hold a statement of an ended op, and it then uses it more often than this.
const IDLE_COMMANDS: u64 = 64;

impl Commands {
    /// Closes the statements of `sql` that ended ops left on the server. Each op tags its SQL,
    /// so a driver that caches statements by their text (mysql2 keeps 16,000) prepares one for
    /// each op and never uses it again. The server then runs out of statements
    /// (`max_prepared_stmt_count`) and fails the app. A close has no reply, and the server ignores
    /// a second one from the driver.
    fn close_stale(&self, sql: &str, out: &mut Vec<u8>) {
        let mut stmts = lock(&self.shared.stmts);
        stmts.retain(|&id, stmt| {
            let stale = id != LAST_PREPARED
                && stmt.sql == sql
                && self.count - stmt.used > IDLE_COMMANDS
                && stmt.tag.as_ref().is_some_and(|op| !self.rec.is_open(op));
            if stale {
                out.extend(encode_packet(0, &[&[0x19][..], &id.to_le_bytes()].concat()));
            }
            !stale
        });
    }
}

impl Direction for Commands {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let Some((packet, used)) = mysql_packet(buf)? else { return Ok(Step::More) };
        // A packet in the middle of a command, such as a LOAD DATA LOCAL file.
        if packet.seq != 0 {
            return Err(ProxyError::Unsupported("mysql packet outside a command"));
        }
        let command = mysql_command(&packet.payload)?;
        let (call, tag, stripped) =
            command_call(command, &packet.payload, &mut lock(&self.shared.stmts))?;
        self.count += 1;
        if let Command::Execute(id) = command
            && let Some(stmt) = lock(&self.shared.stmts).get_mut(&id)
        {
            stmt.used = self.count;
        }
        let tx = match &call {
            Some(Call::Mysql { sql, params, execute: true }) if params.is_empty() => {
                TxStatement::of_sql(sql)
            }
            _ => None,
        };
        let (tag, unowned) = self.tx.own(tx, tag);
        // Close and Quit get no reply, so nothing waits for one. A prepare without a value is
        // reusable, as a Postgres prepare-only round trip is, and its executes get its tag.
        if !matches!(command, Command::Close(_) | Command::Quit) {
            let stmt = |sql: &String| Statement {
                sql: sql.clone(),
                tag: tag.clone(),
                used: self.count,
                ..Default::default()
            };
            let expect = match &call {
                Some(Call::Mysql { sql, execute: false, .. }) => Some(stmt(sql)),
                _ => None,
            };
            let mut support = unowned;
            if let Some(Call::Mysql { sql, params, execute }) = &call {
                support &= !has_comment_value(sql);
                support |= self.session.is_support(sql, params, tag.is_some());
                if *execute && !support && tx.is_none() {
                    self.session.ran_app_sql();
                }
                // The SQL of a prepare can hold a value of the request.
                support |= !execute && !has_literal(sql, true);
            }
            if let Some(Statement { sql, tag: Some(_), .. }) = &expect {
                self.close_stale(sql, out);
            }
            self.rec.push(call, tag.as_ref(), support)?;
            lock(&self.shared.expect).push_back(expect);
        }
        match stripped {
            Some(payload) => out.extend(encode_packet(0, &payload)),
            None => out.extend_from_slice(&buf[..used]),
        }
        Ok(Step::Consumed(used))
    }
}

/// Server to client: forwards each packet at once, and records the reply at its last packet.
struct Replies {
    rec: Arc<Recorder>,
    shared: Arc<Shared>,
    eof: bool,
    current: Option<(ReplyCut, Option<Statement>)>,
    wire: Vec<u8>,
}

impl Direction for Replies {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let Some((packet, used)) = mysql_packet(buf)? else { return Ok(Step::More) };
        check_size(self.wire.len() + used)?;
        if self.current.is_none() {
            let expect = lock(&self.shared.expect).pop_front();
            // The server says why it closes (`wait_timeout`, a client that left without
            // `COM_QUIT`). This `ERR` answers no command, so no call misses its record.
            if expect.is_none() && packet.seq == 0 && packet.payload.first() == Some(&0xFF) {
                out.extend_from_slice(&buf[..used]);
                return Ok(Step::Consumed(used));
            }
            let expect = expect.ok_or(ProxyError::Unsupported("mysql reply to nothing"))?;
            self.current = Some((ReplyCut::new(expect.is_some(), self.eof), expect));
        }
        let Some((cut, expect)) = &mut self.current else { return Ok(Step::More) };
        let done = cut.feed(&packet.payload)?;
        if let Some(stmt) = expect.take_if(|_| packet.payload[0] == 0) {
            let (id, _, param_count) = prepare_ok(&packet.payload)?;
            let mut stmts = lock(&self.shared.stmts);
            if stmts.len() >= MAX_STATEMENTS {
                return Err(ProxyError::Unsupported("too many mysql prepared statements"));
            }
            // An execute that did not wait for this reply has already sent the types.
            let last = stmts.get(&LAST_PREPARED).filter(|last| last.sql == stmt.sql);
            let types = last.map(|last| last.types.clone()).unwrap_or_default();
            stmts.insert(id, Statement { param_count, types, ..stmt });
        }
        self.wire.extend_from_slice(&buf[..used]);
        if done {
            self.current = None;
            let wire = Body::from_bytes(&std::mem::take(&mut self.wire));
            self.rec.finish(Reply::Mysql { wire })?;
        }
        out.extend_from_slice(&buf[..used]);
        Ok(Step::Consumed(used))
    }
}
