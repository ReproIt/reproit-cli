# Answer files

```sh
reproit <id> --answer 'pg:select:3fa2c4e1b0d9={"columns":["id"],"rows":[[1]]}'
```

An answer is the reply that replay sends for one call. Use one when replay reports `diverged`, or to change a recorded reply. `reproit create` specs use the same shapes in `calls`.

## Give an answer

The `diverged` output prints a reply template for the protocol of the call. Copy it, edit the reply, and run it:

```text
reproit f-1797166490000-00000001 diverged: the code made a call that production did not make (changed SQL, URL, or parameters).
  expected: (no unused call of this protocol)
  actual:   pg:select:abc123abc123  SELECT id FROM users WHERE id = $1
  If you expect it, edit the reply and run:
  answer: reproit f-1797166490000-00000001 --answer 'pg:select:abc123abc123={"columns":["id"],"rows":[[1]]}'
  or put the reply in a file: reproit f-1797166490000-00000001 --answer pg:select:abc123abc123 answer.json
```

| Form | Meaning |
|---|---|
| `--answer <call_key> <file.json>` | The file holds the answer |
| `--answer <call_key> '<json>'` | The second argument is the answer |
| `--answer '<call_key>=<json>'` | One argument, split at the first `=` |
| `--answers <map.json>` | A file `{"<call_key>": <answer>, ...}` with many answers |

| Where | How to give answers |
|---|---|
| Command line | `reproit <id>`, `keep`, `keep --update`, `check`, and `trace` take the flags |
| MCP | The tools `replay`, `keep`, `check`, and `trace` take `answers` |
| `--json` output | `diverged.answer_template` holds the template command |

- `--answer` and `--answers` can repeat and combine.
- Put `--answer` after the ID, because it takes the next one or two arguments.
- `reproit keep <trace_id>` does not take answers.
- For a kept check (`check` and `keep --update`), the printed commands start with `reproit keep --update <id>`. They load the kept check, so they also work when the sink has no capture.
- MCP `answers` is an object of call key to answer, or an array of `{key, file}` or `{key, answer}`.
- Over MCP, a `file` must be inside the project folder, also after symlinks are resolved. The command line takes any path.

## How the arguments resolve

The second argument of `--answer <call_key> <x>` follows these rules in order:

1. If `<x>` is an existing path, it is a file.
2. Else, if `<x>` starts with `{`, `[`, `"`, a digit, `-`, `true`, `false`, or `null`, it is inline JSON. A value that starts with `-` works for a number such as `-1`.
3. Else it is a file, and replay fails with "cannot read answer file".

| Rule | Detail |
|---|---|
| Call key | `<protocol>:<verb>:<12 hex>`, for example `redis:incr:0b1c2d3e4f5a` |
| Protocols | `http`, `pg`, `mysql`, `mssql`, `mongo`, `redis`, `nats`, `amqp`, `kafka` |
| One-argument form | The text before the first `=` must be a valid call key (a call key has no `=`) |
| Size | A file, an inline answer, or a map is at most 4 MiB |
| Duplicates | A call key given twice, in any mix of sources, is an error that names the key |
| Shape | A value with the wrong shape for its protocol is refused with the protocol-specific reason |
| Unused keys | `reproit keep` warns on stderr about an `--answer` key that no replayed call used. It is probably a typo or stale |

An answer replaces every call with its key, recorded ones included.

**Caution:** if an answer has the key of the recorded failing call, the kept check gets the answer on reverted code too. Then `check` cannot find the regression. Answer each call as the real database would, so that the fixed code makes calls with new keys.

## Templates

There is one read template and one write template per protocol. A write is, for example, an SQL `INSERT`, `UPDATE`, or `DELETE`, a Redis `SET`, or a MongoDB `insert`, `update`, or `delete`. A Postgres write with a `RETURNING` clause gets a template with rows, such as `{"columns":["id"],"rows":[[1]],"command":"INSERT 0 1"}`. Change the columns to those of the clause.

