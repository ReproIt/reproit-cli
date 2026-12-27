//! Replays a capture against the real `Replayer`, as the shim and the proxies would.

use std::collections::BTreeMap;

use reproit_engine::{Control, Replayer};
use reproit_proxy::{Hub, Replayed};
use reproit_record::{Call, Capture, Effect, EngineMsg, Outcome, Ticks, TraceLink};

use crate::dst::Rng;

fn is_prepare(call: &Call) -> bool {
    matches!(call, Call::Postgres { steps } if steps.iter().all(|step| !step.execute))
}

/// Makes the calls of `effects` in a random order. Each must get the reply that was recorded for
/// it, and equal calls get theirs in recorded order.
fn serve(rng: &mut Rng, replayer: &Replayer, effects: &[Effect]) {
    let mut order: Vec<&Call> = effects.iter().map(|effect| &effect.call).collect();
    rng.shuffle(&mut order);
    let mut left: Vec<&Effect> = effects.iter().collect();
    for call in order {
        let next = left.iter().position(|effect| effect.call == *call).unwrap();
        let want = Replayed::Recorded(left.remove(next).reply.clone());
        assert_eq!(replayer.replay(call), Some(want), "{call:?}");
    }
}

fn start(replayer: &Replayer, capture: &Capture) {
    let request = capture.request.clone();
    let reply = replayer.start(capture.op_id.clone(), request, TraceLink::default());
    assert!(matches!(reply, EngineMsg::Ticks { .. }), "{reply:?}");
}

/// The call that diverged, and if it was at startup.
fn diverged(replayer: &Replayer) -> Option<(Call, bool)> {
    replayer.divergence().map(|d| (d.actual.call, d.startup))
}

pub fn check(rng: &mut Rng, capture: &Capture) {
    let replayer = Replayer::new(capture.clone(), BTreeMap::new());
    serve(rng, &replayer, &capture.boot);
    start(&replayer, capture);
    serve(rng, &replayer, &capture.effects);
    assert_eq!(diverged(&replayer), None);
    assert_eq!(replayer.unused_effects(), vec![]);
    let end = || replayer.end(capture.op_id.clone(), Outcome::new(200, None), Ticks::default());

    // A startup call that comes in the request, or the reverse, has no reply. A prepare can be
    // from a pool that any code fills, so it has one at any time.
    let own = capture.effects.iter().map(|e| &e.call).find(|call| !is_prepare(call));
    if let Some(call) = own {
        let early = Replayer::new(capture.clone(), BTreeMap::new());
        assert_eq!(early.replay(call), None, "a call of the request at startup");
        start(&early, capture);
        assert_eq!(diverged(&early), Some((call.clone(), true)));
        assert!(early.replay(call).is_some(), "the miss used up the recorded reply");
    }
    let Some(boot) = capture.boot.first() else { return };
    if rng.chance(50) {
        end();
        assert_eq!(replayer.replay(&boot.call), None);
        assert_eq!(diverged(&replayer), None, "a call after the end is no divergence");
    } else {
        assert_eq!(replayer.replay(&boot.call), None, "a startup call in the request");
        assert_eq!(diverged(&replayer), Some((boot.call.clone(), false)));
    }
}
