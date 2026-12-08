use std::sync::{Arc, Mutex};

use tracing_subscriber::prelude::*;

use super::*;

/// The lines that the fmt layer wrote through `Mask`.
#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<u8>>>);

impl Write for Lines {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Trial 21: the app's own error log held a customer email (decision 257).
#[test]
fn the_fmt_output_is_masked_in_the_message_and_the_fields() {
    let lines = Lines::default();
    let writer = lines.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || Mask(writer.clone()))
        .finish()
        .with(Layer);
    let email = "jane.doe@corp.io";
    let token = "sk_live_4eC39HqLyjWDarjtT1zdp7dc";
    tracing::subscriber::with_default(subscriber, || {
        tracing::error!(
            phone = "+1 415 555 0100",
            card = "4111 1111 1111 1111",
            customer_name = "Jane Doe",
            api_token = token,
            "charge failed for {email} with Bearer {token}"
        );
        tracing::info!(order_id = 8812, "order shipped");
    });
    let out = String::from_utf8(lines.0.lock().unwrap().clone()).unwrap();
    let raw = [email, token, "415 555 0100", "4111 1111", "Jane Doe"];
    for value in raw {
        assert!(!out.contains(value), "{value} in {out}");
    }
    assert!(out.contains("charge failed for redacted-"), "{out}");
    // A line with no hit keeps its bytes.
    assert!(out.contains("order shipped order_id=8812"), "{out}");
    assert_eq!(out.lines().count(), 2, "{out}");
}

/// Decision 294: each field that no rule names gets default masking, and a
/// number and the message words stay.
#[test]
fn the_fmt_fields_get_default_masking() {
    let lines = Lines::default();
    let writer = lines.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || Mask(writer.clone()))
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        // A bare `name` alone marks no person, so no rule masked it.
        tracing::info!(name = "Nora Trial", count = 3, "order shipped late");
        tracing::info!(address = "12 Elm Street", note = "call after five", "moved");
    });
    let out = String::from_utf8(lines.0.lock().unwrap().clone()).unwrap();
    for raw in ["Nora Trial", "12 Elm Street", "call after five"] {
        assert!(!out.contains(raw), "{raw} in {out}");
    }
    assert!(out.contains("order shipped late name="), "{out}");
    assert!(out.contains(" count=3\n"), "{out}");
}
