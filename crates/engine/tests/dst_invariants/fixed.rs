//! Fixed schedules of the bugs that a seed found. A seed changes its meaning with the generator.

use std::sync::Arc;
use std::time::Duration;

use reproit_engine::{Cipher, Control, Recorder, Redactor, Sink, Store};
use reproit_proxy::Hub;
use reproit_record::{
    Body, Call, Effect, HttpRequest, HttpResponse, Limits, OpId, Outcome, Protocol, Reply, Ticks,
    TraceLink,
};

use crate::{Folder, dst_op};

/// Seed 75: the calls of the request fit, and the startup call then makes the sample too large.
#[tokio::test]
async fn a_sample_over_the_limit_counts_as_no_drop() {
    let folder = Folder::new();
    let store = Arc::new(Store::new(Sink::Local { dir: folder.0.clone() }, Cipher::generate()));
    let limits = Limits { max_effects: 1, ..Limits::DEFAULT };
    let recorder = Recorder::new(store, Redactor::new(&[], &[]), limits);
    recorder.set_sample_success(Duration::from_secs(3_600));
    let call = |tag: Option<OpId>| {
        let args = vec![Body::Text("PING".to_owned())];
        let effect = Effect::new(Call::Redis { args }, Reply::Redis { wire: Body::default() });
        recorder.record(recorder.attribute(Protocol::Redis, tag.as_ref()), effect, false);
    };
    call(None);
    for (status, drops) in [(200, 0), (500, 1)] {
        let (method, target) = ("GET".to_owned(), "/x".to_owned());
        let request = HttpRequest { method, target, headers: vec![], body: Body::default() };
        recorder.start(dst_op(0), request, TraceLink::default());
        call(Some(dst_op(0)));
        let response = HttpResponse { status, headers: vec![], body: Body::default() };
        let outcome = Outcome { response: Some(response), ..Outcome::new(status, None) };
        recorder.end(dst_op(0), outcome, Ticks::default());
        recorder.flush().await;
        let stats = recorder.stats();
        assert_eq!((stats.captures, stats.dropped_too_large), (0, drops), "status {status}");
    }
}
