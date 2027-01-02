use std::time::{Duration, SystemTime};

use reproit_capsule::CipherError;
use reproit_engine::{Cipher, EngineError, RecordStats, Sink, Store};
use reproit_record::CaptureId;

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
            assert!(matches!(opened, Err(CipherError::Sealed(_))), "{name}");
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
    assert!(matches!(
        other.load(&cap.id).await,
        Err(EngineError::Cipher(CipherError::WrongKey(_)))
    ));
    // Stats are sealed next to the captures, replaced per source, and never listed as captures.
    let stats = RecordStats { dropped_ambiguous: 2, ..RecordStats::default() };
    store.save_stats("host-a", &RecordStats::default()).await.unwrap();
    store.save_stats("host-a", &stats).await.unwrap();
    std::fs::write(dir.join("stats-junk.json.sealed"), b"junk").unwrap();
    assert_eq!(store.load_stats().await.unwrap(), stats);
    let other = RecordStats { dropped_too_large: 1, sink_errors: 3, ..stats.clone() };
    store.save_stats("host-b", &other).await.unwrap();
    let sum = RecordStats { dropped_ambiguous: 4, ..other };
    assert_eq!(store.load_stats().await.unwrap(), sum);
    assert_eq!(store.list().await.unwrap(), std::slice::from_ref(&cap.id));
    store.remove(&cap.id).await.unwrap();
    assert_eq!(store.list().await.unwrap().len(), 0);
    std::fs::remove_dir_all(&dir).unwrap();
}

fn seed(dir: &std::path::Path, name: &str, age_secs: u64) {
    let file = std::fs::File::create(dir.join(name)).unwrap();
    file.set_len(100).unwrap();
    file.set_modified(SystemTime::now() - Duration::from_secs(age_secs)).unwrap();
}

#[tokio::test]
async fn quota_evicts_oldest_first_and_spares_checks() {
    let cap = capture(vec![redis(&["GET", "k"], "v")], vec![], vec![]);
    let probe = temp_dir("quota-probe");
    Store::new(Sink::Local { dir: probe.clone() }, Cipher::generate()).save(&cap).await.unwrap();
    let size = std::fs::metadata(probe.join(format!("{}.cap", cap.id))).unwrap().len();

    let dir = temp_dir("quota");
    std::fs::create_dir_all(&dir).unwrap();
    for (name, age) in [("o1.cap", 400), ("o2.cap", 300), ("o3.cap", 200), ("o4.cap", 100)] {
        seed(&dir, name, age);
    }
    // Room for the new capture and one old file, so the three oldest must go.
    let store =
        Store::new(Sink::Local { dir: dir.clone() }, Cipher::generate()).with_max_bytes(size + 150);
    store.save(&cap).await.unwrap();
    let left = |name: &str| dir.join(name).exists();
    assert_eq!(["o1.cap", "o2.cap", "o3.cap", "o4.cap"].map(left), [false, false, false, true]);
    assert_eq!(store.evicted(), 3);

    // A sink folder that holds the checks folder still keeps its cap, and no check is evicted.
    std::fs::create_dir_all(dir.join("checks")).unwrap();
    seed(&dir.join("checks"), "k.cap", 900);
    seed(&dir, "o5.cap", 500);
    let tiny = Store::new(Sink::Local { dir: dir.clone() }, Cipher::generate()).with_max_bytes(1);
    tiny.save(&cap).await.unwrap();
    assert!(!left("o5.cap") && !left("o4.cap") && left("checks/k.cap"));
    assert_eq!(tiny.evicted(), 2);
    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::remove_dir_all(&probe).unwrap();
}

/// Makes the next prune of `dir` fail while a write still works, until the guard is dropped.
/// Unix: the folder loses its read bit, so it cannot be listed (root ignores this, so `None`).
/// Windows: an old capture is held open with no sharing, so eviction cannot rename it.
#[cfg(unix)]
fn block_prune(dir: &std::path::Path) -> Option<impl Sized> {
    use std::os::unix::fs::PermissionsExt;
    struct Restore(std::path::PathBuf);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
        }
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o300)).unwrap();
    let restore = Restore(dir.to_owned());
    std::fs::read_dir(dir).is_err().then_some(restore)
}

#[cfg(windows)]
#[expect(clippy::unnecessary_wraps, reason = "the same signature as the Unix one, which can skip")]
fn block_prune(dir: &std::path::Path) -> Option<impl Sized> {
    use std::os::windows::fs::OpenOptionsExt;
    seed(dir, "old.cap", 100);
    Some(std::fs::OpenOptions::new().read(true).share_mode(0).open(dir.join("old.cap")).unwrap())
}

