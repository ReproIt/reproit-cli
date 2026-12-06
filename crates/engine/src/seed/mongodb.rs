//! The MongoDB seed part (decision 228). `Documents::of` collects the
//! documents that the capture read, by `_id` with the first recorded value,
//! and `Documents::script` writes them with one `mongosh` script.
//! `Documents::incomplete` applies decision 96 to the live MongoDB calls:
//! only a read by `_id`, a read of a collection that the capture read in
//! full, or a read that gives its recorded result proves that no unread
//! document changed it. The CLI runs the server: nothing here does I/O.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use reproit_record::limits::SEEDED_ROWS;
use reproit_record::{Call, Capture, Operation, System};
use serde_json::{Map, Value};

use super::reach::{self, Places};
use crate::redact::is_masked;
use crate::serve::{Divergence, SeededCall};

/// Commands whose result depends on which documents match their filter.
const READS: &[&str] = &[
    "find",
    "aggregate",
    "count",
    "distinct",
    "findAndModify",
    "update",
    "delete",
];
/// Pipeline stages that return each document whole, so the documents of an
/// `aggregate` with only these stages are documents of its collection.
const WHOLE: &[&str] = &["$match", "$sort", "$limit", "$skip"];
/// Pipeline stages that read another collection.
const JOINS: &[&str] = &["$lookup", "$graphLookup", "$unionWith"];
/// Reply fields that a new server or a new cursor changes. A replica set adds
/// `electionId` and `opTime`, so the key order in `$keys` changes too.
const SERVER_FIELDS: &[&str] = &[
    "$clusterTime",
    "electionId",
    "opTime",
    "operationTime",
    "$keys",
];
/// Errors of a server or a connection that failed, not of the app's command.
const BROKEN_NAMES: &[&str] = &[
    "MongoNetworkError",
    "MongoNetworkTimeoutError",
    "MongoServerSelectionError",
    "MongoServerClosedError",
    "MongoTopologyClosedError",
    "MongoPoolClosedError",
];
/// Server error codes of a shutdown, a lost primary, or a network failure.
const BROKEN_CODES: &[i64] = &[6, 7, 89, 91, 189, 10107, 11600, 11602, 13435, 13436];

/// A database and a collection.
type Namespace = (String, String);

/// The MongoDB state that a capture read, in recorded order.
#[derive(Clone, Debug, Default)]
pub struct Documents {
    /// Each seeded document by its namespace and its `_id` as JSON text.
    seeded: BTreeMap<Namespace, BTreeMap<String, Document>>,
    /// The `_id` of each document that a recorded write made first. Replay
    /// makes it again, so it is not seeded.
    created: BTreeSet<(Namespace, String)>,
    /// Collections that a `find` with no filter read to the end.
    full: BTreeSet<Namespace>,
    /// The call keys of reads that returned a document with no `_id`.
    unplaced: BTreeSet<String>,
    /// Each recorded result by operation and call key, in effect order.
    results: BTreeMap<(String, String), Vec<Value>>,
    places: BTreeMap<String, String>,
}

/// One seeded document: its fields with the first recorded value, in the
/// order of the app's document.
#[derive(Clone, Debug, Default)]
struct Document {
    fields: Map<String, Value>,
    order: Vec<String>,
    /// True while every read of it had a projection.
    partial: bool,
}

/// A MongoDB call: its namespace, its command name, and its command document.
struct Command<'a> {
    ns: Option<Namespace>,
    op: String,
    body: &'a Value,
}

/// An open cursor of a recorded `find` or `aggregate`.
#[derive(Clone)]
struct Cursor {
    ns: Option<Namespace>,
    /// Its documents are whole documents of the collection.
    whole: bool,
    partial: bool,
    /// It reads the whole collection.
    full: bool,
}

impl Documents {
    pub fn of(capture: &Capture) -> Documents {
        let mut operations: Vec<&Operation> = capture.operations().collect();
        operations.sort_by_key(|operation| operation.span.map(|span| span.start_us));
        let mut documents = Documents {
            places: reach::places(capture),
            ..Documents::default()
        };
        let mut cursors = BTreeMap::new();
        for operation in operations {
            for effect in operation.effects.iter().filter(|effect| !effect.answered) {
                let Some(command) = command(&effect.call) else {
                    continue;
                };
                let key = (operation.id.to_string(), effect.call.key());
                let results = documents.results.entry(key).or_default();
                results.push(state(&effect.result));
                if let Some(reply) = effect.result["ok"].get("reply") {
                    documents.read(&command, &effect.call.key(), reply, &mut cursors);
                }
            }
        }
        documents
    }

