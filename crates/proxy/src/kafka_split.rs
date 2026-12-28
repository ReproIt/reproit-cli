//! One `Produce` request can hold the records of several operations, because a producer batches
//! what concurrent requests publish. Each operation then gets one call with its own records only,
//! and a reply that holds only the partitions of those records.

use std::collections::{BTreeMap, BTreeSet};

use reproit_record::{Body, Call, KafkaRecord, OpId, Reply};

use crate::Attribution;
use crate::kafka_codec::frame;
use crate::kafka_produce::{
    PartitionReply, RecordTag, encode_produce_response, parse_produce_partitions, record_tag,
};
use crate::pump::Recorder;

/// A call of one operation that a request holds.
pub(crate) struct Part {
    pub(crate) call: Call,
    pub(crate) attribution: Attribution,
    /// The partitions of the records of a split request. `None` for a whole request, whose
    /// reply is recorded as it is.
    slots: Option<Vec<Slot>>,
}

/// A partition that holds records of a part.
struct Slot {
    topic: String,
    partition: i32,
    /// The position of the first record of the part among the records of the partition. The
    /// broker gives consecutive offsets, so this is added to the base offset.
    first: i64,
}

/// What the split could not give to the operation of each record.
pub(crate) struct Split {
    pub(crate) parts: Vec<Part>,
    /// Why records went to no operation, or to one that no header of theirs names.
    pub(crate) warning: Option<&'static str>,
}

/// Attributes the records of one request. A request whose records all say the same stays one
/// call. `release` and `lose` end an attribution that no part keeps.
pub(crate) fn split(
    rec: &Recorder,
    records: Vec<KafkaRecord>,
    release: impl Fn(Attribution),
    lose: impl Fn(Attribution),
) -> Split {
    let tags: Vec<RecordTag> = records.iter().map(record_tag).collect();
    let uniform = tags.windows(2).all(|pair| pair[0] == pair[1]);
    if uniform && !matches!(tags.first(), Some(RecordTag::Conflict(_))) {
        let tag = match tags.first() {
            Some(RecordTag::Op(op)) => Some(op),
            _ => None,
        };
        let attribution = rec.attribute(tag, false);
        let part = Part { call: Call::Kafka { records }, attribution, slots: None };
        return Split { parts: vec![part], warning: None };
    }
    let mut groups: BTreeMap<OpId, Vec<usize>> = BTreeMap::new();
    let (mut untagged, mut conflicts) = (Vec::new(), BTreeSet::new());
    for (index, tag) in tags.into_iter().enumerate() {
        match tag {
            RecordTag::Op(op) => groups.entry(op).or_default().push(index),
            RecordTag::Untagged => untagged.push(index),
            RecordTag::Conflict(ops) => conflicts.extend(ops),
        }
    }
    let mut warning = None;
    // Such a record can belong to each operation that it names, so each of them misses it.
    if !conflicts.is_empty() {
        warning = Some("a record names two or more operations, so none of them gets it");
        for op in &conflicts {
            lose(rec.attribute(Some(op), false));
        }
    }
    let mut targets: Vec<(Attribution, Vec<usize>)> = groups
        .into_iter()
        .map(|(op, indexes)| (rec.attribute(Some(&op), false), indexes))
        .collect();
    if !untagged.is_empty() {
        warning = warning.or(add_untagged(rec, untagged, &mut targets, release));
    }
    Split { parts: parts(records, targets), warning }
}

/// Untagged records follow the rule for any untagged call, asked once for all of them.
fn add_untagged(
    rec: &Recorder,
    mut untagged: Vec<usize>,
    targets: &mut Vec<(Attribution, Vec<usize>)>,
    release: impl Fn(Attribution),
) -> Option<&'static str> {
    let attribution = rec.attribute(None, false);
    match &attribution {
        Attribution::Boot => {}
        Attribution::Dropped => {
            return Some("records with no op tag in a tagged batch go to no operation");
        }
        Attribution::Op(_) => {
            if let Some((_, indexes)) = targets.iter_mut().find(|(a, _)| *a == attribution) {
                indexes.append(&mut untagged);
                indexes.sort_unstable();
                release(attribution);
            } else {
                targets.push((attribution, untagged));
            }
            return Some("records with no op tag in a tagged batch go to the one open operation");
        }
    }
    targets.push((attribution, untagged));
    None
}

fn parts(records: Vec<KafkaRecord>, targets: Vec<(Attribution, Vec<usize>)>) -> Vec<Part> {
    let mut seen: BTreeMap<(&str, i32), i64> = BTreeMap::new();
    let positions: Vec<i64> = records
        .iter()
        .map(|record| {
            let next = seen.entry((&record.topic, record.partition)).or_default();
            *next += 1;
            *next - 1
        })
        .collect();
    let mut records: Vec<Option<KafkaRecord>> = records.into_iter().map(Some).collect();
    targets
        .into_iter()
        .map(|(attribution, indexes)| {
            let (mut own, mut slots) = (Vec::with_capacity(indexes.len()), Vec::<Slot>::new());
            let mut held = BTreeSet::new();
            for index in indexes {
                // Each index is in one target only.
                let Some(record) = records[index].take() else { continue };
                if held.insert((record.topic.clone(), record.partition)) {
                    let (topic, partition) = (record.topic.clone(), record.partition);
                    slots.push(Slot { topic, partition, first: positions[index] });
                }
                own.push(record);
            }
            Part { call: Call::Kafka { records: own }, attribution, slots: Some(slots) }
        })
        .collect()
}

impl Part {
    /// The reply to record for this part, from the whole reply frame `wire` of the broker.
    /// `None` when the frame does not hold the result of each partition of the part.
    pub(crate) fn reply(
        &self,
        replies: Option<&[PartitionReply]>,
        correlation_id: i32,
        version: i16,
        wire: &[u8],
    ) -> Option<Reply> {
        let Some(slots) = &self.slots else {
            return Some(Reply::Kafka { version, wire: Body::from_bytes(wire) });
        };
        let mut topics: Vec<(String, Vec<i32>)> = Vec::new();
        let mut results = Vec::with_capacity(slots.len());
        // The reply groups partitions by topic, and its results follow that order.
        let mut ordered: Vec<&Slot> = slots.iter().collect();
        ordered.sort_by(|a, b| a.topic.cmp(&b.topic));
        for slot in ordered {
            let found =
                replies?.iter().find(|r| r.topic == slot.topic && r.partition == slot.partition)?;
            let (error, offset) = found.result;
            let shift = if error == 0 && offset >= 0 { slot.first } else { 0 };
            results.push((error, offset.saturating_add(shift)));
            match topics.last_mut() {
                Some((name, partitions)) if *name == slot.topic => partitions.push(slot.partition),
                _ => topics.push((slot.topic.clone(), vec![slot.partition])),
            }
        }
        let bytes = encode_produce_response(correlation_id, version, &topics, &results, (0, 0));
        Some(Reply::Kafka { version, wire: Body::from_bytes(&bytes) })
    }
}

/// The partition results of a whole reply frame, or `None` when it does not parse.
pub(crate) fn reply_partitions(wire: &[u8], version: i16) -> Option<Vec<PartitionReply>> {
    let (body, _) = frame(wire).ok()??;
    parse_produce_partitions(body, version).ok()
}