/// A capture that reached the sink is saved, even when the quota prune after it fails.
#[tokio::test]
async fn prune_failure_after_a_good_write_still_saves() {
    let cap = capture(vec![redis(&["GET", "k"], "v")], vec![], vec![]);
    let dir = temp_dir("prune-fail");
    std::fs::create_dir_all(&dir).unwrap();
    let store = Store::new(Sink::Local { dir: dir.clone() }, Cipher::generate()).with_max_bytes(1);
    let Some(guard) = block_prune(&dir) else {
        eprintln!("skipped: this user can list a folder without its read bit");
        return std::fs::remove_dir_all(&dir).unwrap();
    };
    let saved = store.save(&cap).await;
    drop(guard);
    assert!(saved.is_ok(), "{saved:?}");
    assert!(dir.join(format!("{}.cap", cap.id)).exists());
    assert_eq!(store.prune_errors(), 1, "the failed prune is counted");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Two writers prune one folder at once, so each sees files the other already removed. The
/// counts together must equal the files that are gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn evicted_counts_only_files_this_store_removed() {
    const SEEDED: usize = 400;
    const WRITERS: u32 = 4;
    let cap = capture(vec![redis(&["GET", "k"], "v")], vec![], vec![]);
    let dir = temp_dir("evict-count");
    std::fs::create_dir_all(&dir).unwrap();
    for i in 0..SEEDED {
        seed(&dir, &format!("o{i}.cap"), 1000 + i as u64);
    }
    let mut jobs = Vec::new();
    for n in 0..WRITERS {
        let store =
            Store::new(Sink::Local { dir: dir.clone() }, Cipher::generate()).with_max_bytes(1);
        let mut cap = cap.clone();
        cap.id = CaptureId::new(1_797_166_492_921, n);
        jobs.push(tokio::spawn(async move {
            // The race can fail a prune with a vanished file. Each store still counts its own.
            let _ = store.save(&cap).await;
            store.evicted()
        }));
    }
    let mut reported = 0;
    for job in jobs {
        reported += job.await.unwrap();
    }
    let left = std::fs::read_dir(&dir).unwrap().count() as u64;
    // Each writer made its own file, so every file ever present was removed at most once.
    let written = SEEDED as u64 + u64::from(WRITERS);
    assert_eq!(reported, written - left, "reported {reported}, folder holds {left}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The folder is listed once. Later saves, evictions, and flush markers work without its read bit.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_save_does_not_list_the_folder_again() {
    let dir = temp_dir("no-scan");
    std::fs::create_dir_all(&dir).unwrap();
    for i in 0..50 {
        seed(&dir, &format!("o{i}.cap"), 1000 - i);
    }
    let sink = Sink::Local { dir: dir.clone() };
    let store = std::sync::Arc::new(Store::new(sink, Cipher::generate()).with_max_bytes(1 << 20));
    let mut first = capture(vec![redis(&["GET", "k"], "v")], vec![], vec![]);
    first.trace_id = Some("t0".to_owned().try_into().unwrap());
    store.save(&first).await.unwrap();
    let Some(guard) = block_prune(&dir) else {
        eprintln!("skipped: this user can list a folder without its read bit");
        return std::fs::remove_dir_all(&dir).unwrap();
    };
    let saves = (1..=100).map(|n| {
        let (store, mut cap) = (store.clone(), first.clone());
        cap.id = CaptureId::new(1_797_166_492_921, n);
        cap.trace_id = Some(format!("t{n}").try_into().unwrap());
        tokio::spawn(async move { store.save(&cap).await })
    });
    for save in saves.collect::<Vec<_>>() {
        save.await.unwrap().unwrap();
    }
    drop(guard);
    assert_eq!((store.prune_errors(), store.evicted()), (0, 0));
    assert_eq!(store.list().await.unwrap().len(), 101);
    let names = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name());
    let names: Vec<String> = names.map(|n| n.into_string().unwrap()).collect();
    assert_eq!(names.iter().filter(|n| n.starts_with(".flush-t")).count(), 101);
    assert!(!names.iter().any(|n| n.contains(".cap.")), "a temporary file stays: {names:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Saves that overlap keep the folder at its quota, also with the files of another process.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overlapping_saves_keep_the_quota() {
    const MAX: u64 = 20_000;
    let dir = temp_dir("quota-overlap");
    std::fs::create_dir_all(&dir).unwrap();
    let sink = Sink::Local { dir: dir.clone() };
    let store = std::sync::Arc::new(Store::new(sink, Cipher::generate()).with_max_bytes(MAX));
    let cap = capture(vec![redis(&["GET", "k"], "v")], vec![], vec![]);
    for round in 0..10u32 {
        seed(&dir, &format!("foreign{round}.cap"), 1000);
        let saves = (0..32).map(|n| {
            let (store, mut cap) = (store.clone(), cap.clone());
            cap.id = CaptureId::new(1_797_166_492_921, round * 100 + n);
            tokio::spawn(async move { store.save(&cap).await })
        });
        for save in saves.collect::<Vec<_>>() {
            save.await.unwrap().unwrap();
        }
    }
    let mut last = cap.clone();
    last.id = CaptureId::new(1_797_166_492_922, 1);
    store.save(&last).await.unwrap();
    let sizes = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().metadata().unwrap().len());
    let (size, count) = sizes.fold((0, 0), |(size, n), len| (size + len, n + 1));
    assert!(size <= MAX, "{size} bytes in {count} files");
    assert!(dir.join(format!("{}.cap", last.id)).exists(), "the newest capture stays");
    assert_eq!(store.prune_errors(), 0);
    assert!(store.evicted() > 100);
    std::fs::remove_dir_all(&dir).unwrap();
}
