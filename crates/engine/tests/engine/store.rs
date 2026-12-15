use reproit_engine::{Cipher, EngineError, RecordStats, Sink, Store};

use crate::common::{capture, redis, temp_dir};

#[test]
fn sealing_round_trips_and_rejects_bad_input() {
    let cipher = Cipher::generate();
    let sealed = cipher.seal(b"capture json");
    let flip = |at: usize| {
        let mut bytes = sealed.clone();
        bytes[at] ^= 1;
        bytes
    };
    let cases: Vec<(&str, Cipher, Vec<u8>, bool)> = vec![
        ("round trip", cipher.clone(), sealed.clone(), true),
        ("hex round trip", Cipher::from_hex(&cipher.to_hex()).unwrap(), sealed.clone(), true),
        ("wrong key", Cipher::generate(), sealed.clone(), false),
        ("tampered ciphertext", cipher.clone(), flip(sealed.len() - 1), false),
        ("tampered nonce", cipher.clone(), flip(6), false),
        ("bad magic", cipher.clone(), flip(0), false),
        ("cut short", cipher.clone(), sealed[..10].to_vec(), false),
        ("empty", cipher.clone(), Vec::new(), false),
    ];
    for (name, key, bytes, ok) in cases {
        let opened = key.open(&bytes);
        assert_eq!(opened.is_ok(), ok, "{name}");
        if ok {
            assert_eq!(opened.unwrap(), b"capture json", "{name}");
        } else {
            assert!(matches!(opened, Err(EngineError::Sealed(_))), "{name}");
        }
    }
    assert_ne!(cipher.seal(b"x"), cipher.seal(b"x"), "each seal uses a fresh nonce");
    for bad in ["", "zz", &"ab".repeat(31), &"ab".repeat(33)] {
        assert!(Cipher::from_hex(bad).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn local_sink_and_store_round_trip() {
    let dir = temp_dir("store");
    let sink = Sink::Local { dir: dir.clone() };
    let cases: &[(&str, bool)] = &[
        ("a.cap", true),
        ("b.txt", true),
        ("../x.cap", false),
        (".hidden.cap", false),
        ("a/b.cap", false),
        ("", false),
    ];
    for (name, ok) in cases {
        assert_eq!(sink.put(name, b"v".to_vec()).await.is_ok(), *ok, "{name}");
    }
    assert_eq!(sink.get("a.cap").await.unwrap(), b"v");
    assert_eq!(sink.list("cap").await.unwrap(), ["a.cap"]);
    sink.delete("a.cap").await.unwrap();
    assert!(matches!(sink.get("a.cap").await, Err(EngineError::NotFound(_))));
    let empty = Sink::Local { dir: dir.join("missing") };
    assert_eq!(empty.list("cap").await.unwrap(), Vec::<String>::new());

    let cipher = Cipher::generate();
    let store = Store::new(Sink::Local { dir: dir.clone() }, cipher.clone());
    let cap = capture(vec![redis(&["GET", "k"], "v")], vec![], vec![]);
    store.save(&cap).await.unwrap();
    assert_eq!(store.list().await.unwrap(), std::slice::from_ref(&cap.id));
    assert_eq!(store.load(&cap.id).await.unwrap(), cap);
    let raw = std::fs::read(dir.join(format!("{}.cap", cap.id))).unwrap();
    assert!(raw.starts_with(b"RPIT1") && !String::from_utf8_lossy(&raw).contains("GET"));
    let other = Store::new(Sink::Local { dir: dir.clone() }, Cipher::generate());
    assert!(matches!(other.load(&cap.id).await, Err(EngineError::Sealed(_))));
    // Stats are sealed next to the captures, replaced per source, and never listed as captures.
    let stats = RecordStats { dropped_ambiguous: 2, ..RecordStats::default() };
    store.save_stats("host-a", &RecordStats::default()).await.unwrap();
    store.save_stats("host-a", &stats).await.unwrap();
    std::fs::write(dir.join("stats-junk.json.sealed"), b"junk").unwrap();
    assert_eq!(store.load_stats().await.unwrap(), stats);
    assert_eq!(store.list().await.unwrap(), std::slice::from_ref(&cap.id));
    store.remove(&cap.id).await.unwrap();
    assert_eq!(store.list().await.unwrap().len(), 0);
    std::fs::remove_dir_all(&dir).unwrap();
}
