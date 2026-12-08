//! The MongoDB seed part (decision 228). `Documents::of` collects the read
//! documents by `_id`, and `Documents::script` writes them. `incomplete`
//! applies decision 96: a read by `_id` or a unique index (decision 293), of a
//! collection read in full, with its recorded result, or with the documents of
//! its answer (decision 268) proves that no unread document changed it.
//! The CLI runs the server: nothing here does I/O.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use reproit_record::limits::SEEDED_ROWS;
use reproit_record::{Call, Capture, Operation, System};
use serde_json::{Map, Value, json};

use super::reach::{self, Places};
use super::{Unread, items};
use crate::redact::is_masked;
use crate::serve::{Divergence, SeededCall};

/// Commands whose result depends on which documents match their filter.
const READS: &str = "find aggregate count distinct findAndModify update delete";
/// Pipeline stages that return each document whole, so the documents of an
/// `aggregate` with only these stages are documents of its collection.
const WHOLE: &[&str] = &["$match", "$sort", "$limit", "$skip"];
/// Pipeline stages that read another collection.
const JOINS: &[&str] = &["$lookup", "$graphLookup", "$unionWith"];
/// Reply fields that a new server or a new cursor changes. A replica set adds
/// `electionId` and `opTime`, so the key order in `$keys` changes too.
const SERVER_FIELDS: &str = "$clusterTime electionId opTime operationTime $keys";
/// Errors of a server or a connection that failed, not of the app's command.
const BROKEN_NAMES: &str = "MongoNetworkError MongoNetworkTimeoutError MongoServerSelectionError \
    MongoServerClosedError MongoTopologyClosedError MongoPoolClosedError";
/// Server error codes of a shutdown, a lost primary, or a network failure.
const BROKEN_CODES: &[i64] = &[6, 7, 89, 91, 189, 10107, 11600, 11602, 13435, 13436];

