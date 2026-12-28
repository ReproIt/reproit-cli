//! Kafka matching by record. A producer puts in one `Produce` request whatever waits at that
//! moment, and record mode gives each operation a call with its own records only. So a replayed
//! request can group the same records in another way than the recorded calls did.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use reproit_proxy::Replayed;
use reproit_proxy::kafka_codec::frame;
use reproit_proxy::kafka_produce::{
    CORRUPT_MESSAGE, PartitionReply, PartitionResult, encode_produce_response,
    parse_produce_partitions,
};
use reproit_record::{Body, Call, CallKey, Effect, KafkaRecord, Reply};

/// The recorded records that replay has matched, as (effect, record) in one phase list.
pub(crate) type Taken = BTreeSet<(usize, usize)>;

/// What makes two records the same for replay, as in the call key: not partition or headers.
type Identity = (String, Option<Vec<u8>>, Option<Vec<u8>>);

fn identity(record: &KafkaRecord) -> Identity {
    let bytes = |body: &Option<Body>| body.as_ref().and_then(|b| b.to_bytes().ok());
    (record.topic.clone(), bytes(&record.key), bytes(&record.value))
}

fn records(effect: &Effect) -> &[KafkaRecord] {
    match &effect.call {
        Call::Kafka { records } => records,
        _ => &[],
    }
}

/// The reply for a `Produce` of `live` records. A recorded call with the same key comes first.
/// Else each live record takes the first recorded record like it that no call has taken, in any
/// recorded call. `None` when one of them has none.
pub(crate) fn lookup(
    list: &[Effect],
    used: &mut [bool],
    taken: &mut Taken,
    key: &CallKey,
    live: &[KafkaRecord],
) -> Option<Replayed> {
    let touched: BTreeSet<usize> = taken.iter().map(|(effect, _)| *effect).collect();
    let same = |i: &usize| !used[*i] && !touched.contains(i) && list[*i].key == *key;
    if let Some(index) = (0..list.len()).find(same) {
        used[index] = true;
        taken.extend((0..records(&list[index]).len()).map(|record| (index, record)));
        return Some(Replayed::Recorded(list[index].reply.clone()));
    }
    let picked = pick(list, used, taken, live)?;
    let reply = compose(list, &picked);
    taken.extend(picked.iter().copied());
    for (effect, _) in picked {
        used[effect] = (0..records(&list[effect]).len()).all(|r| taken.contains(&(effect, r)));
    }
    Some(Replayed::Recorded(reply))
}

fn pick(
    list: &[Effect],
    used: &[bool],
    taken: &Taken,
    live: &[KafkaRecord],
) -> Option<Vec<(usize, usize)>> {
    if live.is_empty() {
        return None;
    }
    let mut free: BTreeMap<Identity, VecDeque<(usize, usize)>> = BTreeMap::new();
    for (i, effect) in list.iter().enumerate().filter(|(i, _)| !used[*i]) {
        for (j, record) in records(effect).iter().enumerate() {
            if !taken.contains(&(i, j)) {
                free.entry(identity(record)).or_default().push_back((i, j));
            }
        }
    }
    live.iter().map(|record| free.get_mut(&identity(record))?.pop_front()).collect()
}

/// The partition results of the recorded reply of `effect`, or `None` when it does not parse.
/// A publish with `acks=0` has an empty reply.
fn partitions(effect: &Effect) -> Option<Vec<PartitionReply>> {
    let Reply::Kafka { version, wire } = &effect.reply else { return None };
    let wire = wire.to_bytes().ok()?;
    if wire.is_empty() {
        return Some(Vec::new());
    }
    let (body, _) = frame(&wire).ok()??;
    parse_produce_partitions(body, *version).ok()
}

/// A reply that holds, for each recorded partition of a matched record, its recorded result. The
/// base offset is that of the first matched record of the partition.
fn compose(list: &[Effect], picked: &[(usize, usize)]) -> Reply {
    let version = picked.first().and_then(|(effect, _)| match &list[*effect].reply {
        Reply::Kafka { version, .. } => Some(*version),
        _ => None,
    });
    let version = version.unwrap_or_default();
    let mut parsed: BTreeMap<usize, Option<Vec<PartitionReply>>> = BTreeMap::new();
    let mut results: BTreeMap<(&str, i32), PartitionResult> = BTreeMap::new();
    for &(effect, index) in picked {
        let replies = parsed.entry(effect).or_insert_with(|| partitions(&list[effect]));
        let all = records(&list[effect]);
        let record = &all[index];
        let result = match replies {
            // Nothing was recorded (`acks=0`), so the publish succeeds.
            Some(replies) if replies.is_empty() => continue,
            Some(replies) => replies
                .iter()
                .find(|r| r.topic == record.topic && r.partition == record.partition)
                .map_or((CORRUPT_MESSAGE, 0), |r| r.result),
            None => (CORRUPT_MESSAGE, 0),
        };
        let before = all[..index]
            .iter()
            .filter(|r| r.topic == record.topic && r.partition == record.partition)
            .count();
        let (error, offset) = result;
        let shift = if error == 0 { i64::try_from(before).unwrap_or_default() } else { 0 };
        let result = (error, offset.saturating_add(shift));
        let kept = results.entry((&record.topic, record.partition)).or_insert(result);
        if kept.0 == 0 && (error != 0 || result.1 < kept.1) {
            *kept = result;
        }
    }
    let mut topics: Vec<(String, Vec<i32>)> = Vec::new();
    for &(topic, partition) in results.keys() {
        match topics.last_mut() {
            Some((name, partitions)) if name == topic => partitions.push(partition),
            _ => topics.push((topic.to_owned(), vec![partition])),
        }
    }
    let values: Vec<PartitionResult> = results.values().copied().collect();
    let bytes = encode_produce_response(0, version, &topics, &values, (0, 0));
    Reply::Kafka { version, wire: Body::from_bytes(&bytes) }
}

/// The records of `effect` that no replayed call has taken, as a call. `None` when replay took
/// none, so the whole call stands.
pub(crate) fn rest(effect: &Effect, index: usize, taken: &Taken) -> Option<Call> {
    let all = records(effect);
    let left: Vec<KafkaRecord> = all
        .iter()
        .enumerate()
        .filter(|(j, _)| !taken.contains(&(index, *j)))
        .map(|(_, record)| record.clone())
        .collect();
    (left.len() < all.len()).then_some(Call::Kafka { records: left })
}
