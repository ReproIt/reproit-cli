//! Seeded streams (decision 338). The app reaches each seeded store only
//! through the replay channel. A driver cannot write the hello, so the app
//! runs one bridge for each store: the driver connects to it as to its
//! server, and the bridge opens one channel connection for each driver
//! connection, writes the seeded hello, and copies the bytes. The CLI
//! forwards the stream to the server with the same `pipe`.

use std::io::{self, ErrorKind, Read, Write};
#[cfg(windows)]
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::net::{Shutdown, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use serde::{Deserialize, Serialize};

use crate::serve::{Channel, ENV_SEEDED_STORES, ENV_SOCKET, ENV_TOKEN, UnixStream, connect};

/// Connections that one bridge, and the CLI for one store, serve at once. A
/// pool rarely opens more than ten, and each one costs two threads.
pub const CONNECTIONS: usize = 64;

/// A store that seeded replay runs, as a seeded hello and `REPROIT_SEEDED_STORES` name it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Store {
    Postgres,
    Mysql,
    Redis,
    Mongodb,
}

impl Store {
    pub fn name(self) -> &'static str {
        ["postgres", "mysql", "redis", "mongodb"][self as usize]
    }

    /// The stores of `REPROIT_SEEDED_STORES`, a comma list. An unknown name
    /// is an error: replay fails closed on a CLI fault.
    pub fn parse_list(text: &str) -> Result<Vec<Store>, String> {
        let store = |name: &str| serde_json::from_value(name.into());
        let names = text.split(',').filter(|name| !name.is_empty());
        let unknown = |name: &str| format!("{ENV_SEEDED_STORES} names no store {name:?}");
        names
            .map(|name| store(name).map_err(|_| unknown(name)))
            .collect()
    }
}

/// Where a driver connects to its bridge: a Unix socket on Linux and macOS
/// (for Postgres `.s.PGSQL.5432` in its own folder), a loopback port on Windows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Address {
    #[cfg(unix)]
    Unix(PathBuf),
    #[cfg(windows)]
    Tcp(SocketAddr),
}

/// A connection that `pipe` copies: a Unix socket or a TCP socket.
pub trait Duplex: Read + Write + Send + Sized + 'static {
    fn split(&self) -> io::Result<Self>;
    fn end(&self, how: Shutdown);
}

macro_rules! duplex {
    ($($stream:ty),*) => {$(
        impl Duplex for $stream {
            fn split(&self) -> io::Result<Self> {
                self.try_clone()
            }
            fn end(&self, how: Shutdown) {
                let _ = self.shutdown(how);
            }
        }
    )*};
}
duplex!(TcpStream, UnixStream);

/// The first failure on the way to a seeded server. The app sees it as an
/// error of its own, so the run reports it apart (decision 183).
#[derive(Clone, Debug, Default)]
pub struct Fault(Arc<Mutex<Option<String>>>);

impl Fault {
    pub fn record(&self, text: String) {
        if let Ok(mut slot) = self.0.lock() {
            slot.get_or_insert(text);
        }
    }

    pub fn first(&self) -> Option<String> {
        self.0.lock().ok()?.clone()
    }
}

/// Counts the connections of one store, up to `CONNECTIONS`.
#[derive(Clone, Debug, Default)]
pub struct Limit(Arc<AtomicUsize>);

/// One counted connection. It counts until both directions end.
pub struct Slot(Arc<AtomicUsize>);

