//! Calls to each supported backend, in the text and in the binary formats.

use reproit_proxy::{Backend, encode_msg, encode_packet, mysql_packet, pg_frame};
use reproit_record::{Body, Call, Effect, PgStep, RedisValue, Reply};
use serde_json::json;

use crate::build::{EOF, bulk, lenenc, mysql_column, redis};
use crate::plant::Person;
use crate::secret::Kind;

/// Over the largest `i64`, so a driver must read it as a decimal text.
const HUGE: &str = "18446744073709551616";

/// `at` makes each call different, as calls of one app are.
pub fn effect(p: &mut Person, at: usize) -> Effect {
    match p.rng.below(6) {
        0 => postgres(p, at, false),
        1 => postgres(p, at, true),
        2 => mysql(p, at, false),
        3 => mysql(p, at, true),
        4 => redis_call(p, at),
        _ => http(p, at),
    }
}

/// A person row: the column, its Postgres type, and its text.
fn columns(p: &mut Person) -> Vec<(&'static str, u32, Option<String>)> {
    let pin = p.rng.text("23456789", 4);
    p.gone.push(crate::secret::Secret { text: pin.clone(), kind: Kind::Pin });
    let mut all = vec![
        ("id", 23, Some("42".to_owned())),
        ("total", 1700, Some(HUGE.to_owned())),
        ("email", 25, Some(p.email())),
        ("full_name", 1043, Some(p.name())),
        ("phone", 20, Some(p.digits())),
        ("login_pin", 23, Some(pin)),
        ("note", 25, Some(p.any())),
        ("public_id", 2950, Some(p.uuid())),
        ("profile", 3802, Some(json!({"boss": p.name(), "phone": 7, "n": [1, null]}).to_string())),
        ("raw", 17, Some(format!("\\x{}", crate::secret::hex(&p.any())))),
        ("tags", 1009, Some(format!("{{{},NULL,\"{}\"}}", p.word_planted(), p.name()))),
        ("deleted_at", 1184, None),
        ("active", 16, Some("t".to_owned())),
    ];
    p.rng.shuffle(&mut all);
    all
}

impl Person<'_> {
    fn word_planted(&mut self) -> String {
        let word = self.word();
        self.gone.push(crate::secret::Secret { text: word.clone(), kind: Kind::Short });
        word
    }
}

fn binary(oid: u32, text: &str) -> Vec<u8> {
    match oid {
        23 => text.parse::<i32>().unwrap().to_be_bytes().to_vec(),
        20 => text.parse::<i64>().unwrap().to_be_bytes().to_vec(),
        16 => vec![1],
        2950 => {
            let hex = text.replace('-', "");
            (0..16).map(|at| u8::from_str_radix(&hex[at * 2..at * 2 + 2], 16).unwrap()).collect()
        }
        3802 => [b"\x01", text.as_bytes()].concat(),
        // 18446744073709551616 in base 10,000, with 5 digits.
        1700 => [5u16, 4, 0, 0, 1844, 6744, 737, 955, 1616]
            .iter()
            .flat_map(|n| n.to_be_bytes())
            .collect(),
        17 => text.as_bytes()[2..].to_vec(),
        1009 => {
            let items = text.trim_matches(['{', '}']).split(',').map(|i| i.trim_matches('"'));
            let mut out: Vec<u8> =
                [1i32, 1, 25, 3, 1].iter().flat_map(|n| n.to_be_bytes()).collect();
            for item in items {
                if item == "NULL" {
                    out.extend((-1i32).to_be_bytes());
                } else {
                    out.extend(i32::try_from(item.len()).unwrap().to_be_bytes());
                    out.extend(item.as_bytes());
                }
            }
            out
        }
        _ => text.as_bytes().to_vec(),
    }
}