    /// True when the capture holds no document to seed.
    pub fn is_empty(&self) -> bool {
        self.count() == 0
    }

    /// The number of seeded documents.
    pub fn count(&self) -> usize {
        self.seeded.values().map(BTreeMap::len).sum()
    }

    fn read(&mut self, command: &Command, call_key: &str, reply: &Value, cursors: &mut Cursors) {
        let (body, ns) = (command.body, command.ns.as_ref());
        match command.op.as_str() {
            "insert" => {
                for document in items(&body["documents"]) {
                    self.made(ns, &document["_id"]);
                }
            }
            "update" => {
                for upserted in items(&reply["upserted"]) {
                    self.made(ns, &upserted["_id"]);
                }
            }
            "findAndModify" => match reply["lastErrorObject"].get("upserted") {
                Some(id) => self.made(ns, id),
                // With `new` the value is the document after the change, so
                // the state before it is not known.
                None if !truthy(&body["new"]) => {
                    let partial = !is_empty(&body["fields"]);
                    self.place(ns, &reply["value"], partial, call_key);
                }
                None => {}
            },
            "find" | "aggregate" => {
                let pipeline = items(&body["pipeline"]);
                let whole = command.op == "find" || pipeline.iter().all(is_whole);
                let partial = command.op == "find" && !is_empty(&body["projection"]);
                let cut = ["limit", "skip"].iter().any(|f| !body[f].is_null());
                let full = command.op == "find" && !partial && !cut && is_empty(&body["filter"]);
                let cursor = Cursor {
                    ns: ns.cloned(),
                    whole,
                    partial,
                    full,
                };
                self.batch(&cursor, &reply["cursor"]["firstBatch"], call_key);
                self.follow(cursor, &reply["cursor"]["id"], cursors);
            }
            "getMore" => {
                let Some(cursor) = cursors.remove(&body["getMore"].to_string()) else {
                    return;
                };
                self.batch(&cursor, &reply["cursor"]["nextBatch"], call_key);
                self.follow(cursor, &reply["cursor"]["id"], cursors);
            }
            _ => {}
        }
    }

    fn batch(&mut self, cursor: &Cursor, batch: &Value, call_key: &str) {
        if !cursor.whole {
            return;
        }
        for document in items(batch) {
            self.place(cursor.ns.as_ref(), document, cursor.partial, call_key);
        }
    }

    /// Keeps a cursor that has more batches. A cursor of a full read that
    /// ends marks its collection as read in full.
    fn follow(&mut self, cursor: Cursor, id: &Value, cursors: &mut Cursors) {
        let number = id.get("$numberLong").and_then(Value::as_str);
        let ended = id.as_i64() == Some(0) || number == Some("0") || id.is_null();
        match (ended, cursor.full, &cursor.ns) {
            (true, true, Some(ns)) => {
                self.full.insert(ns.clone());
            }
            (true, ..) => {}
            (false, ..) => {
                cursors.insert(id.to_string(), cursor);
            }
        }
    }

    fn made(&mut self, ns: Option<&Namespace>, id: &Value) {
        let Some(ns) = ns.cloned().filter(|_| !id.is_null()) else {
            return;
        };
        let key = id.to_string();
        if !self
            .seeded
            .get(&ns)
            .is_some_and(|docs| docs.contains_key(&key))
        {
            self.created.insert((ns, key));
        }
    }

