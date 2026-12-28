//! The loopback ports that replay gives to apps. The app binds its port later, so a free port is
//! not enough: two `reproit` processes could pick the same one, and one app would then answer for
//! the other. A port is leased instead. The lease is a listener on a second port that belongs to
//! it, which the kernel gives to one process at a time and takes back when that process ends.
//!
//! Both ports are below the OS ephemeral ranges (Linux 32768 and up, macOS and Windows 49152 and
//! up). A port that the OS gives for port 0 and that is closed again can go to the next port 0
//! listener of any process, such as the proxy of another replay, before the app binds it.

use std::hash::{BuildHasher, RandomState};
use std::net::TcpListener;
use std::ops::Range;

use anyhow::{Context, Result};

/// The ports that apps listen on.
const APP_PORTS: Range<u16> = 20_000..26_384;
/// The lease of port `p` is a listener on `p + LEASE_OFFSET`, up to 32,767.
const LEASE_OFFSET: u16 = 6_384;

const _: () = assert!(APP_PORTS.end + LEASE_OFFSET <= 32_768, "a lease is not ephemeral");
const _: () = assert!(APP_PORTS.start + LEASE_OFFSET >= APP_PORTS.end, "a lease is no app port");

/// A loopback port that no other `reproit` gives to an app until this value is dropped.
#[derive(Debug)]
pub struct AppPort {
    port: u16,
    _lease: TcpListener,
}

impl AppPort {
    #[must_use]
    pub fn number(&self) -> u16 {
        self.port
    }

    /// `None` when another process leases `port`, or some program listens on it.
    fn lease(port: u16) -> Option<Self> {
        let lease = TcpListener::bind(("127.0.0.1", port + LEASE_OFFSET)).ok()?;
        TcpListener::bind(("127.0.0.1", port)).ok()?;
        Some(Self { port, _lease: lease })
    }
}

/// Leases `count` distinct free ports, from a random start so that leases seldom meet.
///
/// # Errors
/// Fewer than `count` ports of the range are free.
pub fn lease_ports(count: usize) -> Result<Vec<AppPort>> {
    let span = APP_PORTS.len();
    let start = usize::try_from(RandomState::new().hash_one(0) % span as u64).unwrap_or(0);
    let range = || APP_PORTS.chain(APP_PORTS).skip(start).take(span);
    let ports: Vec<AppPort> = range().filter_map(AppPort::lease).take(count).collect();
    let why = || format!("no free loopback port from {} to {}", APP_PORTS.start, APP_PORTS.end);
    (ports.len() == count).then_some(ports).with_context(why)
}

#[cfg(test)]
mod tests {
    use super::{APP_PORTS, AppPort, lease_ports};

    #[test]
    fn leases_give_ports_of_the_range() {
        let ports = lease_ports(8).unwrap();
        assert!(ports.iter().all(|p| APP_PORTS.contains(&p.number())), "{ports:?}");
    }

    #[test]
    fn a_leased_port_is_not_leased_again_until_it_is_dropped() {
        let held = lease_ports(1).unwrap().remove(0);
        let port = held.number();
        assert!(AppPort::lease(port).is_none());
        drop(held);
        assert!(AppPort::lease(port).is_some());
    }

    #[test]
    fn a_port_with_a_listener_is_not_leased() {
        let held = lease_ports(1).unwrap().remove(0);
        let port = held.number();
        drop(held);
        let _app = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
        assert!(AppPort::lease(port).is_none());
    }
}
