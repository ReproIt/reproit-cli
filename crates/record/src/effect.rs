//! One call that the app made to a dependency, and the reply it got. Replay finds the recorded
//! reply for a live call by its call key: `<protocol>:<verb>:<digest>`, where the digest covers
//! the fields that identify the call. Headers never enter an HTTP key, because they hold
//! credentials and per-process values such as trace IDs.

use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

pub use crate::id::CallKey;
use crate::mssql::{MssqlKind, MssqlParam};
use crate::{Body, RecordError};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    Postgres,
    Redis,
    Http,
    Mysql,
    Mongo,
    Nats,
    Amqp,
    Kafka,
    Mssql,
}

impl Protocol {
    pub const ALL: [Self; 9] = [
        Self::Postgres,
        Self::Redis,
        Self::Http,
        Self::Mysql,
        Self::Mongo,
        Self::Nats,
        Self::Amqp,
        Self::Kafka,
        Self::Mssql,
    ];

    /// The prefix of a call key.
    #[must_use]
    pub fn key_prefix(self) -> &'static str {
        match self {
            Self::Postgres => "pg",
            Self::Redis => "redis",
            Self::Http => "http",
            Self::Mysql => "mysql",
            Self::Mongo => "mongo",
            Self::Nats => "nats",
            Self::Amqp => "amqp",
            Self::Kafka => "kafka",
            Self::Mssql => "mssql",
        }
    }

    #[must_use]
    pub fn from_key_prefix(prefix: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.key_prefix() == prefix)
    }
}

/// One Postgres statement in a round trip. `params` are in the wire format the driver chose:
/// `null` is SQL NULL. `execute` is false for a Parse or Describe without an Execute.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PgStep {
    pub sql: String,
    pub params: Vec<Option<Body>>,
    pub execute: bool,
    /// In a round trip that runs no statement: the client messages of the step, `P` (Parse), `B`
    /// (Bind), and `D` (Describe). The reply has one answer for each, so two round trips with one
    /// key are not equal. It is not part of the key, and captures before it have none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub messages: String,
}

/// What the app sent. A Postgres call is one round trip: the client messages up to a Sync, or
/// one simple Query. A Redis call is one command. An HTTP call is one request. A MySQL call is
/// one command (`COM_QUERY`, `COM_STMT_PREPARE`, or `COM_STMT_EXECUTE`): `sql` is the statement
/// text (for an execute, the text that was prepared), `params` are the execute values in the
/// binary protocol (`null` is SQL NULL), and `execute` is false for a prepare. A MongoDB call is
/// one `OP_MSG` command: `db` is its `$db`, `command` its first key, and `doc` the command
/// document as BSON without the fields that change per process (session and cluster time).
///
/// A broker call is one outbound publish. NATS: one `PUB` or `HPUB`, with `request` set when it
/// names a reply subject (a `JetStream` publish or a request). AMQP: one `Basic.Publish` with its
/// content. Kafka: one `Produce` request, which can hold records for several partitions.
/// Headers and partitions never enter a broker key: headers hold trace IDs and credentials, and
/// a round-robin partitioner picks another partition in each process.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Call {
    Http {
        method: String,
        url: String,
        headers: Vec<(String, String)>,
        body: Body,
    },
    Postgres {
        steps: Vec<PgStep>,
    },
    Redis {
        args: Vec<Body>,
    },
    Mysql {
        sql: String,
        params: Vec<Option<Body>>,
        execute: bool,
    },
    Mongo {
        db: String,
        command: String,
        doc: Body,
    },
    Nats {
        subject: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        headers: Vec<(String, String)>,
        payload: Body,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        request: bool,
    },
    Amqp {
        exchange: String,
        routing_key: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        headers: Vec<(String, String)>,
        body: Body,
    },
    Kafka {
        records: Vec<KafkaRecord>,
    },
    Mssql {
        kind: MssqlKind,
        sql: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        declared: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        params: Vec<MssqlParam>,
    },
}

/// One Kafka record of a `Produce` request. `None` is a null key or value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KafkaRecord {
    pub topic: String,
    pub partition: i32,
    pub key: Option<Body>,
    pub value: Option<Body>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<(String, String)>,
}

/// What the dependency sent back. Database and cache replies are the exact backend bytes, so
/// that replay gives each driver the bytes it got in production. HTTP `trailers` are the HTTP/2
/// trailers (gRPC sends `grpc-status` there). A capture without them loads with none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    Http {
        status: u16,
        headers: Vec<(String, String)>,
        body: Body,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        trailers: Vec<(String, String)>,
    },
    Postgres {
        wire: Body,
    },
    Redis {
        wire: Body,
    },
    Mysql {
        wire: Body,
    },
    Mongo {
        wire: Body,
    },
    /// Empty for a publish that gets no reply. With a reply subject, the `MSG` or `HMSG` frame
    /// that the server sent to it.
    Nats {
        wire: Body,
    },
    /// Empty without publisher confirms. With them, the `Basic.Ack` or `Basic.Nack` frame.
    Amqp {
        wire: Body,
    },
    /// The `Produce` response frame, empty for `acks=0`. `version` is the request version, which
    /// replay needs to read the frame.
    Kafka {
        version: i16,
        wire: Body,
    },
    /// The token stream of the reply message, without TDS packet headers.
    Mssql {
        wire: Body,
    },
}

