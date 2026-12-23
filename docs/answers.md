# Answer files

An answer is the reply replay sends for one call. Use one when replay reports `diverged`, or to change a recorded reply. `reproit create` specs use the same shapes in `calls`.

## Give an answer

The `diverged` output prints a reply template for the protocol of the call. Copy it, edit the reply, and run it:

```
reproit f-1797166490000-00000001 diverged: the code made a call that production did not make (changed SQL, URL, or parameters).
  expected: (no unused call of this protocol)
  actual:   pg:query:abc123abc123  SELECT id FROM users WHERE id = $1
  If you expect it, edit the reply and run:
  answer: reproit f-1797166490000-00000001 --answer 'pg:query:abc123abc123={"columns":["id"],"rows":[[1]]}'
  or put the reply in a file: reproit f-1797166490000-00000001 --answer pg:query:abc123abc123 answer.json
```

With `--json`, `diverged.answer_template` holds the same command. For a kept check (`check` and `keep --update`), the commands start with `reproit keep --update <id>`. They load the kept check, so they also work when the sink has no capture.

| Form | Meaning |
|---|---|
| `--answer <call_key> <file.json>` | The file holds the answer |
| `--answer <call_key> '<json>'` | The second argument is the answer |
| `--answer '<call_key>=<json>'` | One argument, split at the first `=` |
| `--answers <map.json>` | A file `{"<call_key>": <answer>, ...}` with many answers |

Templates, one per protocol, with a second one for a write (an SQL `INSERT`, `UPDATE`, or `DELETE`, a Redis `SET`, or a MongoDB `insert`, `update`, or `delete`):

| Protocol | Read template | Write template |
|---|---|---|
| `http` | `{"status":200,"headers":{"content-type":"application/json"},"body":{}}` | The same |
| `pg` | `{"columns":["id"],"rows":[[1]]}` | `{"columns":[],"rows":[],"command":"INSERT 0 1"}` |
| `mysql`, `mssql` | `{"columns":["id"],"rows":[[1]]}` | `{"affected_rows":1}` |
| `redis` | `"value"` | `{"status":"OK"}` |
| `mongo` | `{"cursor":{"id":{"$numberLong":"0"},"ns":"db.collection","firstBatch":[]}}` | `{"n":1}` |
| `nats`, `amqp`, `kafka` | `{"ack":true}` | The same |

The flags work for `reproit <id>`, `keep`, `keep --update`, `check`, and `trace`. `--answer` and `--answers` can repeat and combine. Put `--answer` after the ID, because it takes the next one or two arguments. The MCP tools `replay`, `keep`, `check`, and `trace` take `answers` as an object of call key to answer, or as an array of `{key, file}` or `{key, answer}`. Over MCP, a `file` must be inside the project folder, also after symlinks are resolved. The command line takes any path.

The rule for the second argument of `--answer <call_key> <x>` has no overlap:

1. If `<x>` is an existing path, it is a file.
2. Else, if `<x>` starts with `{`, `[`, `"`, a digit, `-`, `true`, `false`, or `null`, it is inline JSON. A shell passes `-` values only for numbers such as `-1`.
3. Else it is a file, and replay fails with "cannot read answer file".

In the one-argument form, the text before the first `=` must be a valid call key (a call key has no `=`). A file, an inline answer, or a map is at most 4 MiB. A call key given twice, in any mix of sources, is an error that names the key. A value with the wrong shape for its protocol is refused with the protocol-specific reason.

A call key is `<protocol>:<verb>:<12 hex>` (protocol `http`, `pg`, `mysql`, `mssql`, `mongo`, `redis`, `nats`, `amqp`, or `kafka`), for example `redis:incr:0b1c2d3e4f5a`. The `diverged` output prints the key, the call (for SQL, the statement), and the `--answer` commands to give it a reply. A file with the wrong shape for its protocol is refused with the reason. `reproit keep` warns on stderr about an `--answer` key that no replayed call used, because that key is probably a typo or stale.

An answer replaces every call with its key, recorded ones included. If an answer has the key of the recorded failing call, the kept check gets the answer on reverted code too, so `check` cannot find the regression. Answer each call as the real database would, so that the fixed code makes calls with new keys.

