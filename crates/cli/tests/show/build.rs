//! Recorded calls with reply bytes, and their view.

use reproit_cli::show::view;
use reproit_engine::Redactor;
use reproit_proxy::mssql_answer::{Context, encode_answer};
use reproit_proxy::{Backend, encode_packet, encode_value};
use reproit_record::{
    Answer, Body, Call, Capture, Effect, MssqlKind, PgStep, Protocol, RedisValue, Reply,
};
use serde_json::Value;

use crate::common::failed_capture;

pub fn pg_call(sql: &str, params: &[&str]) -> Call {
    let params = params.iter().map(|p| Some(Body::Text((*p).to_owned()))).collect();
    let step = PgStep { sql: sql.to_owned(), params, execute: true, ..PgStep::default() };
    Call::Postgres { steps: vec![step] }
}

pub fn pg_rows(columns: &[&str], rows: &[&[Option<&str>]]) -> Vec<u8> {
    let names: Vec<String> = columns.iter().map(|c| (*c).to_owned()).collect();
    let mut wire = Backend::typed_row_description(&names, &[], &[]);
    wire.extend(rows.iter().flat_map(|row| Backend::data_row(row)));
    wire.extend(Backend::command_complete(&format!("SELECT {}", rows.len())));
    wire.extend(Backend::ready(b'I'));
    wire
}

pub fn pg(sql: &str, params: &[&str], wire: &[u8]) -> Effect {
    Effect::new(pg_call(sql, params), Reply::Postgres { wire: Body::from_bytes(wire) })
}

pub fn redis(args: &[&str], reply: &RedisValue) -> Effect {
    let args = args.iter().map(|a| Body::Text((*a).to_owned())).collect();
    let wire = Body::from_bytes(&encode_value(reply, false));
    Effect::new(Call::Redis { args }, Reply::Redis { wire })
}

pub fn bulk(text: &str) -> RedisValue {
    RedisValue::Bulk(text.as_bytes().to_vec())
}

pub fn mysql(sql: &str, packets: &[Vec<u8>]) -> Effect {
    let call = Call::Mysql { sql: sql.to_owned(), params: vec![], execute: true };
    let wire: Vec<u8> = (1u8..).zip(packets).flat_map(|(n, p)| encode_packet(n, p)).collect();
    Effect::new(call, Reply::Mysql { wire: Body::from_bytes(&wire) })
}

pub fn lenenc(text: &str) -> Vec<u8> {
    [&[u8::try_from(text.len()).unwrap()][..], text.as_bytes()].concat()
}

/// A column definition with its alias, the table column, and its type.
pub fn mysql_column(name: &str, origin: &str, kind: u8) -> Vec<u8> {
    let mut out: Vec<u8> =
        ["def", "", "", "", name, origin].iter().flat_map(|p| lenenc(p)).collect();
    out.extend([0x0C, 0xFF, 0, 0, 4, 0, 0, kind, 0, 0, 0, 0, 0]);
    out
}

pub const EOF: [u8; 5] = [0xFE, 0, 0, 2, 0];

pub fn mssql(sql: &str, answer: &Value) -> Effect {
    let call = Call::Mssql {
        kind: MssqlKind::Batch,
        sql: sql.to_owned(),
        declared: String::new(),
        params: vec![],
    };
    let answer = Answer::parse(Protocol::Mssql, answer).unwrap();
    let wire = encode_answer(&answer, &Context::default()).unwrap();
    Effect::new(call, Reply::Mssql { wire: Body::from_bytes(&wire) })
}

pub fn mongo(command: &bson::Document, reply: &bson::Document) -> Effect {
    let doc = |doc: &bson::Document| doc.to_vec().unwrap();
    let command_name = command.keys().next().unwrap().clone();
    let call = Call::Mongo {
        db: "shop".to_owned(),
        command: command_name,
        doc: Body::from_bytes(&doc(command)),
    };
    Effect::new(call, Reply::Mongo { wire: Body::from_bytes(&doc(reply)) })
}

pub fn capture(effects: Vec<Effect>) -> Capture {
    Capture { effects, ..failed_capture(1_797_166_490_000, None) }
}

pub fn shown(capture: Capture) -> Value {
    view(capture, &Redactor::new(&[], &[]), false)
}

pub fn reply(effect: Effect) -> Value {
    shown(capture(vec![effect]))["calls"][0]["reply"].clone()
}

pub fn first_rows(effect: Effect) -> Value {
    reply(effect)["results"][0]["rows"].clone()
}