impl Reply {
    #[must_use]
    pub fn protocol(&self) -> Protocol {
        match self {
            Self::Http { .. } => Protocol::Http,
            Self::Postgres { .. } => Protocol::Postgres,
            Self::Redis { .. } => Protocol::Redis,
            Self::Mysql { .. } => Protocol::Mysql,
            Self::Mongo { .. } => Protocol::Mongo,
            Self::Nats { .. } => Protocol::Nats,
            Self::Amqp { .. } => Protocol::Amqp,
            Self::Kafka { .. } => Protocol::Kafka,
            Self::Mssql { .. } => Protocol::Mssql,
        }
    }

    /// The exact bytes of a backend. An HTTP reply has parts instead.
    #[must_use]
    pub fn wire(&self) -> Option<&Body> {
        match self {
            Self::Http { .. } => None,
            Self::Postgres { wire }
            | Self::Redis { wire }
            | Self::Mysql { wire }
            | Self::Mongo { wire }
            | Self::Nats { wire }
            | Self::Amqp { wire }
            | Self::Kafka { wire, .. }
            | Self::Mssql { wire } => Some(wire),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Effect {
    pub key: CallKey,
    pub call: Call,
    pub reply: Reply,
}

impl Effect {
    /// An effect with the key computed from the call.
    #[must_use]
    pub fn new(call: Call, reply: Reply) -> Self {
        Self { key: call.key(), call, reply }
    }

    /// # Errors
    /// The protocols differ, the status is out of range, or the key does not match the call.
    pub fn validate(&self) -> Result<(), RecordError> {
        if self.call.protocol() != self.reply.protocol() {
            return Err(RecordError::invalid("effect", "call and reply protocols differ"));
        }
        if let Reply::Http { status, .. } = self.reply
            && !(100..=599).contains(&status)
        {
            return Err(RecordError::invalid("effect.reply.status", status.to_string()));
        }
        // A stored key that does not match its call would make replay serve the wrong reply.
        let expected = self.call.key();
        if self.key != expected {
            return Err(RecordError::invalid(
                "effect.key",
                format!("{} does not match its call ({expected})", self.key),
            ));
        }
        Ok(())
    }
}

impl Call {
    #[must_use]
    pub fn protocol(&self) -> Protocol {
        match self {
            Self::Http { .. } => Protocol::Http,
            Self::Postgres { .. } => Protocol::Postgres,
            Self::Redis { .. } => Protocol::Redis,
            Self::Mysql { .. } => Protocol::Mysql,
            Self::Mongo { .. } => Protocol::Mongo,
            Self::Nats { .. } => Protocol::Nats,
            Self::Amqp { .. } => Protocol::Amqp,
            Self::Kafka { .. } => Protocol::Kafka,
            Self::Mssql { .. } => Protocol::Mssql,
        }
    }

    /// True when the call changes state in its dependency: SQL that inserts, updates, or deletes,
    /// a mutating Redis command, an HTTP POST, PUT, PATCH, or DELETE, a MongoDB write, or a
    /// broker publish.
    /// Behavioral diffing reports a recorded write that replay never made.
    #[must_use]
    pub fn is_write(&self) -> bool {
        match self {
            Self::Http { method, .. } => {
                ["POST", "PUT", "PATCH", "DELETE"].iter().any(|m| method.eq_ignore_ascii_case(m))
            }
            Self::Postgres { steps } => {
                steps.iter().any(|step| step.execute && sql_writes(&step.sql))
            }
            Self::Mysql { sql, execute, .. } => *execute && sql_writes(sql),
            Self::Redis { args } => args.first().and_then(Body::as_text).is_some_and(|cmd| {
                REDIS_WRITES.split_whitespace().any(|w| cmd.eq_ignore_ascii_case(w))
            }),
            Self::Mongo { command, .. } => {
                MONGO_WRITES.iter().any(|w| command.eq_ignore_ascii_case(w))
            }
            Self::Mssql { kind, sql, .. } => crate::mssql::writes(*kind, sql),
            Self::Nats { .. } | Self::Amqp { .. } | Self::Kafka { .. } => true,
        }
    }

    /// The Postgres messages of each step, which tell support calls with one key apart.
    #[must_use]
    pub fn messages(&self) -> Vec<&str> {
        let Self::Postgres { steps } = self else { return Vec::new() };
        steps.iter().map(|step| step.messages.as_str()).filter(|m| !m.is_empty()).collect()
    }

    /// The canonical key. Equal calls get equal keys on every host and in every process.
    pub fn key(&self) -> CallKey {
        let (verb, identity) = match self {
            Self::Http { method, url, body, .. } => (
                method.clone(),
                json!(["http", method.to_ascii_uppercase(), sort_query(url), digest(&bytes(body))]),
            ),
            Self::Postgres { steps } => {
                // No steps is the session a server opens with: its parameters, for replay startup.
                let verb = if steps.is_empty() {
                    "startup"
                } else {
                    steps
                        .iter()
                        .find(|step| step.execute)
                        .map_or("prepare", |step| first_word(&step.sql))
                };
                let steps: Vec<_> = steps
                    .iter()
                    .map(|s| json!([collapse_sql(&s.sql), s.params, s.execute]))
                    .collect();
                (verb.to_owned(), json!(["pg", steps]))
            }
            Self::Redis { args } => {
                let verb = args.first().map(bytes).unwrap_or_default();
                let args: Vec<String> = args.iter().map(|a| hex::encode(bytes(a))).collect();
                (String::from_utf8_lossy(&verb).into_owned(), json!(["redis", args]))
            }
            Self::Mysql { sql, params, execute } => {
                let verb = if *execute { first_word(sql) } else { "prepare" };
                (verb.to_owned(), json!(["mysql", collapse_sql(sql), params, execute]))
            }
            Self::Mongo { db, command, doc } => {
                (command.clone(), json!(["mongo", db, command, digest(&bytes(doc))]))
            }
            Self::Nats { subject, payload, request, .. } => {
                let verb = if *request { "request" } else { "pub" };
                (verb.to_owned(), json!(["nats", subject, digest(&bytes(payload)), request]))
            }
            Self::Amqp { exchange, routing_key, body, .. } => {
                ("publish".to_owned(), json!(["amqp", exchange, routing_key, digest(&bytes(body))]))
            }
            Self::Mssql { kind, sql, declared, params } => (
                crate::mssql::verb(*kind, sql),
                crate::mssql::identity(*kind, sql, declared, params),
            ),
            Self::Kafka { records } => {
                let opt = |b: &Option<Body>| b.as_ref().map(|b| digest(&bytes(b)));
                let records: Vec<_> =
                    records.iter().map(|r| json!([r.topic, opt(&r.key), opt(&r.value)])).collect();
                ("produce".to_owned(), json!(["kafka", records]))
            }
        };
        let hash = digest(identity.to_string().as_bytes());
        CallKey::new_unchecked(format!(
            "{}:{}:{}",
            self.protocol().key_prefix(),
            verb_slug(&verb),
            &hash[..12]
        ))
    }
}

const MONGO_WRITES: &[&str] = &["insert", "update", "delete", "findAndModify", "bulkWrite"];

/// Redis commands that change state, which `Call::is_write` matches without regard to case.
const REDIS_WRITES: &str = "SET SETEX PSETEX SETNX MSET MSETNX GETSET GETDEL APPEND DEL UNLINK INCR \
    INCRBY INCRBYFLOAT DECR DECRBY HSET HSETNX HMSET HDEL HINCRBY HINCRBYFLOAT LPUSH RPUSH LPUSHX \
    RPUSHX LPOP RPOP LSET LREM LTRIM LINSERT SADD SREM SPOP SMOVE ZADD ZREM ZINCRBY ZPOPMIN ZPOPMAX \
    ZREMRANGEBYSCORE ZREMRANGEBYRANK EXPIRE PEXPIRE EXPIREAT PERSIST RENAME XADD XDEL XTRIM PUBLISH \
    FLUSHDB FLUSHALL";

/// True for a statement that starts with a write verb, or a `WITH` statement that holds one
/// (a data-modifying CTE).
fn sql_writes(sql: &str) -> bool {
    const VERBS: &[&str] = &["insert", "update", "delete", "replace", "merge", "truncate"];
    let is_write = |word: &str| VERBS.iter().any(|v| word.eq_ignore_ascii_case(v));
    let first = first_word(sql);
    if first.eq_ignore_ascii_case("with") {
        return sql.split(|c: char| !c.is_ascii_alphanumeric()).any(is_write);
    }
    is_write(first)
}

/// SQL with runs of whitespace collapsed to one space and the ends trimmed.
#[must_use]
pub fn collapse_sql(sql: &str) -> String {
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn first_word(sql: &str) -> &str {
    let sql = sql.trim_start_matches(|c: char| c.is_whitespace() || c == '(');
    sql.split(|c: char| !c.is_ascii_alphanumeric()).next().unwrap_or_default()
}

fn verb_slug(verb: &str) -> String {
    let slug: String = verb
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_')
        .take(24)
        .collect();
    if slug.is_empty() { "call".to_owned() } else { slug }
}

fn sort_query(url: &str) -> String {
    let Some((base, query)) = url.split_once('?') else {
        return url.to_owned();
    };
    let mut pairs: Vec<&str> = query.split('&').filter(|p| !p.is_empty()).collect();
    pairs.sort_unstable();
    format!("{base}?{}", pairs.join("&"))
}

fn bytes(body: &Body) -> Vec<u8> {
    // An undecodable body still gets a stable key: its encoded text.
    body.to_bytes().unwrap_or_else(|_| match body {
        Body::Text(t) | Body::B64(t) => t.as_bytes().to_vec(),
    })
}

fn digest(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}