impl Limit {
    pub fn take(&self) -> Option<Slot> {
        let slot = Slot(Arc::clone(&self.0));
        (self.0.fetch_add(1, Ordering::AcqRel) < CONNECTIONS).then_some(slot)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Copies both ways between `app` and `server` on two threads, each until
/// its source ends. A read error on the server side breaks the connection,
/// so it is a fault of `server` when one is given.
pub fn pipe<A: Duplex, B: Duplex>(
    app: A,
    server: B,
    slot: Slot,
    fault: Option<(Fault, String)>,
) -> io::Result<()> {
    let (app_copy, server_copy) = (app.split()?, server.split()?);
    let slot = Arc::new(slot);
    copy(app, server_copy, Arc::clone(&slot), None)?;
    copy(server, app_copy, slot, fault)
}

fn copy<R: Duplex, W: Duplex>(
    mut from: R,
    mut to: W,
    slot: Arc<Slot>,
    fault: Option<(Fault, String)>,
) -> io::Result<()> {
    let thread = std::thread::Builder::new().name("reproit-seeded-pipe".into());
    let _ = thread.spawn(move || {
        let _slot = slot;
        let mut buffer = vec![0_u8; 64 * 1024];
        loop {
            let read = match from.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => {
                    if let Some((fault, name)) = &fault {
                        fault.record(format!("the seeded {name} broke a connection: {error}"));
                    }
                    break;
                }
            };
            if to.write_all(&buffer[..read]).is_err() {
                break;
            }
        }
        to.end(Shutdown::Write);
        from.end(Shutdown::Read);
    })?;
    Ok(())
}

#[cfg(unix)]
type Listener = std::os::unix::net::UnixListener;
#[cfg(windows)]
type Listener = TcpListener;

/// The hello of each channel connection: the channel path, the token, the
/// SDK name, and its version.
pub type Hello = (PathBuf, [String; 3]);

/// One bridge in the app process. Dropping it stops it: it accepts no more
/// connections, and its socket file is removed.
pub struct Bridge {
    address: Address,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Bridge {
    /// Listens for `store` in `dir`, the replay directory, on Unix, and on
    /// loopback on Windows, where the `AppContainer` allows loopback only inside it.
    pub fn start(store: Store, dir: &Path, hello: Hello) -> io::Result<Bridge> {
        let (listener, address) = listen(store, dir)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let thread = std::thread::Builder::new().name("reproit-seeded-bridge".into());
        let thread = thread.spawn(move || {
            let limit = Limit::default();
            let (path, [token, sdk, version]) = &hello;
            let hello = [token.as_str(), sdk, version];
            for driver in listener.incoming() {
                if stopped.load(Ordering::Acquire) {
                    return;
                }
                let Ok(driver) = driver else {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    continue;
                };
                // At the limit the hello still reaches the CLI, which counts
                // one stream too many and records the fault.
                let channel = connect(path, hello, Channel::Seeded, Some(store));
                if let (Some(slot), Ok(channel)) = (limit.take(), channel) {
                    let _ = pipe(driver, channel, slot, None);
                }
            }
        })?;
        let thread = Some(thread);
        Ok(Bridge {
            address,
            stop,
            thread,
        })
    }

    pub fn address(&self) -> &Address {
        &self.address
    }
}

#[cfg(unix)]
fn listen(store: Store, dir: &Path) -> io::Result<(Listener, Address)> {
    let path = match store {
        Store::Postgres => {
            let folder = dir.join("pg");
            std::fs::create_dir_all(&folder)?;
            folder.join(".s.PGSQL.5432")
        }
        _ => dir.join(format!("{}.sock", store.name())),
    };
    Ok((Listener::bind(&path)?, Address::Unix(path)))
}

#[cfg(windows)]
fn listen(_: Store, _: &Path) -> io::Result<(Listener, Address)> {
    let listener = Listener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let address = listener.local_addr()?;
    Ok((listener, Address::Tcp(address)))
}

impl Address {
    /// A connection to the bridge, as a driver opens it.
    #[cfg(unix)]
    pub fn open(&self) -> io::Result<std::os::unix::net::UnixStream> {
        let Address::Unix(path) = self;
        std::os::unix::net::UnixStream::connect(path)
    }