fn postgres(p: &mut Person, at: usize, is_binary: bool) -> Effect {
    let row = columns(p);
    let mut body = u16::try_from(row.len()).unwrap().to_be_bytes().to_vec();
    for (name, oid, _) in &row {
        body.extend([name.as_bytes(), &[0; 7], &oid.to_be_bytes(), &[0; 7]].concat());
        body.push(u8::from(is_binary));
    }
    let cells: Vec<Option<Vec<u8>>> = row
        .iter()
        .map(|(_, oid, cell)| {
            let cell = cell.as_deref()?;
            Some(if is_binary { binary(*oid, cell) } else { cell.as_bytes().to_vec() })
        })
        .collect();
    let mut wire = encode_msg(b'T', &body);
    wire.extend([Backend::data_row(&cells), Backend::command_complete("SELECT 1")].concat());
    if p.rng.chance(20) {
        let text = if p.rng.chance(50) {
            format!("duplicate key value violates unique constraint \"users_{at}\"")
        } else {
            format!("Customer \"{}\" already exists", p.first())
        };
        let detail = format!("Key (email)=({}) already exists.", p.email());
        let fields = ["SERROR", "C23505", &format!("M{text}"), &format!("D{detail}")];
        let body: Vec<u8> = fields.iter().flat_map(|f| [f.as_bytes(), b"\0"].concat()).collect();
        wire = encode_msg(b'E', &[&body[..], b"\0"].concat());
    }
    wire.extend(Backend::ready(b'I'));
    let names = row.iter().map(|(name, ..)| *name).collect::<Vec<_>>().join(", ");
    let (sql, params) = if p.rng.chance(50) {
        let (note, email) = (p.sentence().replace('\'', "''"), p.email());
        (format!("SELECT {names} FROM t{at} WHERE note = '{note}' AND email='{email}'"), vec![])
    } else {
        // A short number is private only under a name that says so.
        let (column, value) =
            if p.rng.chance(50) { ("password", p.secret()) } else { ("b", p.token()) };
        let name = p.name();
        let filter = format!("WHERE a=$1 AND c=$2 AND {column}=$3");
        // Some calls read as the type lookup of a driver, whose cells follow other rules.
        let sql = if at % 3 == 2 {
            format!("SELECT {names} FROM pg_catalog.pg_type t{at} {filter}")
        } else {
            format!("/* {name} /* x */ {name} */ SELECT {names} FROM t{at} {filter}")
        };
        (sql, vec![Some(p.any()), None, Some(value)])
    };
    let params = params.into_iter().map(|param| param.map(Body::Text)).collect();
    let step = PgStep { sql, params, execute: true, ..PgStep::default() };
    let reply = Reply::Postgres { wire: Body::from_bytes(&wire) };
    Effect::new(Call::Postgres { steps: vec![step] }, reply)
}

fn mysql(p: &mut Person, at: usize, is_binary: bool) -> Effect {
    let (email, note, phone) = (p.email(), p.any(), p.digits());
    let first = p.first();
    let columns =
        [(first.as_str(), 0xFD), ("n", 0x08), ("note", 0xFC), ("phone", 0x08), ("gone", 0xFD)];
    let mut packets = vec![vec![5]];
    packets.extend(columns.map(|(name, kind)| mysql_column(name, "", kind)));
    packets.push(EOF.to_vec());
    let big = 9_007_199_254_740_993u64;
    packets.push(if is_binary {
        let phone: u64 = phone.parse().unwrap();
        // The header byte, then the NULL bits: the fifth column with the offset of 2.
        let head = [0u8, 1 << 6];
        let numbers = [big.to_le_bytes(), phone.to_le_bytes()];
        [&head[..], &lenenc(&email), &numbers[0], &lenenc(&note), &numbers[1]].concat()
    } else {
        let cells = [&email, &big.to_string(), &note, &phone].map(|cell| lenenc(cell));
        [&cells.concat()[..], &[0xFB]].concat()
    });
    packets.push(EOF.to_vec());
    let wire: Vec<u8> = (1u8..).zip(packets).flat_map(|(n, p)| encode_packet(n, &p)).collect();
    // MySQL names the first column after its literal.
    let sql = format!(
        "SELECT '{first}', t.* FROM `t{at}` t WHERE name = \"{}\" AND id = ? # for {}",
        p.name(),
        p.name()
    );
    let params = vec![Some(Body::from_bytes(&7u64.to_le_bytes())), Some(Body::Text(p.any()))];
    let call = Call::Mysql { sql, params, execute: true };
    Effect::new(call, Reply::Mysql { wire: Body::from_bytes(&wire) })
}

fn redis_call(p: &mut Person, at: usize) -> Effect {
    let id = at.to_string();
    let key = format!("user:{}:{id}", p.email());
    match p.rng.below(4) {
        0 => redis(&["GET", &key], &bulk(&p.any())),
        1 => redis(&["GET", &key], &bulk(&json!({"name": p.name(), "n": 3}).to_string())),
        2 => {
            let items = ["name", &p.name(), "phone", &p.phone(), "visits", "12"].map(bulk).to_vec();
            redis(&["HGETALL", &key], &RedisValue::Array(items))
        }
        _ => {
            let args = ["SET", &key, &p.sentence(), "EX", "60"];
            redis(&args, &RedisValue::Simple("OK".to_owned()))
        }
    }
}