## HTTP

```json
{"status": 200, "headers": {"content-type": "application/json"}, "body": {"rate": 1.5}}
```

`status` (100 to 599) is required. A string `body` is sent as is, other JSON as JSON text, `null` or none as empty.

`trailers` is an optional object of string values (at most 64). Replay sends it as HTTP/2 trailers, a last `HEADERS` frame that ends the stream. A gRPC client reads its status there:

```json
{"status": 200, "headers": {"content-type": "application/grpc"}, "trailers": {"grpc-status": "5", "grpc-message": "not found"}}
```

Names are lowercased. Pseudo-headers and connection or framing fields (`connection`, `transfer-encoding`, `content-length`, `host`, `te`, `trailer`, and similar) are refused, as are duplicate names and non-string values. Over HTTP/1.1 the trailers are dropped, as they are for recorded replies.

## Postgres

```json
{"columns": ["id", "amount", "ratio", "paid", "note", "meta"],
 "rows": [[7, 2900, 0.25, true, null, {"plan": "pro"}]], "command": "SELECT 1"}
{"columns": ["id", "discount_cents"], "rows": [[7, null]], "types": [null, "int4"]}
{"error": {"code": "23505", "message": "duplicate key value violates unique constraint"}}
```

| Key | Value |
|---|---|
| `columns`, `rows` | Column names (required for rows), and rows with one value per column |
| `command` | Default `SELECT <rows>`. Use `INSERT 0 1`, `UPDATE 3`, and so on. `BEGIN`, `COMMIT`, `ROLLBACK`, and `ROLLBACK TO` set the transaction status that replay reports, as a real server does. MySQL answers do the same for `BEGIN`, `START TRANSACTION`, `COMMIT`, and `ROLLBACK` |
| `types` | `int4`, `int8`, `float8`, `bool`, `text`, `jsonb`, `numeric`, `timestamptz`, or `null` (infer) per column |
| `error` | `code` (SQLSTATE) and `message`. Sends an `ErrorResponse` |

Other keys are refused. Without `types`, the type comes from the values. `null` does not change it.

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

- int4 + int8 mixes to `int8`, integers + fractions to `float8`. Other mixes and integers past int8 are refused.
- A value must fit its `types` entry (`int4` refuses `5000000000`, `bool` refuses `1`). `text` takes anything (`true` as `t`). `jsonb` takes anything.
- Set `"int8"` for a real `bigint` column so node-postgres gives a string as in production.
- Replay sends text or binary, whatever the driver asks for.
- `numeric` and `timestamptz` are never inferred. Set them in `types`. A `numeric` value is a decimal string (`"19.99"`, `"-3"`, `"NaN"`) or a JSON number. Use a string to keep trailing zeros and exact digits. A `timestamptz` value is an RFC 3339 string with an offset (`"2026-01-05T10:00:00Z"`, `"2026-01-05 10:00:00.25+02:00"`). Replay sends it in UTC, as a server with `TimeZone` UTC does.
- A `pg:prepare:` key (asyncpg) takes the same `columns` and `types`. Its rows are not sent.
- Npgsql with `reproit create`: set `ServerCompatibilityMode = NoTypeLoading` in the connection string.

## MySQL

```json
{"columns": ["id", "name"], "rows": [[1, "desk lamp"], [2, null]]}
{"affected_rows": 1, "last_insert_id": 7}
{"error": {"code": 1062, "message": "Duplicate entry '7' for key 'PRIMARY'"}}
{"params": 2}
```

The first match wins, in this order: `error` (`code` 0 to 65535, default 0), `params` (`?` count for a `mysql:prepare:` key), rows, then no rows (both default 0). Values go as text. A boolean goes as `t` or `f`, so use `1` or `0` for a `tinyint(1)` column.

## SQL Server

```json
{"columns": ["id", "name"], "rows": [[1, "desk lamp"], [2, null]]}
{"columns": ["id", "total"], "types": ["int", "float"], "rows": [[1, 4.5]]}
{"affected_rows": 1}
{"error": {"number": 2627, "message": "Violation of PRIMARY KEY constraint"}}
{"error": "no such table"}
```