    /// Adds a read document by its `_id`, with the first value of each field.
    fn place(&mut self, ns: Option<&Namespace>, document: &Value, partial: bool, call_key: &str) {
        let (Some(ns), Some(fields)) = (ns, document.as_object()) else {
            return;
        };
        let Some(id) = fields.get("_id") else {
            self.unplaced.insert(call_key.to_owned());
            return;
        };
        let key = id.to_string();
        if self.created.contains(&(ns.clone(), key.clone())) {
            return;
        }
        let seeded = self.seeded.entry(ns.clone()).or_default();
        let new = !seeded.contains_key(&key);
        let seeded = seeded.entry(key).or_default();
        let was_partial = new || seeded.partial;
        seeded.partial = was_partial && partial;
        let order = ordered_keys(fields);
        for name in &order {
            seeded
                .fields
                .entry((*name).clone())
                .or_insert(fields[*name].clone());
        }
        // The first read, or the first whole document, gives the app's field
        // order. The fields of other reads follow.
        let first = new || (was_partial && !partial);
        let mut names: Vec<String> = if first {
            order.into_iter().cloned().collect()
        } else {
            Vec::new()
        };
        names.append(&mut seeded.order);
        let mut seen = BTreeSet::new();
        names.retain(|name| seen.insert(name.clone()));
        let missing = seeded
            .fields
            .keys()
            .filter(|name| !seen.contains(*name))
            .cloned();
        names.extend(missing.collect::<Vec<_>>());
        seeded.order = names;
    }

    /// A `mongosh` script that upserts each seeded document by `_id`, with
    /// document validation off, as Postgres seeds with foreign keys off.
    pub fn script(&self) -> String {
        let mut data = String::from("[");
        for (index, ((database, collection), documents)) in self.seeded.iter().enumerate() {
            let comma = if index == 0 { "" } else { "," };
            let _ = write!(
                data,
                "{comma}[{},{},[",
                quoted(database),
                quoted(collection)
            );
            for (at, document) in documents.values().enumerate() {
                data.push_str(if at == 0 { "" } else { "," });
                write_document(document, &mut data);
            }
            data.push_str("]]");
        }
        data.push(']');
        format!(
            "const data = EJSON.parse({}, {{ relaxed: false }});\n\
             for (const [name, collection, documents] of data) {{\n\
             \x20 const writes = documents.map((doc) => ({{ replaceOne: {{ filter: {{ _id: doc._id }}, \
             replacement: doc, upsert: true }} }}));\n\
             \x20 db.getSiblingDB(name).getCollection(collection).bulkWrite(writes, \
             {{ ordered: true, bypassDocumentValidation: true }});\n\
             }}\n",
            quoted(&data)
        )
    }

    /// The first reason the live MongoDB calls can depend on documents that
    /// the capture never read, if any. `rows` are the rows and cache keys
    /// that the other seed parts write: all share `SEEDED_ROWS`.
    pub fn incomplete(&self, calls: &[SeededCall], rows: usize) -> Option<Divergence> {
        let count = self.count() + rows;
        if count > SEEDED_ROWS {
            return Some(Divergence::text(format!(
                "the capture read {count} rows, cache keys, and documents, above the seeded \
                 limit of {SEEDED_ROWS}"
            )));
        }
        let mut places = Places::default();
        let mongodb = calls.iter().filter_map(|c| Some((c, command(&c.call)?)));
        mongodb.into_iter().find_map(|(live, command)| {
            let nth = places.next(live);
            let key = (live.operation_id.to_string(), live.call.key());
            let recorded = self.results.get(&key).and_then(|list| list.get(nth));
            let same = recorded.is_some_and(|recorded| *recorded == state(&live.result));
            (!same)
                .then(|| self.call_incomplete(live, &command))
                .flatten()
        })
    }