fn http(p: &mut Person, at: usize) -> Effect {
    let headers = |p: &mut Person, kind: &str| {
        vec![
            ("content-type".to_owned(), kind.to_owned()),
            ("authorization".to_owned(), format!("Bearer {}", p.token())),
            ("set-cookie".to_owned(), format!("sid={}", p.secret())),
            ("x-served-by".to_owned(), p.host()),
        ]
    };
    let form = p.rng.chance(40);
    let body = if form {
        let (email, name) = (crate::secret::percent(&p.email()), crate::secret::percent(&p.name()));
        format!("email={email}&name={name}&amount=100&currency=usd")
    } else {
        json!({"to": p.email(), "text": p.sentence(), "count": 2}).to_string()
    };
    let kind = if form { "application/x-www-form-urlencoded" } else { "application/json" };
    let call = Call::Http {
        method: "POST".to_owned(),
        url: format!("https://api.{}:8443/v{at}/charges/{}?n=1", p.host(), p.uuid()),
        headers: headers(p, kind),
        body: Body::Text(body),
    };
    let reply = json!({"id": p.token(), "owner": {"mail": p.email(), "ip": p.ip()}, "ok": true});
    let reply = Reply::Http {
        status: 200,
        headers: headers(p, "application/json"),
        body: Body::Text(reply.to_string()),
        trailers: vec![],
    };
    Effect::new(call, reply)
}

fn bytes(reply: &Reply) -> Vec<u8> {
    match reply {
        Reply::Http { body, .. } => body.to_bytes().unwrap(),
        Reply::Postgres { wire } | Reply::Mysql { wire } | Reply::Redis { wire } => {
            wire.to_bytes().unwrap()
        }
        _ => unreachable!(),
    }
}

/// The reply bytes as text, so that base64 in the file hides nothing. Also each run of 8 bytes
/// as a number, because a binary number is a secret too. Only a numeric secret can be in one:
/// such a list holds the digits of a part of a token by chance.
pub fn decoded(reply: &Reply) -> (String, String) {
    let bytes = bytes(reply);
    let numbers = bytes.windows(8).flat_map(|w| {
        let w: [u8; 8] = w.try_into().unwrap();
        [u64::from_be_bytes(w), u64::from_le_bytes(w)]
    });
    let numbers =
        numbers.filter(|n| *n > 9_999_999).fold(String::new(), |out, n| format!("{out} {n}"));
    (format!("\n{}\n", String::from_utf8_lossy(&bytes)), numbers)
}

/// Each message keeps its type, each cell its NULL, and the number over 64 bits its digits.
pub fn same_shape(old: &Reply, new: &Reply) {
    let (from, to) = (bytes(old), bytes(new));
    match old {
        Reply::Postgres { .. } => {
            let frames = |mut wire: &[u8]| {
                let mut out = Vec::new();
                while let Some((frame, used)) = pg_frame(wire).unwrap() {
                    out.push((frame.tag, nulls(&frame.body, frame.tag)));
                    wire = &wire[used..];
                }
                assert_eq!(wire, b"");
                out
            };
            assert_eq!(frames(&from), frames(&to));
            let huge = |wire: &[u8]| {
                let binary = binary(1700, "");
                wire.windows(20).any(|w| w == HUGE.as_bytes())
                    || wire.windows(binary.len()).any(|w| w == binary)
            };
            assert_eq!(huge(&from), huge(&to));
        }
        Reply::Mysql { .. } => {
            let count = |mut wire: &[u8]| {
                let mut out = 0;
                while let Some((_, used)) = mysql_packet(wire).unwrap() {
                    out += 1;
                    wire = &wire[used..];
                }
                out
            };
            assert_eq!(count(&from), count(&to));
        }
        Reply::Redis { .. } => {
            let (_, used) = reproit_proxy::reply_frame(&to).unwrap().unwrap();
            assert_eq!((from[0], used), (to[0], to.len()));
        }
        _ => {
            let keys = |bytes: &[u8]| {
                let json: serde_json::Value = serde_json::from_slice(bytes).unwrap();
                json.as_object().unwrap().keys().cloned().collect::<Vec<_>>()
            };
            assert_eq!(keys(&from), keys(&to));
        }
    }
}

/// Which cells of a `DataRow` are NULL.
fn nulls(body: &[u8], tag: u8) -> Vec<bool> {
    let (mut out, mut at) = (Vec::new(), 2);
    while tag == b'D' && at < body.len() {
        let len = i32::from_be_bytes(body[at..at + 4].try_into().unwrap());
        out.push(len < 0);
        at += 4 + usize::try_from(len).unwrap_or(0);
    }
    out
}