| Protocol | Read template | Write template |
|---|---|---|
| `http` | `{"status":200,"headers":{"content-type":"application/json"},"body":{}}` | The same |
| `pg` | `{"columns":["id"],"rows":[[1]]}` | `{"columns":[],"rows":[],"command":"INSERT 0 1"}` |
| `mysql`, `mssql` | `{"columns":["id"],"rows":[[1]]}` | `{"affected_rows":1}` |
| `redis` | `"value"` | `{"status":"OK"}` |
| `mongo` | `{"cursor":{"id":{"$numberLong":"0"},"ns":"db.collection","firstBatch":[]}}` | `{"n":1}` |
| `nats`, `amqp`, `kafka` | `{"ack":true}` | The same |

## HTTP

```json
{"status": 200, "headers": {"content-type": "application/json"}, "body": {"rate": 1.5}}
```

| Key | Value |
|---|---|
| `status` | Required, 100 to 599 |
| `headers` | Optional object of strings |
| `body` | A string is sent as is, other JSON as JSON text, `null` or none as empty |
| `trailers` | Optional object of string values, at most 64 |

Replay sends trailers as HTTP/2 trailers, a last `HEADERS` frame that ends the stream. A gRPC client reads its status there:

```json
{"status": 200, "headers": {"content-type": "application/grpc"}, "trailers": {"grpc-status": "5", "grpc-message": "not found"}}
```

- Trailer names are lowercased. Values are visible ASCII.
- Replay refuses pseudo-headers, connection and framing fields (`connection`, `transfer-encoding`, `content-length`, `host`, `te`, `trailer`, and similar), duplicate names, and non-string values.
- Over HTTP/1.1 the trailers are dropped, as they are for recorded replies.

## Postgres

Rows:

```json
{"columns": ["id", "amount", "ratio", "paid", "note", "meta"],
 "rows": [[7, 2900, 0.25, true, null, {"plan": "pro"}]], "command": "SELECT 1"}
```

Rows with explicit types:

```json
{"columns": ["id", "discount_cents"], "rows": [[7, null]], "types": [null, "int4"]}
```

Error:

```json
{"error": {"code": "23505", "message": "duplicate key value violates unique constraint"}}
```

| Key | Value |
|---|---|
| `columns` | Column names. Required unless `error` is given |
| `rows` | Rows with one value per column |
| `command` | Default `SELECT <rows>`. Use `INSERT 0 1`, `UPDATE 3`, and so on |
| `types` | One per column: `int4`, `int8`, `float8`, `bool`, `text`, `jsonb`, `numeric`, `timestamptz`, `timestamp`, or `null` (infer) |
| `error` | `code` (SQLSTATE) and `message`, or a message string (SQLSTATE `XX000`). Sends an `ErrorResponse` |

Other keys are refused. `BEGIN`, `COMMIT`, `ROLLBACK`, and `ROLLBACK TO` in `command` set the transaction status that replay reports, as a real server does. MySQL answers do the same for `BEGIN`, `START TRANSACTION`, `COMMIT`, and `ROLLBACK`.

Without `types`, the type comes from the values. `null` does not change it.

| Values | Type (OID) | node-postgres | psycopg 3 | asyncpg | Npgsql |
|---|---|---|---|---|---|
| Integers in int4 range | `int4` (23) | `number` | `int` | `int` | `Int32` |
| Larger integers | `int8` (20) | `string` | `int` | `int` | `Int64` |
| Fraction or exponent | `float8` (701) | `number` | `float` | `float` | `Double` |
| `true` / `false` | `bool` (16) | `boolean` | `bool` | `bool` | `Boolean` |
| Strings, or only `null` | `text` (25) | `string` | `str` | `str` | `String` |
| Objects, arrays | `jsonb` (3802) | object | `dict`/`list` | `str` | `String` |
| Decimal string or number, `"numeric"` set | `numeric` (1700) | `string` | `Decimal` | `Decimal` | `Decimal` |
| RFC 3339 string, `"timestamptz"` set | `timestamptz` (1184) | `Date` | `datetime` | `datetime` | `DateTime` (UTC) |
| The same with no offset, `"timestamp"` set | `timestamp` (1114) | `Date` | `datetime` | `datetime` | `DateTime` |