The first match wins, in this order: `error`, rows (`columns`, with `rows` and `types` optional), then `affected_rows` (default 0). A bare `{"error": "message"}` that is not a fault name is error 50000. `number` is 0 to 2147483647. Every column is nullable. A column type is `tinyint`, `smallint`, `int`, `bigint`, `bit`, `float`, `nvarchar`, `uniqueidentifier`, `decimal` (or `numeric`), `datetime2`, or `date`, and without `types` it comes from the values (booleans `bit`, integers `int` or `bigint`, other numbers `float`, the rest `nvarchar`). The last four are never inferred, so name them in `types`. A column with no rows is `nvarchar`. A `uniqueidentifier` value is a string such as `"3f2504e0-4f89-11d3-9a0c-0305e82c3301"` (hex in either case, no braces). A `decimal` value is a JSON number or a numeric string, with no exponent. The type is `decimal(38, s)` where `s` is the most fraction digits that a value writes, or you can set `"decimal(18,2)"` (or `"numeric(p,s)"`) and a value with more fraction digits or more than `p` digits is refused, never rounded. A JSON number goes through 64-bit float parsing, so write a string for a value of more than 15 digits or for trailing zeros such as `"12.50"`. A `datetime2` value is an ISO-8601 string with no zone, such as `"2024-05-01T12:34:56.1234567"` (a space may replace the `T`, the fraction has up to 7 digits), as `datetime2(7)`. A `date` value is a string such as `"2024-05-01"`. `SqlClient` reads a `DateOnly` only from a `date` column. Other dates and money types are not supported: a client that reads them with a typed getter gets a conversion error, so answer them with `nvarchar` only when the app reads text. The reply to an RPC ends the way SQL Server ends it, so `SqlClient` and EF Core accept it. Use `diverged` output for the key, for example `mssql:select:3f9a1c7d2b40`.

## MongoDB

Extended JSON. `"ok": 1` is added if missing. Cursor IDs need `$numberLong`. A write reply is the command reply, for example `{"n": 1}`.

```json
{"cursor": {"id": {"$numberLong": "0"}, "ns": "shop.orders",
  "firstBatch": [{"_id": {"$oid": "65a1b2c3d4e5f60718293a4b"}, "item": "desk lamp", "qty": 2}]}}
```

## NATS, AMQP, and Kafka

A publish answer is `{"ack": true}` or `{"ack": false}`, nothing else.

| Protocol | `{"ack": true}` sends | `{"ack": false}` sends |
|---|---|---|
| NATS `pub` | Nothing (`+OK` in verbose mode) | `-ERR 'Permissions Violation for Publish to <subject>'` |
| NATS `request` | `{"stream":"reproit","seq":1}` to the reply inbox | A 503 no-responders reply |
| AMQP | `Basic.Ack` in confirm mode, else nothing | `Basic.Nack` in confirm mode, else nothing |
| Kafka | Error 0 for each partition (nothing for `acks=0`) | Error 2 for each partition |

## Redis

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

An object has exactly one key, `status` or `error`. The type must match what the client expects (`INCR` needs an integer). Replay answers `HELLO`, `AUTH`, `SELECT`, `CLIENT`, `PING`, `READONLY` itself, but not `INFO`: ioredis's ready check diverges until you answer `redis:info:<hex>` with a string like `"redis_version:7.2.0\r\n"`, or set `enableReadyCheck: false`.

## Faults

Same shapes for every protocol. Replay sends no reply and closes the connection.

```json
{"error": "connection_refused"}
{"error": "timeout", "after_ms": 250}
```

`connection_refused` closes at once. `timeout` waits `after_ms` (integer 0 to 60000, default 0). Extra keys are refused. HTTP allows only these two. For other protocols, any other string sends a protocol error:

| Protocol | `{"error": "message"}` sends |
|---|---|
| Postgres | `ErrorResponse`, SQLSTATE `XX000` |
| MySQL | `ERR` packet, code 1105 |
| Redis | `-message` |
| SQL Server | `ERROR` token, number 50000, class 16 |
| MongoDB | `{"ok": 0, "errmsg": "message", "code": 1}` |
