//! The app of a plan, on a thread of the test or as a process that `reproit` starts.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::mpsc::Receiver;

use reproit_engine::{Control, QueueHub, Replayer};
use reproit_proxy::Hub;
use reproit_record::{Call, HttpRequest, OpId, Outcome, Ticks, TraceLink};
use serde_json::json;

use crate::answer::Fate;
use crate::common::{Shim, app_port, read_head};
use crate::plan::{Plan, path};

/// What the app reaches: its shim and the replay proxies.
pub trait Engine {
    fn start(&mut self);
    fn call(&mut self, call: &Call);
    fn read_queue(&mut self);
    fn end(&mut self, outcome: Outcome);
}

/// The engine in this process, called as the control server and the proxies call it.
pub struct Direct {
    pub replayer: Arc<Replayer>,
    pub queue: Arc<QueueHub>,
    pub op: OpId,
    pub request: HttpRequest,
}

impl Engine for Direct {
    fn start(&mut self) {
        self.replayer.start(self.op.clone(), self.request.clone(), TraceLink::default());
    }

    fn call(&mut self, call: &Call) {
        self.replayer.replay(call);
    }

    fn read_queue(&mut self) {
        self.queue.queue_read("BLPOP");
    }

    fn end(&mut self, outcome: Outcome) {
        self.replayer.end(self.op.clone(), outcome, Ticks::default());
    }
}

/// The real control server and HTTP proxy of `reproit`.
struct Wire(Shim);

impl Engine for Wire {
    fn start(&mut self) {
        let req = json!({"method": "GET", "target": "/x", "headers": [], "body": {"text": ""}});
        self.0.frame(&json!({"id": 2, "t": "start", "op": "op", "req": req}));
    }

    fn call(&mut self, call: &Call) {
        let Call::Http { method, .. } = call else { unreachable!("HTTP calls only") };
        let proxy = std::env::var("HTTP_PROXY").unwrap();
        let mut stream = TcpStream::connect(proxy.trim_start_matches("http://")).unwrap();
        let line = format!("{method} http://api.test{} HTTP/1.1", path(call));
        let headers = "host: api.test\r\ncontent-length: 0\r\nconnection: close";
        write!(stream, "{line}\r\n{headers}\r\n\r\n").unwrap();
        let _ = stream.read_to_end(&mut Vec::new());
    }

    fn read_queue(&mut self) {
        unreachable!("the plans of the process path read no queue");
    }

    fn end(&mut self, outcome: Outcome) {
        self.0.frame(&json!({"id": 3, "t": "end", "op": "op", "outcome": outcome, "ticks": {}}));
    }
}

fn request(plan: &Plan, engine: &mut dyn Engine) {
    engine.start();
    plan.calls.iter().for_each(|call| engine.call(call));
    if plan.reads_queue {
        engine.read_queue();
    }
}

/// Handles one request that another service made. Replay sees only what the shim says.
pub fn hop(plan: &Plan, engine: &mut dyn Engine) {
    plan.boot.iter().for_each(|call| engine.call(call));
    if plan.hop == Some(true) {
        request(plan, engine);
        plan.end.clone().into_iter().for_each(|end| engine.end(end));
    }
}

/// Handles the request on `stream`, whose head is read, and returns the stream if it must stay
/// open. The client can be gone, as after a timeout, and the app then goes on. A short timeout can
/// even pass before the app sees a `stream`.
fn answer(
    plan: &Plan,
    engine: &mut dyn Engine,
    mut stream: Option<TcpStream>,
) -> Option<TcpStream> {
    request(plan, engine);
    let end = |engine: &mut dyn Engine| {
        plan.end.clone().into_iter().for_each(|end| engine.end(end));
    };
    if plan.end_first {
        end(engine);
    }
    if let Some(stream) = &mut stream {
        let _ = stream.write_all(plan.answer.sent());
    }
    let open = match plan.answer.fate {
        Fate::Whole | Fate::Cut(_) => None,
        Fate::Hang(_) => stream,
        Fate::Reset(_) => {
            if let Some(stream) = stream {
                stream.set_nonblocking(true).unwrap();
                tokio::net::TcpStream::from_std(stream).unwrap().set_zero_linger().unwrap();
            }
            None
        }
    };
    if !plan.end_first {
        end(engine);
    }
    open
}

/// The app on a thread. It keeps a hung connection open until `finished` says that replay is over.
pub fn serve(
    plan: &Plan,
    engine: &mut dyn Engine,
    listener: &TcpListener,
    finished: &Receiver<()>,
) {
    plan.boot.iter().for_each(|call| engine.call(call));
    let mut stream = crate::accept(listener, finished);
    // The head is empty when the replay timed out before it sent the request.
    if let Some(stream) = &mut stream {
        read_head(stream);
    }
    let open = answer(plan, engine, stream);
    let _ = finished.recv();
    drop(open);
}

/// The app as a process, until `reproit` kills it.
pub fn run_process(plan: &Plan) {
    let mut engine = Wire(Shim::connect(&std::env::var("REPROIT_CONTROL").unwrap()));
    plan.boot.iter().for_each(|call| engine.call(call));
    let listener = TcpListener::bind(("127.0.0.1", app_port())).unwrap();
    let mut open = Vec::new();
    for stream in listener.incoming() {
        let mut stream = stream.unwrap();
        // The readiness probe sends nothing.
        if !read_head(&mut stream).is_empty() {
            open.push(answer(plan, &mut engine, Some(stream)));
        }
    }
}