/// A database and a collection.
pub type Namespace = (String, String);
type Found = Option<Divergence>;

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
    /// The `_id` of each answered document by the call key of its read.
    answered: BTreeMap<String, Vec<String>>,
    /// The fields of each unique index of the seeded schema (`indexed`).
    unique: Vec<(Namespace, Vec<String>)>,
    places: BTreeMap<String, String>,
    /// The type classes of each field by namespace (decision 311).
    types: BTreeMap<Namespace, Types>,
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
            for effect in &operation.effects {
                let (Some(command), key) = (command(&effect.call), effect.call.key()) else {
                    continue;
                };
                if effect.is_answer() {
                    documents.answer(&command, key, effect.result());
                    continue;
                }
                documents.typed(&command, effect.result());
                let place = (operation.id.to_string(), key.clone());
                let results = documents.results.entry(place).or_default();
                results.push(state(effect.result()));
                if let Some(reply) = effect.result()["ok"].get("reply") {
                    documents.read(&command, &key, reply, &mut cursors);
                }
            }
        }
        documents
    }

    /// With the unique indexes of the seeded server after a run (decision 293).
    #[must_use]
    pub fn indexed(self, unique: Vec<(Namespace, Vec<String>)>) -> Documents {
        Documents { unique, ..self }
    }

    pub fn count(&self) -> usize {
        self.seeded.values().map(BTreeMap::len).sum()
    }

    /// Keeps the classes of a recorded call: in equality filters (a value,
    /// `$eq`, or `$in`), inserted documents, and a `findAndModify` value. A
    /// cursor batch keeps its classes in `batch`.
    fn typed(&mut self, command: &Command, result: &Value) {
        let Some(ns) = &command.ns else { return };
        let held = self.types.entry(ns.clone()).or_default();
        for filter in filters(command).into_iter().filter_map(Value::as_object) {
            for (name, value) in filter.iter().filter(|(name, _)| !name.starts_with('$')) {
                let one = std::slice::from_ref(value.get("$eq").unwrap_or(value));
                let values = value.get("$in").map_or(one, items).iter();
                held.entry(name.clone())
                    .or_default()
                    .extend(values.filter_map(class));
            }
        }
        let value = &result["ok"]["reply"]["value"];
        for document in items(&command.body["documents"]).iter().chain([value]) {
            add(held, "", document, 0);
        }
    }

    /// Seeds the documents of an answer as read documents (decision 268).
    fn answer(&mut self, command: &Command, call_key: String, result: &Value) {
        let documents = items(&result["ok"]["documents"]);
        let partial = command.op == "find" && !is_empty(&command.body["projection"]);
        for document in documents {
            self.place(command.ns.as_ref(), document, partial, &call_key);
        }
        let ids = documents.iter().map(|document| document["_id"].to_string());
        self.answered.entry(call_key).or_default().extend(ids);
    }

    /// True when the capture read, made, or answered the document.
    fn has(&self, ns: &Namespace, id: &str) -> bool {
        let seeded = self.seeded.get(ns).is_some_and(|d| d.contains_key(id));
        seeded || self.created.contains(&(ns.clone(), id.to_owned()))
    }

    fn read(&mut self, command: &Command, call_key: &str, reply: &Value, cursors: &mut Cursors) {
        let (body, ns) = (command.body, command.ns.as_ref());
        match command.op.as_str() {
            "insert" => self.made(ns, items(&body["documents"])),
            "update" => self.made(ns, items(&reply["upserted"])),
            "findAndModify" => match reply["lastErrorObject"].get("upserted") {
                Some(id) => self.made(ns, &[json!({"_id": id})]),
                // With `new` the value is the document after the change, so
                // the state before it is not known.
                None if !truthy(&body["new"]) => {
                    let partial = !is_empty(&body["fields"]);
                    self.place(ns, &reply["value"], partial, call_key);
                }
                None => {}
            },
            "find" | "aggregate" => {
                let whole = whole(command);
                let partial = command.op == "find" && !is_empty(&body["projection"]);
                let cut = ["limit", "skip"].iter().any(|f| !body[f].is_null());
                let full = command.op == "find" && !partial && !cut && is_empty(&body["filter"]);
                let cursor = Cursor {
                    ns: ns.cloned(),
                    whole,
                    partial,
                    full,
                };
                self.page(cursor, &reply["cursor"], "firstBatch", call_key, cursors);
            }
            "getMore" => {
                if let Some(cursor) = cursors.remove(&body["getMore"].to_string()) {
                    self.page(cursor, &reply["cursor"], "nextBatch", call_key, cursors);
                }
            }
            _ => {}
        }
    }

    /// Places the documents of a batch, then keeps a cursor that has more
    /// batches. A cursor of a full read that ends marks its collection as
    /// read in full.
    fn page(
        &mut self,
        cursor: Cursor,
        reply: &Value,
        batch: &str,
        key: &str,
        cursors: &mut Cursors,
    ) {
        for document in items(&reply[batch]).iter().filter(|_| cursor.whole) {
            if let Some(ns) = &cursor.ns {
                add(self.types.entry(ns.clone()).or_default(), "", document, 0);
            }
            self.place(cursor.ns.as_ref(), document, cursor.partial, key);
        }
        let id = &reply["id"];
        let number = id.get("$numberLong").and_then(Value::as_str);
        let ended = id.as_i64() == Some(0) || number == Some("0") || id.is_null();
        if !ended {
            cursors.insert(id.to_string(), cursor);
        } else if let (true, Some(ns)) = (cursor.full, cursor.ns) {
            self.full.insert(ns);
        }
    }

    fn made(&mut self, ns: Option<&Namespace>, documents: &[Value]) {
        let ids = documents.iter().map(|d| &d["_id"]);
        for id in ids.filter(|id| !id.is_null()).map(Value::to_string) {
            if let Some(ns) = ns.filter(|ns| !self.has(ns, &id)) {
                self.created.insert((ns.clone(), id));
            }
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
            let value = fields[*name].clone();
            seeded.fields.entry((*name).clone()).or_insert(value);
        }
        // The first read, or the first whole document, gives the app's field
        // order. The fields of other reads follow.
        let first = new || (was_partial && !partial);
        let mut names: Vec<String> = order.into_iter().filter(|_| first).cloned().collect();
        names.append(&mut seeded.order);
        let mut seen = BTreeSet::new();
        names.retain(|name| seen.insert(name.clone()));
        let missing = seeded.fields.keys().filter(|name| !seen.contains(*name));
        names.extend(missing.cloned());
        seeded.order = names;
    }

    /// A `mongosh` script that upserts each seeded document by `_id`, with
    /// document validation off, as Postgres seeds with foreign keys off.
    /// MongoDB indexes a missing field as null, so each field of a unique
    /// index that a document lacks gets a stand-in from its `_id` (decision
    /// 319). A sparse or partial index skips such a document.
    pub fn script(&self) -> String {
        let mut data = String::from("[");
        for (index, ((database, collection), documents)) in self.seeded.iter().enumerate() {
            let comma = if index == 0 { "" } else { "," };
            let (database, collection) = (quoted(database), quoted(collection));
            let _ = write!(data, "{comma}[{database},{collection},[");
            for (at, document) in documents.values().enumerate() {
                data.push_str(if at == 0 { "" } else { "," });
                write_document(&document.fields, &document.order, &mut data);
            }
            data.push_str("]]");
        }
        data.push(']');
        format!(
            "const data = EJSON.parse({}, {{ relaxed: false }});\n{STAND_INS}\
             for (const [name, collection, documents] of data) {{\n\
             \x20 const target = db.getSiblingDB(name).getCollection(collection);\n\
             \x20 const fields = uniqueFields(target);\n\
             \x20 const writes = documents.map((doc) => ({{ replaceOne: {{ filter: {{ _id: doc._id }}, \
             replacement: standIns(doc, fields), upsert: true }} }}));\n\
             \x20 target.bulkWrite(writes, {{ ordered: true, bypassDocumentValidation: true }});\n\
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
        // A document that a live insert made is made as well (decision 304).
        let mut replayed = self.clone();
        let mongodb = calls.iter().filter_map(|c| Some((c, command(&c.call)?)));
        mongodb.into_iter().find_map(|(live, command)| {
            if command.op == "insert" && live.result.get("ok").is_some() {
                replayed.made(command.ns.as_ref(), items(&command.body["documents"]));
            }
            let nth = places.next(live);
            let key = (live.operation_id.to_string(), live.call.key());
            let recorded = self.results.get(&key).and_then(|list| list.get(nth));
            let same = recorded.is_some_and(|recorded| *recorded == state(&live.result));
            (!same)
                .then(|| replayed.call_incomplete(live, &command))
                .flatten()
        })
    }

    fn call_incomplete(&self, live: &SeededCall, command: &Command) -> Found {
        if !listed(READS, &command.op) {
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
        let joins = |stage: &&&str| pipeline.contains(&format!("\"{stage}\""));
        if let Some(stage) = JOINS.iter().find(joins) {
            let reason = format!("{summary}: {stage} can read documents of another collection");
            return Some(Divergence::text(reason));
        }
        let known = |id: &String| self.has(ns, id);
        let filters = filters(command);
        let by_id = |f: &&Value| ids(f).is_some_and(|ids| ids.iter().all(known));
        let by_key = |f: &&Value| by_id(f) || self.by_unique_key(ns, f, live);
        if self.full.contains(ns) || (!filters.is_empty() && filters.iter().all(by_key)) {
            return self.partial_fields(live, command, &summary);
        }
        let key = live.call.key();
        if let Some(ids) = self.answered.get(&key) {
            let found = returned(live).filter_map(|d| Some(d.get("_id")?.to_string()));
            let found: BTreeSet<String> = found.collect();
            if ids.iter().all(|id| found.contains(id)) {
                return self.partial_fields(live, command, &summary);
            }
            return Some(Divergence::text(format!(
                "{summary}: its result lacks a document of its answer, so the answer does not \
                 match its filter. Answer with the documents that the read returns"
            )));
        }
        if self.unplaced.contains(&key) {
            return Some(Divergence::text(format!(
                "{summary}: seeded replay could not seed the documents that this read returned \
                 in the capture, because they hold no _id. Keep _id in the projection, then \
                 record the failure again"
            )));
        }
        let reason = format!(
            "{summary}: it can read documents of {}.{} that the capture never read, because \
             its filter has no _id or unique key of a seeded document. Seeded replay proves a \
             MongoDB read only when it filters by _id or a unique index, or when the capture \
             read the whole collection",
            ns.0, ns.1
        );
        // A new read that returns documents takes them as an answer (decision
        // 268). A recorded read takes none, so the way forward is a new query.
        let recorded = self.results.keys().any(|(_, recorded)| *recorded == key);
        if whole(command) && !recorded {
            let reason = format!("{reason}, or when an answer gives what it returns");
            let (operation, call) = (&live.operation_id, &live.call);
            let found: Vec<&Value> = returned(live).filter(|d| d.get("_id").is_some()).collect();
            let found = (!found.is_empty()).then(|| json!({"ok": {"documents": found}}));
            let unread = Some((Unread::Documents(ns.0.clone(), ns.1.clone()), found));
            return Some(Divergence::at(reason, operation, call, unread));
        }
        Some(Divergence::text(format!(
            "{reason}. Change the query and record the failure again"
        )))
    }

    /// True when the filter fixes a unique index of each found document, and
    /// the capture read or made each (decision 293).
    fn by_unique_key(&self, ns: &Namespace, filter: &Value, live: &SeededCall) -> bool {
        let value = |f: &String| filter.get(f).map(|v| v.get("$eq").unwrap_or(v));
        let keys = self.unique.iter().filter(|(n, _)| n == ns);
        let fixed = |d: &Value, key: &[String]| key.iter().all(|f| value(f) == d.get(f));
        let keyed = |d: &Value| keys.clone().any(|(_, key)| fixed(d, key));
        let mut found = returned(live).filter(|d| d.is_object()).peekable();
        found.peek().is_some() && found.all(|d| keyed(d) && self.has(ns, &d["_id"].to_string()))
    }

    /// A seeded document that only projected reads gave lacks the fields that
    /// the capture never read, so a read of those fields proves nothing.
    fn partial_fields(&self, live: &SeededCall, command: &Command, summary: &str) -> Found {
        let (body, ns) = (command.body, command.ns.as_ref()?);
        let projection = body.get("projection").or(body.get("fields"));
        let named = |f: &&String| *f != "_id" && *f != "$keys";
        let fields = projection.and_then(Value::as_object);
        let fields = fields.filter(|fields| fields.values().all(truthy));
        let wanted: Option<Vec<&String>> = fields.map(|f| f.keys().filter(named).collect());
        let lacks = |doc: &Document| match &wanted {
            Some(fields) => fields.iter().any(|f| !doc.fields.contains_key(*f)),
            None => true,
        };
        let seeded = self.seeded.get(ns)?;
        let mut found = returned(live).filter_map(|d| seeded.get(&d.get("_id")?.to_string()));
        found.any(|doc| doc.partial && lacks(doc)).then(|| {
            Divergence::text(format!(
                "{summary}: a document of {}.{} was seeded from reads with a projection, so it \
                 lacks the fields that the capture never read",
                ns.0, ns.1
            ))
        })
    }
}

type Cursors = BTreeMap<String, Cursor>;

/// Checks the documents of an answer for a read where seeded replay stopped
/// (decision 268): no two may have the same `_id`, and each field keeps the
/// BSON type class that the capture recorded for it (decision 311). A document
/// that the capture read or made keeps its recorded fields (decision 293).
pub fn answer_documents(
    capture: &Capture,
    ns: &Namespace,
    result: &Value,
) -> Result<Value, String> {
    let documents = items(&result["ok"]["documents"]);
    let mut seen = BTreeSet::new();
    let mut ids = documents.iter().map(|d| d["_id"].to_string());
    if let Some(at) = ids.position(|id| !seen.insert(id)) {
        return Err(format!("document {at} has the _id of an earlier document"));
    }
    mismatch(&Documents::of(capture), ns, documents).map_or_else(|| Ok(result.clone()), Err)
}

/// The documents of a live read: its batch, or the value of a `findAndModify`.
fn returned(live: &SeededCall) -> impl Iterator<Item = &Value> {
    let reply = &live.result["ok"]["reply"];
    let cursor = &reply["cursor"];
    let batches = [&cursor["firstBatch"], &cursor["nextBatch"]];
    batches.into_iter().flat_map(items).chain([&reply["value"]])
}

/// The first live MongoDB call whose error comes from the server or the
/// connection, as a summary and the error text (decision 183).
pub fn server_failure(calls: &[SeededCall]) -> Option<String> {
    let mut mongodb = calls.iter().filter(|c| command(&c.call).is_some());
    mongodb.find_map(|call| {
        let error = (call.result.get("error")).or_else(|| call.result["ok"].get("error"))?;
        let name = error["name"].as_str().unwrap_or_default();
        let code = error["code"].as_i64().unwrap_or_default();
        let broken = listed(BROKEN_NAMES, name) || BROKEN_CODES.contains(&code);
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
    let reply = result.pointer_mut("/ok/reply");
    if let Some(reply) = reply.and_then(Value::as_object_mut) {
        reply.retain(|field, _| !listed(SERVER_FIELDS, field));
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
    let first = items(&body["pipeline"]).first();
    match command.op.as_str() {
        "find" => vec![&body["filter"]],
        "count" | "distinct" | "findAndModify" => vec![&body["query"]],
        "update" => items(&body["updates"]).iter().map(|u| &u["q"]).collect(),
        "delete" => items(&body["deletes"]).iter().map(|d| &d["q"]).collect(),
        "aggregate" => first.map(|s| &s["$match"]).into_iter().collect(),
        _ => Vec::new(),
    }
}

/// The `_id` values that a filter allows, as JSON text: one value, `$eq`, or
/// `$in`. Another operator is taken as a value that no document has.
fn ids(filter: &Value) -> Option<Vec<String>> {
    let id = filter.get("_id")?;
    match (id.get("$eq"), id.get("$in")) {
        (Some(value), _) => Some(vec![value.to_string()]),
        (None, Some(list)) => Some(list.as_array()?.iter().map(Value::to_string).collect()),
        (None, None) => Some(vec![id.to_string()]),
    }
}

/// True for a `find`, or an `aggregate` with only `WHOLE` stages.
fn whole(command: &Command) -> bool {
    let is_whole = |stage: &Value| {
        let keys = stage.as_object().map(ordered_keys).unwrap_or_default();
        keys.first().is_some_and(|k| WHOLE.contains(&k.as_str()))
    };
    let pipeline = items(&command.body["pipeline"]);
    command.op == "find" || (command.op == "aggregate" && pipeline.iter().all(is_whole))
}

fn listed(list: &str, word: &str) -> bool {
    list.split_whitespace().any(|item| item == word)
}

/// True for a value that is absent, null, or an empty document.
fn is_empty(value: &Value) -> bool {
    let keys = value.as_object().map(|m| m.keys().all(|k| k == "$keys"));
    value.is_null() || keys == Some(true)
}

fn truthy(value: &Value) -> bool {
    !matches!(value, Value::Bool(false) | Value::Null) && value.as_f64() != Some(0.0)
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

fn write_document(fields: &Map<String, Value>, order: &[String], out: &mut String) {
    out.push('{');
    let named = order.iter().filter_map(|n| Some((n, fields.get(n)?)));
    for (index, (name, value)) in named.enumerate() {
        out.push_str(if index == 0 { "" } else { "," });
        let _ = write!(out, "{}:", quoted(name));
        write_value(value, out);
    }
    out.push('}');
}

/// Extended JSON text in the app's key order. A type wrapper that redaction
/// masked inside gives the mask, as the SDK reads it in replay.
fn write_value(value: &Value, out: &mut String) {
    match value {
        Value::Object(fields) => {
            let keys = ordered_keys(fields);
            let wrapper = keys.first().is_some_and(|k| k.starts_with('$'));
            if let Some(mask) = masked(value).filter(|_| wrapper) {
                out.push_str(&quoted(&mask));
                return;
            }
            let order: Vec<String> = keys.into_iter().cloned().collect();
            write_document(fields, &order, out);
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

/// `mongosh` code that fills each field of a unique index that a document
/// lacks. A missing collection has no index, and a dotted field is left out.
const STAND_INS: &str = "const uniqueFields = (target) => { let all = [];
  try { all = target.getIndexes(); } catch (error) { all = []; }
  const unique = all.filter((i) => i.unique && !i.sparse && !i.partialFilterExpression);
  const fields = new Set(unique.flatMap((i) => Object.keys(i.key)));
  return [...fields].filter((f) => f !== '_id' && !f.includes('.')); };
const standIns = (doc, fields) => { for (const f of fields.filter((f) => !(f in doc))) {
  doc[f] = 'reproit-stand-in-' + EJSON.stringify(doc._id); } return doc; };
";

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

// The BSON types of an answer (decision 311). MongoDB matches a value only
// with a stored value of the same type class: a string never matches an
// `ObjectId`, and all numbers match each other.

/// The server stops nesting at 100 levels.
const DEPTH: usize = 100;
const DOCUMENT: &str = "a document";

/// The class names of each field path of one collection.
type Types = BTreeMap<String, BTreeSet<&'static str>>;

/// The first field of an answered document with a class that the capture
/// never held for that field of `ns`, as a reason.
fn mismatch(documents: &Documents, ns: &Namespace, answer: &[Value]) -> Option<String> {
    let held = documents.types.get(ns)?;
    answer.iter().enumerate().find_map(|(at, document)| {
        let mut answered = Types::new();
        add(&mut answered, "", document, 0);
        answered.into_iter().find_map(|(path, classes)| {
            let held = held.get(&path)?;
            let class = classes.into_iter().find(|class| !held.contains(class))?;
            let held = held.iter().copied().collect::<Vec<_>>().join(" or ");
            Some(format!(
                "document {at}: {path} is {class}, but the capture holds it as {held} in {}.{}, \
                 and MongoDB matches no value of another type. Write it as MongoDB stores it, \
                 in Extended JSON such as {{\"$oid\": \"<hex>\"}} or {{\"$date\": \"<time>\"}}",
                ns.0, ns.1
            ))
        })
    })
}

/// The class of each field by its dotted path, also in nested documents.
fn add(types: &mut Types, prefix: &str, document: &Value, depth: usize) {
    let fields = document
        .as_object()
        .filter(|_| depth <= DEPTH)
        .into_iter()
        .flatten();
    for (name, value) in fields.filter(|(name, _)| *name != "$keys") {
        let (path, Some(class)) = (format!("{prefix}{name}"), class(value)) else {
            continue;
        };
        if class == DOCUMENT {
            add(types, &format!("{path}."), value, depth + 1);
        }
        types.entry(path).or_default().insert(class);
    }
}

/// The type class of MongoDB's comparison order. None for null, which also
/// matches a missing field, an array, which matches by its items, a mask,
/// which hides the type, and an operator.
fn class(value: &Value) -> Option<&'static str> {
    let first = value
        .as_object()
        .and_then(|f| ordered_keys(f).first().map(|k| k.as_str()));
    let wrapper = first.filter(|key| key.starts_with('$'));
    match (value, wrapper) {
        (Value::Null | Value::Array(_), _) => None,
        (Value::Object(_), Some(_)) if masked(value).is_some() => None,
        (Value::String(text), _) => (!is_masked(text)).then_some("a string"),
        (Value::Bool(_), _) => Some("a boolean"),
        (Value::Number(_), _)
        | (_, Some("$numberInt" | "$numberLong" | "$numberDouble" | "$numberDecimal")) => {
            Some("a number")
        }
        (_, Some("$symbol")) => Some("a string"),
        (_, Some("$oid")) => Some("an ObjectId"),
        (_, Some("$date")) => Some("a date"),
        (_, Some("$binary" | "$uuid")) => Some("binary data"),
        (_, Some("$timestamp")) => Some("a timestamp"),
        (_, Some("$regularExpression")) => Some("a regular expression"),
        (_, Some("$ref" | "$id" | "$db") | None) => Some(DOCUMENT),
        (_, Some(_)) => None,
    }
}

#[cfg(test)]
mod tests;
