//! Recognizes a failed bind of the replay port. Replay picks a free port and starts the app on
//! it, so another process can take the port in between.

/// True when `text` says that a bind failed because the address is taken. The texts are those of
/// Unix, Node (`EADDRINUSE`), Rust (`AddrInUse`), and Windows (10048).
pub(crate) fn output_is_addr_in_use(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    ["address already in use", "addrinuse", "os error 10048", "only one usage of each socket"]
        .iter()
        .any(|needle| text.contains(needle))
}

/// `err` marked as a lost port race, so that the retry sees it whatever the app printed last.
pub(crate) fn port_taken(err: anyhow::Error) -> anyhow::Error {
    err.context("address already in use: another process took the replay port")
}

/// True when the child failed to bind the chosen replay port because another process grabbed it.
pub(crate) fn is_addr_in_use(err: &anyhow::Error) -> bool {
    output_is_addr_in_use(&format!("{err:#}"))
}

#[cfg(test)]
mod tests {
    use super::{is_addr_in_use, output_is_addr_in_use};

    #[test]
    fn port_collision_texts_of_every_os_are_seen() {
        for text in [
            "Address already in use (os error 48)",
            "Error: listen EADDRINUSE: address already in use :::3000",
            "AddrInUse",
            "Only one usage of each socket address (protocol/network address/port) is normally \
             permitted. (os error 10048)",
            "[WinError 10048] Only one usage of each socket address is normally permitted",
            "bind failed (os error 10048)",
        ] {
            assert!(is_addr_in_use(&anyhow::anyhow!("{text}")), "{text}");
            assert!(output_is_addr_in_use(text), "{text}");
        }
        assert!(!is_addr_in_use(&anyhow::anyhow!("connection refused (os error 61)")));
    }

    #[test]
    fn a_crash_for_another_reason_is_not_a_collision() {
        assert!(!output_is_addr_in_use("TypeError: x is not a function\n    at handler"));
        assert!(!output_is_addr_in_use(""));
    }
}
