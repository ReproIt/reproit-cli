//! Captures in a sink: one sealed object `<capture id>.cap` per capture.

use reproit_record::{Capture, CaptureId};

use crate::{Cipher, EngineError, Sink};

pub struct Store {
    sink: Sink,
    cipher: Cipher,
}

fn object_name(id: &CaptureId) -> String {
    format!("{id}.cap")
}

impl Store {
    #[must_use]
    pub fn new(sink: Sink, cipher: Cipher) -> Self {
        Self { sink, cipher }
    }

    /// # Errors
    /// The capture is not valid, or the sink write failed.
    pub async fn save(&self, capture: &Capture) -> Result<(), EngineError> {
        let sealed = self.cipher.seal(&capture.to_json()?);
        self.sink.put(&object_name(&capture.id), sealed).await
    }

    /// # Errors
    /// The capture does not exist, the key is wrong, or the capture is not valid.
    pub async fn load(&self, id: &CaptureId) -> Result<Capture, EngineError> {
        let sealed = self.sink.get(&object_name(id)).await?;
        let capture = Capture::from_json(&self.cipher.open(&sealed)?)?;
        // A renamed object must not pass as another capture.
        if capture.id != *id {
            return Err(EngineError::NotFound(id.to_string()));
        }
        Ok(capture)
    }

    /// The IDs of all stored captures, sorted (oldest first). Other objects are skipped.
    ///
    /// # Errors
    /// The listing failed.
    pub async fn list(&self) -> Result<Vec<CaptureId>, EngineError> {
        let names = self.sink.list().await?;
        Ok(names
            .iter()
            .filter_map(|n| n.strip_suffix(".cap"))
            .filter_map(|id| CaptureId::try_from(id.to_owned()).ok())
            .collect())
    }

    /// # Errors
    /// The capture does not exist, or the delete failed.
    pub async fn remove(&self, id: &CaptureId) -> Result<(), EngineError> {
        self.sink.delete(&object_name(id)).await
    }
}
