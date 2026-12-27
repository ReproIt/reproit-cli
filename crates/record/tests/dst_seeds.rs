//! The seeded runner itself: a run that hides a failed seed would make every suite worthless.

mod dst;

use std::collections::BTreeSet;
use std::panic::catch_unwind;
use std::sync::Mutex;

use dst::Rng;

#[test]
fn the_generator_is_splitmix64() {
    // The reference output for seed 1234567.
    let mut rng = Rng::new(1_234_567);
    let got: Vec<u64> = (0..3).map(|_| rng.next_u64()).collect();
    assert_eq!(
        got,
        [6_457_827_717_110_365_317, 3_203_168_211_198_807_973, 9_817_491_932_198_370_423]
    );
}

#[test]
fn a_failed_seed_fails_the_run_and_names_the_seed() {
    if std::env::var_os("REPROIT_DST_SEED").is_some() {
        return; // One seed only: the other seeds do not run.
    }
    let bad = Rng::new(7).next_u64();
    let run = || dst::run("-p x", &[], |rng| assert_ne!(rng.next_u64(), bad, "planted"));
    let message = *catch_unwind(run).unwrap_err().downcast::<String>().unwrap();
    assert!(message.contains("[7]") && message.contains("REPROIT_DST_SEED=7 "), "{message}");
}

#[test]
fn regression_seeds_always_run() {
    if std::env::var_os("REPROIT_DST_SEED").is_some() {
        return;
    }
    let seen = Mutex::new(BTreeSet::new());
    dst::run("-p x", &[u64::MAX], |rng| {
        seen.lock().unwrap().insert(rng.next_u64());
    });
    assert!(seen.lock().unwrap().contains(&Rng::new(u64::MAX).next_u64()));
}