- A column that mixes int4 and int8 is `int8`. A column that mixes integers and fractions is `float8`.
- Other mixes and integers past int8 are refused.
- A value must fit its `types` entry: `int4` refuses `5000000000`, and `bool` refuses `1`. `text` takes anything (`true` as `t`). `jsonb` takes anything.
- Set `"int8"` for a real `bigint` column, so that node-postgres gives a string as in production.
- Replay sends text or binary, as the driver asks.
- `numeric`, `timestamptz`, and `timestamp` are never inferred. Set them in `types`.
- A `numeric` value is a decimal string (`"19.99"`, `"-3"`, `"NaN"`) or a JSON number. Use a string to keep trailing zeros and exact digits.
- A `timestamptz` value is an RFC 3339 string with an offset (`"2026-01-05T10:00:00Z"`, `"2026-01-05 10:00:00.25+02:00"`). Replay sends it in UTC, as a server with `TimeZone` UTC does.
- A `timestamp` value has no offset (`"2026-01-05T10:00:00"`, `"2026-01-05 10:00:00.25"`). Use it for a column without time zone, because a typed driver such as `sqlx` refuses a `timestamptz` there.
- A `pg:prepare:` key (asyncpg) takes the same `columns` and `types`. Its rows are not sent.
- With Npgsql and `reproit create`, set `ServerCompatibilityMode = NoTypeLoading` in the connection string.

## MySQL

Rows:

```json
{"columns": ["id", "name"], "rows": [[1, "desk lamp"], [2, null]]}
```

Write:

```json
{"affected_rows": 1, "last_insert_id": 7}
```

Error:

```json
{"error": {"code": 1062, "message": "Duplicate entry '7' for key 'PRIMARY'"}}
```

Prepare (for a `mysql:prepare:` key):

```json
{"params": 2}
```

The first match wins, in this order:

1. `error`: `code` 0 to 65535 (default 0) and `message`.
2. `params`: the `?` count of a `mysql:prepare:` key.
3. `columns` and `rows`.
4. No rows: `affected_rows` and `last_insert_id` (both default 0).

Values go as text. A boolean goes as `t` or `f`, so use `1` or `0` for a `tinyint(1)` column.

## SQL Server

Rows:

```json
{"columns": ["id", "name"], "rows": [[1, "desk lamp"], [2, null]]}
```

Rows with types:

```json
{"columns": ["id", "total"], "types": ["int", "float"], "rows": [[1, 4.5]]}
```

Write:

```json
{"affected_rows": 1}
```

Errors:

```json
{"error": {"number": 2627, "message": "Violation of PRIMARY KEY constraint"}}
```

```json
{"error": "no such table"}
```

The first match wins, in this order:

1. `error`. A bare `{"error": "message"}` that is not a fault name is error 50000. `number` is 0 to 2147483647.
2. `columns`, with optional `rows` and `types`. At most 1024 columns.
3. `affected_rows` (default 0).

Every column is nullable. Without `types`, the type comes from the values.

| Type | Value | Inferred from |
|---|---|---|
| `tinyint` | Integer 0 to 255 | Never |
| `smallint` | Integer in 16-bit range | Never |
| `int` | Integer in 32-bit range | Integers in that range |
| `bigint` | Integer in 64-bit range | Larger integers |
| `bit` | `true`, `false`, `1`, or `0` | Booleans |
| `float` | Number | Other numbers |
| `nvarchar` | String or any JSON value | The rest, and a column with no values |
| `uniqueidentifier` | `"3f2504e0-4f89-11d3-9a0c-0305e82c3301"` | Never |
| `decimal`, `numeric` | JSON number or numeric string | Never |
| `datetime2` | `"2024-05-01T12:34:56.1234567"` | Never |
| `date` | `"2024-05-01"` | Never |