    fn call_incomplete(&self, live: &SeededCall, command: &Command) -> Option<Divergence> {
        if !READS.contains(&command.op.as_str()) {
            return None;
        }
        let place = self.places.get(live.operation_id.as_str());
        let place = place.map_or_else(|| live.operation_id.to_string(), String::clone);
        let summary = format!("{}, in {place}", live.call.summary());
        let Some(ns) = &command.ns else {
            let reason = format!("{summary}: a database aggregate can read any collection");
            return Some(Divergence::text(reason));
        };
        let pipeline = command.body["pipeline"].to_string();
        if let Some(stage) = JOINS
            .iter()
            .find(|stage| pipeline.contains(&format!("\"{stage}\"")))
        {
            let reason = format!("{summary}: {stage} can read documents of another collection");
            return Some(Divergence::text(reason));
        }
        let name = format!("{}.{}", ns.0, ns.1);
        let known = |id: &String| {
            let seeded = self
                .seeded
                .get(ns)
                .is_some_and(|docs| docs.contains_key(id));
            seeded || self.created.contains(&(ns.clone(), id.clone()))
        };
        let filters = filters(command);
        let by_id = !filters.is_empty()
            && (filters.iter()).all(|f| ids(f).is_some_and(|ids| ids.iter().all(known)));
        if self.full.contains(ns) || by_id {
            return self.partial_fields(live, command, ns, &summary);
        }
        let reason = if self.unplaced.contains(&live.call.key()) {
            format!(
                "{summary}: seeded replay could not seed the documents that this read returned \
                 in the capture, because they hold no _id. Keep _id in the projection, then \
                 record the failure again"
            )
        } else {
            format!(
                "{summary}: it can read documents of {name} that the capture never read, \
                 because its filter has no _id of a seeded document. Seeded replay proves a \
                 MongoDB read only when it filters by _id, or when the capture read the whole \
                 collection. Change the query and record the failure again"
            )
        };
        Some(Divergence::text(reason))
    }

    /// A seeded document that only projected reads gave lacks the fields that
    /// the capture never read, so a read of those fields proves nothing.
    fn partial_fields(
        &self,
        live: &SeededCall,
        command: &Command,
        ns: &Namespace,
        summary: &str,
    ) -> Option<Divergence> {
        let projection = command
            .body
            .get("projection")
            .or(command.body.get("fields"));
        let wanted: Option<Vec<&String>> = match projection.and_then(Value::as_object) {
            Some(fields) if fields.values().all(truthy) => Some(
                fields
                    .keys()
                    .filter(|f| *f != "_id" && *f != "$keys")
                    .collect(),
            ),
            _ => None,
        };
        let reply = &live.result["ok"]["reply"];
        let cursor = &reply["cursor"];
        let batches = [&cursor["firstBatch"], &cursor["nextBatch"]];
        let documents = batches.into_iter().flat_map(items).chain([&reply["value"]]);
        let seeded = self.seeded.get(ns)?;
        documents
            .filter_map(|d| seeded.get(&d.get("_id")?.to_string()))
            .find_map(|doc| {
                let lacks = match &wanted {
                    Some(fields) => fields.iter().any(|f| !doc.fields.contains_key(*f)),
                    None => true,
                };
                (doc.partial && lacks).then(|| {
                    Divergence::text(format!(
                        "{summary}: a document of {}.{} was seeded from reads with a projection, \
                     so it lacks the fields that the capture never read",
                        ns.0, ns.1
                    ))
                })
            })
    }
}

type Cursors = BTreeMap<String, Cursor>;

/// The first live MongoDB call whose error comes from the server or the
/// connection, as a summary and the error text (decision 183).
pub fn server_failure(calls: &[SeededCall]) -> Option<String> {
    calls
        .iter()
        .filter(|c| command(&c.call).is_some())
        .find_map(|call| {
            let error = (call.result.get("error")).or_else(|| call.result["ok"].get("error"))?;
            let name = error["name"].as_str().unwrap_or_default();
            let code = error["code"].as_i64().unwrap_or_default();
            let broken = BROKEN_NAMES.contains(&name) || BROKEN_CODES.contains(&code);
            let text = error["message"].as_str().unwrap_or(name);
            broken.then(|| format!("{}: {text}", call.call.summary()))
        })
}

/// The statement and command of a MongoDB call (decision 214).
fn command(call: &Call) -> Option<Command<'_>> {
    let (System::Mongodb, statement, params) = call.statement()? else {
        return None;
    };
    let statement: Value = serde_json::from_str(statement).ok()?;
    let database = statement["db"].as_str()?;
    let collection = statement["collection"].as_str();
    Some(Command {
        ns: collection.map(|c| (database.to_owned(), c.to_owned())),
        op: statement["op"].as_str()?.to_owned(),
        body: params.first()?,
    })
}

/// A result without the fields that a new server or cursor changes.
fn state(result: &Value) -> Value {
    let mut result = result.clone();
    if let Some(reply) = result
        .pointer_mut("/ok/reply")
        .and_then(Value::as_object_mut)
    {
        reply.retain(|field, _| !SERVER_FIELDS.contains(&field.as_str()));
        if let Some(cursor) = reply.get_mut("cursor").and_then(Value::as_object_mut) {
            cursor.remove("id");
            cursor.remove("$keys");
        }
    }
    result
}