    #[cfg(windows)]
    pub fn open(&self) -> io::Result<TcpStream> {
        let Address::Tcp(at) = self;
        TcpStream::connect(at)
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // A connection wakes the accept, which then sees the stop.
        if let (Ok(_), Some(thread)) = (self.address.open(), self.thread.take()) {
            let _ = thread.join();
        }
        #[cfg(unix)]
        let _ = std::fs::remove_file(match &self.address {
            Address::Unix(path) => path,
        });
    }
}

/// The bridge of `store` in this process, started on first use. The SDKs
/// connect each driver of a seeded store to its address.
pub fn address(store: Store, sdk: &str, version: &str) -> Result<Address, String> {
    static BRIDGES: Mutex<Vec<(Store, Bridge)>> = Mutex::new(Vec::new());
    let mut bridges = BRIDGES.lock().map_err(|_| "the bridge lock failed")?;
    if let Some((_, bridge)) = bridges.iter().find(|(s, _)| *s == store) {
        return Ok(bridge.address.clone());
    }
    let var = |name| std::env::var(name).map_err(|_| format!("seeded replay needs {name}"));
    let socket = PathBuf::from(var(ENV_SOCKET)?);
    let hello = [var(ENV_TOKEN)?, sdk.to_owned(), version.to_owned()];
    let dir = socket.parent().unwrap_or(Path::new("."));
    let bridge = Bridge::start(store, dir, (socket.clone(), hello));
    let bridge = bridge.map_err(|e| format!("the seeded {} bridge: {e}", store.name()))?;
    let address = bridge.address.clone();
    bridges.push((store, bridge));
    Ok(address)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{Receiver, channel};
    use std::time::Duration;

    use serde_json::Value;

    use super::*;
    use crate::matcher::Matcher;
    use crate::serve::ReplayServer;
    use crate::test_support::{capture_with, http_input};

    /// A replay server whose forward echoes each seeded stream and reports
    /// its store, and the hello of the app's bridges to it.
    fn echoing(dir: &Path) -> (ReplayServer, Hello, Receiver<Store>) {
        let socket = dir.join("r.sock");
        let capture = capture_with(http_input("GET", "/", Value::Null), vec![], Value::Null);
        let server = ReplayServer::bind(&socket, "t".into(), Matcher::new(&capture)).unwrap();
        let (sent, stores) = channel();
        let sent = Mutex::new(sent);
        server.forward_seeded(Box::new(move |store, mut stream, _| {
            _ = sent.lock().unwrap().send(store);
            std::thread::spawn(move || {
                let mut copy = stream.try_clone().unwrap();
                _ = io::copy(&mut stream, &mut copy);
            });
        }));
        let hello = ["t", "test", "0"].map(str::to_owned);
        (server, (socket, hello), stores)
    }

    fn open(address: &Address) -> impl Read + Write + use<> {
        address.open().unwrap()
    }

    #[test]
    fn a_bridge_carries_driver_bytes_through_the_channel_both_ways() {
        let dir = tempfile::tempdir().unwrap();
        let (_server, hello, stores) = echoing(dir.path());
        let bridge = Bridge::start(Store::Postgres, dir.path(), hello).unwrap();
        #[cfg(unix)]
        assert_eq!(
            bridge.address(),
            &Address::Unix(dir.path().join("pg/.s.PGSQL.5432"))
        );
        let mut driver = open(bridge.address());
        driver.write_all(b"\0\0\0\x08\x04\xd2\x16\x2f").unwrap();
        let mut reply = [0_u8; 8];
        driver.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"\0\0\0\x08\x04\xd2\x16\x2f");
        let wait = Duration::from_secs(5);
        assert_eq!(stores.recv_timeout(wait), Ok(Store::Postgres));
    }

    /// The bridge serves `CONNECTIONS` at once. One more gets no stream, but
    /// its hello still reaches the CLI, which records the fault.
    #[test]
    fn a_bridge_serves_up_to_its_limit_and_stops_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let (_server, hello, stores) = echoing(dir.path());
        let bridge = Bridge::start(Store::Redis, dir.path(), hello).unwrap();
        let mut held = Vec::new();
        for _ in 0..CONNECTIONS {
            let mut driver = open(bridge.address());
            driver.write_all(b"PING\r\n").unwrap();
            let mut reply = [0_u8; 6];
            driver.read_exact(&mut reply).unwrap();
            held.push(driver);
        }
        let mut over = bridge.address().open().unwrap();
        over.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut reply = Vec::new();
        _ = over.write_all(b"PING\r\n");
        assert_eq!(over.read_to_end(&mut reply).unwrap_or(0), 0, "closed");
        let wait = Duration::from_secs(5);
        let seen = (0..=CONNECTIONS).filter(|_| stores.recv_timeout(wait).is_ok());
        assert_eq!(seen.count(), CONNECTIONS + 1);
        // Closed connections free their slots.
        drop(held);
        let free = (0..200).any(|_| {
            std::thread::sleep(Duration::from_millis(10));
            let mut driver = open(bridge.address());
            driver.write_all(b"PING\r\n").unwrap();
            driver.read_exact(&mut [0_u8; 6]).is_ok()
        });
        assert!(free, "a slot came free");
        let address = bridge.address().clone();
        drop(bridge);
        assert!(address.open().is_err(), "the bridge no longer listens");
        #[cfg(unix)]
        {
            let Address::Unix(path) = &address;
            assert!(!path.exists(), "the socket file is removed");
        }
    }

    #[test]
    fn the_store_list_takes_known_names_only() {
        let all = Store::parse_list("postgres,redis,mongodb,mysql").unwrap();
        assert_eq!(
            all,
            [Store::Postgres, Store::Redis, Store::Mongodb, Store::Mysql]
        );
        assert_eq!(Store::parse_list(""), Ok(vec![]));
        let error = Store::parse_list("postgres,sqlite").unwrap_err();
        assert!(error.contains("sqlite"), "{error}");
    }
}
