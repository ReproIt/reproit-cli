use std::collections::{BTreeMap, VecDeque};

use crate::{Error, ErrorCode};

pub const FUZZ_CONTEXT_METADATA: &str = "reproit.fuzz.context";
pub const PARENT_OPERATION_METADATA: &str = "reproit.parent.operation";

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct DeliveredWork {
    pub metadata: BTreeMap<String, String>,
    pub payload: Vec<u8>,
}

#[derive(Debug)]
pub struct QueueAdapter {
    max_message_bytes: usize,
    max_messages: usize,
    queued: VecDeque<DeliveredWork>,
}

impl QueueAdapter {
    pub fn new(max_messages: usize, max_message_bytes: usize) -> Result<Self, Error> {
        if max_messages == 0
            || max_messages > 65_536
            || max_message_bytes == 0
            || max_message_bytes > 8_388_608
        {
            return Err(Error::new(
                ErrorCode::Bounds,
                "The queue limits are invalid.",
            ));
        }
        Ok(Self {
            max_message_bytes,
            max_messages,
            queued: VecDeque::new(),
        })
    }

    pub fn deliver(
        &mut self,
        payload: Vec<u8>,
        context: Option<&str>,
        parent_operation: Option<&str>,
    ) -> Result<(), Error> {
        if payload.len() > self.max_message_bytes || self.queued.len() >= self.max_messages {
            return Err(Error::new(
                ErrorCode::Bounds,
                "The queue message exceeds a configured limit.",
            ));
        }
        let mut metadata = BTreeMap::new();
        if let Some(context) = context {
            validate_metadata(context, 4_096)?;
            metadata.insert(FUZZ_CONTEXT_METADATA.to_owned(), context.to_owned());
        }
        if let Some(parent) = parent_operation {
            validate_metadata(parent, 128)?;
            metadata.insert(PARENT_OPERATION_METADATA.to_owned(), parent.to_owned());
        }
        self.queued.push_back(DeliveredWork { metadata, payload });
        Ok(())
    }

    pub fn receive(&mut self) -> Option<DeliveredWork> {
        self.queued.pop_front()
    }

    pub fn duplicate_front(&mut self) -> Result<(), Error> {
        let work = self
            .queued
            .front()
            .cloned()
            .ok_or_else(|| Error::adapter("The queue has no delivered work."))?;
        if self.queued.len() >= self.max_messages {
            return Err(Error::new(ErrorCode::Bounds, "The queue is full."));
        }
        self.queued.push_front(work);
        Ok(())
    }

    pub fn drop_front(&mut self) -> bool {
        self.queued.pop_front().is_some()
    }

    pub fn reorder(&mut self) {
        if let Some(work) = self.queued.pop_back() {
            self.queued.push_front(work);
        }
    }

    pub fn clear(&mut self) {
        self.queued.clear();
    }
}

fn validate_metadata(value: &str, maximum: usize) -> Result<(), Error> {
    if value.is_empty()
        || value.len() > maximum
        || value.bytes().any(|byte| !byte.is_ascii_graphic())
    {
        return Err(Error::adapter("The queue metadata value is invalid."));
    }
    Ok(())
}