- `uniqueidentifier`: hex in either case, no braces.
- `decimal`: no exponent. The type is `decimal(38, s)`, where `s` is the most fraction digits that a value writes.
- You can set `"decimal(18,2)"` or `"numeric(p,s)"`. Replay refuses a value with more than `s` fraction digits or more than `p` digits. It never rounds.
- A JSON number goes through 64-bit float parsing. Write a string for more than 15 digits or for trailing zeros such as `"12.50"`.
- `datetime2`: ISO-8601 with no zone, as `datetime2(7)`. A space may replace the `T`. The fraction has up to 7 digits.
- `date`: `SqlClient` reads a `DateOnly` only from a `date` column.
- Other date and money types are not supported. A client that reads them with a typed getter gets a conversion error. Use `nvarchar` only when the app reads text.
- The reply to an RPC ends the way SQL Server ends it, so `SqlClient` and EF Core accept it.
- Take the key from the `diverged` output, for example `mssql:select:3f9a1c7d2b40`.

## MongoDB

```json
{"cursor": {"id": {"$numberLong": "0"}, "ns": "shop.orders",
  "firstBatch": [{"_id": {"$oid": "65a1b2c3d4e5f60718293a4b"}, "item": "desk lamp", "qty": 2}]}}
```

The answer is a reply document in Extended JSON. `"ok": 1` is added if missing. Cursor IDs need `$numberLong`. A write reply is the command reply, for example `{"n": 1}`.

## NATS, AMQP, and Kafka

```json
{"ack": true}
```

A publish answer is `{"ack": true}`, `{"ack": false}`, or a [fault](#faults), and nothing else.

| Protocol | `{"ack": true}` sends | `{"ack": false}` sends |
|---|---|---|
| NATS `pub` | Nothing (`+OK` in verbose mode) | `-ERR 'Permissions Violation for Publish to <subject>'` |
| NATS `request` | `{"stream":"reproit","seq":1}` to the reply inbox | A 503 no-responders reply |
| AMQP | `Basic.Ack` in confirm mode, else nothing | `Basic.Nack` in confirm mode, else nothing |
| Kafka | Error 0 for each partition (nothing for `acks=0`) | Error 2 for each partition |

## Redis

```json
{"status": "OK"}
```

| Answer | Reply | Commands |
|---|---|---|
| `1` | Integer | `INCR`, `DEL`, `EXISTS`, `EXPIRE`, `TTL`, `LLEN`, `SADD`, `HSET` |
| `"10"` | Bulk string | `GET`, `HGET`, `LPOP` |
| `null` | Null | `GET` of a missing key |
| `["a", "b"]` | Array | `LRANGE`, `SMEMBERS`, `MGET` |
| `{"status": "OK"}` | Simple string | `SET`, `PING` (`"PONG"`) |
| `{"error": "ERR wrong type"}` | Error | Any |
| `true` / `false` | Integer 1 / 0 | |
| `2.5` | Bulk string | `INCRBYFLOAT` |

An object has exactly one key, `status` or `error`. The type must match what the client expects (`INCR` needs an integer).

Replay answers the setup commands `HELLO`, `AUTH`, `SELECT`, `CLIENT`, `PING`, `READONLY`, and `INFO` itself when the capture holds no reply. `INFO` then gets an empty string, and `HELLO` gets `-NOPROTO`.

## Faults

```json
{"error": "connection_refused"}
```

```json
{"error": "timeout", "after_ms": 250}
```

The shapes are the same for every protocol. Replay sends no reply and closes the connection.

| Fault | Behavior |
|---|---|
| `connection_refused` | Closes at once |
| `timeout` | Waits `after_ms` (integer 0 to 60000, default 0), then closes |

Extra keys are refused. HTTP and the brokers have no other error answer. For the protocols below, any other string sends a protocol error:

| Protocol | `{"error": "message"}` sends |
|---|---|
| Postgres | `ErrorResponse`, SQLSTATE `XX000` |
| MySQL | `ERR` packet, code 1105 |
| Redis | `-message` |
| SQL Server | `ERROR` token, number 50000, class 16 |
| MongoDB | `{"ok": 0, "errmsg": "message", "code": 1}` |
