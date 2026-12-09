//! A test-only replay server for the SDK tests in `sdk-ts/test`. It serves
//! one capture with the engine's `ReplayServer`, as `reproit check` does,
//! and prints what the app sent, so a test can drive seeded replay and
//! concurrent runs before the CLI has them.
//!
//! Usage: `replay_server SOCKET TOKEN CAPTURE serial|together [STORE=HOST:PORT ...]`
//!
//! Each `STORE=HOST:PORT` forwards the seeded streams of that store to a
//! server, as the CLI does (decision 338).
//!
//! It prints `ready` when the socket listens. Then it runs the prefix and the
//! target: one at a time (`serial`), or all started at once (`together`).
//! Started together, live state calls keep their recorded order, as in
//! `reproit check`. It prints one JSON line per outcome, `{"id", "status"}`,
//! and at the end `{"seeded": [...], "divergence": ..., "stalled": ...,
//! "fault": ..., "forwarded": {store: count}}`.

use std::collections::HashMap;
use std::io::Write as _;
use std::net::TcpStream;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reproit_engine::bridge::{Limit, Store, pipe};
use reproit_engine::matcher::Matcher;
use reproit_engine::serve::ReplayServer;
use reproit_engine::turns::Turns;
use reproit_record::encode::decode_capture;
use serde_json::json;

const WAIT: Duration = Duration::from_secs(30);

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let [_, socket, token, capture, how, stores @ ..] = args.as_slice() else {
        return Err(
            "usage: replay_server SOCKET TOKEN CAPTURE serial|together [STORE=HOST:PORT ...]"
                .into(),
        );
    };
    let capture = decode_capture(&std::fs::read(capture)?)?;
    let server = ReplayServer::bind(Path::new(socket), token.clone(), Matcher::new(&capture))?;
    let forwarded = forward(&server, stores)?;
    let mut out = std::io::stdout();
    writeln!(out, "ready")?;
    out.flush()?;
    let mut control = server.accept_control(WAIT)?;
    let operations: Vec<_> = capture.prefix.iter().chain([&capture.target]).collect();
    let mut outcomes = Vec::new();
    if how == "together" {
        server.keep_order(Turns::of(&operations).order());
        for operation in &operations {
            control.start(operation)?;
        }
        for _ in &operations {
            let (id, ran) = control.next_outcome(WAIT)?;
            server.finished(&id);
            outcomes.push((id, ran));
        }
    } else {
        for operation in &operations {
            outcomes.push((operation.id.clone(), control.run(operation, WAIT)?));
        }
    }
    for (id, ran) in outcomes {
        writeln!(out, "{}", json!({"id": id, "status": ran.outcome.status}))?;
    }
    let seeded = server.seeded_calls();
    let calls: Vec<_> = (seeded.calls.iter())
        .map(|c| json!({"operation_id": c.operation_id, "seq": c.seq, "call": c.call, "result": c.result}))
        .collect();
    writeln!(
        out,
        "{}",
        json!({"seeded": calls, "divergence": server.divergence_since(0).map(|d| d.reason),
            "stalled": seeded.stalled, "fault": seeded.fault, "forwarded": *forwarded.lock().unwrap()})
    )?;
    control.shutdown();
    Ok(())
}

/// Streams forwarded per store.
type Forwarded = Arc<Mutex<HashMap<&'static str, usize>>>;

/// Forwards each seeded stream to the server of its store, as the CLI does.
fn forward(
    server: &ReplayServer,
    stores: &[String],
) -> Result<Forwarded, Box<dyn std::error::Error>> {
    let mut to = HashMap::new();
    for given in stores {
        let (store, address) = given.split_once('=').ok_or("STORE=HOST:PORT")?;
        let store: Store = serde_json::from_value(json!(store))?;
        to.insert(store, (address.to_owned(), Limit::default()));
    }
    let forwarded = Forwarded::default();
    let counted = Arc::clone(&forwarded);
    server.forward_seeded(Box::new(move |store, app, fault| {
        *counted.lock().unwrap().entry(store.name()).or_default() += 1;
        let Some((address, limit)) = to.get(&store) else {
            return fault.record(format!("no server for {}", store.name()));
        };
        let piped = (TcpStream::connect(address), limit.take());
        if let (Ok(server), Some(slot)) = piped {
            _ = pipe(app, server, slot, None);
        } else {
            fault.record(format!("cannot forward a {} stream", store.name()));
        }
    }));
    Ok(forwarded)
}