/// The filters that choose the documents of a read command.
fn filters<'a>(command: &Command<'a>) -> Vec<&'a Value> {
    let body = command.body;
    match command.op.as_str() {
        "find" => vec![&body["filter"]],
        "count" | "distinct" | "findAndModify" => vec![&body["query"]],
        "update" => items(&body["updates"]).iter().map(|u| &u["q"]).collect(),
        "delete" => items(&body["deletes"]).iter().map(|d| &d["q"]).collect(),
        "aggregate" => items(&body["pipeline"])
            .first()
            .map(|s| &s["$match"])
            .into_iter()
            .collect(),
        _ => Vec::new(),
    }
}

/// The `_id` values that a filter allows, as JSON text: one value, `$eq`, or
/// `$in`. Another operator is taken as a value that no document has.
fn ids(filter: &Value) -> Option<Vec<String>> {
    let id = filter.get("_id")?;
    if let Some(value) = id.get("$eq") {
        return Some(vec![value.to_string()]);
    }
    match id.get("$in") {
        Some(list) => Some(list.as_array()?.iter().map(Value::to_string).collect()),
        None => Some(vec![id.to_string()]),
    }
}

fn is_whole(stage: &Value) -> bool {
    let first = stage
        .as_object()
        .and_then(|s| ordered_keys(s).into_iter().next());
    first.is_some_and(|name| WHOLE.contains(&name.as_str()))
}

/// True for a value that is absent, null, or an empty document.
fn is_empty(value: &Value) -> bool {
    value.is_null()
        || value
            .as_object()
            .is_some_and(|m| m.keys().all(|k| k == "$keys"))
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::Null => false,
        _ => true,
    }
}

fn items(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

/// The keys of a recorded document in the app's order: `$keys` first (the
/// SDK keeps the order there when it is not sorted), then the rest.
fn ordered_keys(fields: &Map<String, Value>) -> Vec<&String> {
    let listed = items(fields.get("$keys").unwrap_or(&Value::Null)).iter();
    let listed = listed.filter_map(Value::as_str);
    let listed = listed.filter_map(|name| fields.get_key_value(name).map(|(key, _)| key));
    let mut names: Vec<&String> = listed.chain(fields.keys()).collect();
    let mut seen = BTreeSet::new();
    names.retain(|name| *name != "$keys" && seen.insert(*name));
    names
}

fn write_document(document: &Document, out: &mut String) {
    out.push('{');
    let fields = document
        .order
        .iter()
        .filter_map(|name| Some((name, document.fields.get(name)?)));
    for (index, (name, value)) in fields.enumerate() {
        out.push_str(if index == 0 { "" } else { "," });
        out.push_str(&quoted(name));
        out.push(':');
        write_value(value, out);
    }
    out.push('}');
}

/// Extended JSON text in the app's key order. A type wrapper that redaction
/// masked inside gives the mask, as the SDK reads it in replay.
fn write_value(value: &Value, out: &mut String) {
    match value {
        Value::Object(fields) => {
            let wrapper = ordered_keys(fields)
                .first()
                .is_some_and(|k| k.starts_with('$'));
            if let Some(mask) = masked(value).filter(|_| wrapper) {
                out.push_str(&quoted(&mask));
                return;
            }
            let order = ordered_keys(fields).into_iter().cloned().collect();
            let fields = fields.clone();
            write_document(
                &Document {
                    fields,
                    order,
                    partial: false,
                },
                out,
            );
        }
        Value::Array(list) => {
            out.push('[');
            for (index, item) in list.iter().enumerate() {
                out.push_str(if index == 0 { "" } else { "," });
                write_value(item, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

fn masked(value: &Value) -> Option<String> {
    match value {
        Value::String(text) if is_masked(text) => Some(text.clone()),
        Value::Object(fields) => fields.values().find_map(masked),
        _ => None,
    }
}

fn quoted(text: &str) -> String {
    Value::String(text.to_owned()).to_string()
}

#[cfg(test)]
mod tests;
