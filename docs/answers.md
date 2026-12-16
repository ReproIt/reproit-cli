# Answer files

An answer gives replay the reply to one call. Use an answer when replay stops with `diverged`,
or when you want to change a recorded reply.

```sh
reproit <id> --answer <call_key> answer.json
```

The `calls` object of a `reproit create` spec uses the same shapes:

```json
{"calls": {"pg:select:3fa2c4e1b0d9": {"columns": ["id"], "rows": [[7]]}}}
```

A call key has the form `<protocol>:<verb>:<12 hex digits>`, for example `redis:incr:0b1c2d3e4f5a`.
The protocol is `http`, `pg`, `mysql`, `mongo`, or `redis`. The `diverged` output gives the key
of the call and a reply to fill in. The key decides how the file is read. A file that does not
have the shape of its protocol is refused, and the error names the problem.

## HTTP

```json
{"status": 200, "headers": {"content-type": "application/json"}, "body": {"rate": 1.5}}
```

| Key | Required | Value |
|---|---|---|
| `status` | yes | An integer from 100 to 599 |
| `headers` | no | An object of header names to string values |
| `body` | no | A string is sent as it is. Other JSON is sent as JSON text. `null` or no `body` sends an empty body. |

## Postgres

Rows:

```json
{
  "columns": ["id", "amount", "ratio", "paid", "note", "meta"],
  "rows": [[7, 2900, 0.25, true, null, {"plan": "pro"}]],
  "command": "SELECT 1"
}
```

An error:

```json
{"error": {"code": "23505", "message": "duplicate key value violates unique constraint"}}
```

| Key | Required | Value |
|---|---|---|
| `columns` | yes, for rows | An array of column names |
| `rows` | no | An array of rows. Each row has one value per column. |
| `command` | no | The command tag. The default is `SELECT <number of rows>`. Use `INSERT 0 1`, `UPDATE 3`, and so on for other statements. |
| `types` | no | One type name or `null` per column. See [Column types](#column-types). |
| `error` | no | An object with the string fields `code` (the SQLSTATE) and `message`. With `error`, replay sends an `ErrorResponse`. |

Other keys are refused, so a typo such as `"type"` gives an error.

### Column types

Replay sends each column with a real Postgres type, so the driver gives your code numbers,
booleans, and objects, not strings. The type of a column comes from its JSON values:

| JSON values in the column | Postgres type | OID |
|---|---|---|
| Integers from -2147483648 to 2147483647 | `int4` | 23 |
| Integers out of the `int4` range | `int8` | 20 |
| Numbers with a fraction or an exponent, such as `0.25` | `float8` | 701 |
| `true` or `false` | `bool` | 16 |
| Strings | `text` | 25 |
| Objects or arrays | `jsonb` | 3802 |
| Only `null` | `text` | 25 |

An integer out of the `int8` range is refused. `null` values do not change the type of a column. A column with `int4` and `int8` values is
`int8`. A column with integers and fractions is `float8`. Other mixes, such as a number and a
string, are refused. Set the type of the column in `types` to send such a column.

Set `types` to give a column a type that its values do not show, for example a column with only
`null` values. Give `null` for a column that keeps the inferred type:

```json
{
  "columns": ["id", "discount_cents", "coupon"],
  "rows": [[7, null, null]],
  "types": [null, "int4", null]
}
```

The type names are `int4`, `int8`, `float8`, `bool`, `text`, and `jsonb`. A value must fit the
type of its column: `"int4"` refuses `5000000000` and `"bool"` refuses `1`. `"text"` takes every
value: a string goes as it is, `true` and `false` go as `t` and `f`, and other JSON goes as JSON
text. `"jsonb"` takes every value as JSON.

Replay sends each column in the format that the driver asks for: text, or binary for drivers
such as asyncpg and Npgsql. The drivers give these values:

| Type | node-postgres | psycopg 3 | asyncpg | Npgsql |
|---|---|---|---|---|
| `int4` | `number` | `int` | `int` | `Int32` |
| `int8` | `string` | `int` | `int` | `Int64` |
| `float8` | `number` | `float` | `float` | `Double` |
| `bool` | `boolean` | `bool` | `bool` | `Boolean` |
| `jsonb` | object | `dict` or `list` | `str` | `String` |

An integer is `int8` only when it does not fit `int4`, because node-postgres gives `int8` values
as strings, as it does for a real `bigint` column. For a column that is `bigint` in your
database, set `"int8"` in `types` so that replay gives the same value type as production.

A `pg:prepare:` key answers a statement that the driver prepares before it runs it (asyncpg
does this). Give it the same `columns` and `types` as the query. Its rows are not sent.

Npgsql reads the type catalog of the server when it connects. A capture that you write with
`reproit create` does not hold that reply. Set `ServerCompatibilityMode = NoTypeLoading` in the
connection string for replay.

### `numeric` and `timestamptz`

`types` has no `numeric` or `timestamptz`, and a column with these values is not typed. Their
binary forms need encoders for base-10000 digits and for microsecond timestamps, which replay does
not have. Send the value as a string in a `text` column, for example `"19.99"` or
`"2026-01-05T10:00:00Z"`. The driver gives your code a string. A real `numeric` column is also a
string in node-postgres, but a real `timestamptz` column is a `Date` there, so the app must accept
the string. When the query allows it, cast in the SQL (`amount::float8`) or keep the amount in
`int4` cents, so that the column has a real type.

## MySQL

Rows, a result with no rows, an error, and the reply to a prepare:

```json
{"columns": ["id", "name"], "rows": [[1, "desk lamp"], [2, null]]}
```

```json
{"affected_rows": 1, "last_insert_id": 7}
```

```json
{"error": {"code": 1062, "message": "Duplicate entry '7' for key 'PRIMARY'"}}
```

```json
{"params": 2}
```

| Shape | Keys |
|---|---|
| Error | `error`: an object with `message` (a string) and `code` (an integer from 0 to 65535, default 0) |
| Prepare | `params`: the number of `?` placeholders, from 0 to 65535. Use it for a `mysql:prepare:` key. |
| Rows | `columns`: an array of column names, and `rows`: an array of rows with one value per column |
| No rows | `affected_rows` and `last_insert_id`: integers of 0 or more. Both default to 0. |

The first key that matches decides the shape, in the order of the table. Row values go as text.
Write a boolean as `1` or `0`.

## MongoDB

The reply document in extended JSON. Replay adds `"ok": 1` when the document does not have
`ok`.

```json
{
  "cursor": {
    "id": {"$numberLong": "0"},
    "ns": "shop.orders",
    "firstBatch": [{"_id": {"$oid": "65a1b2c3d4e5f60718293a4b"}, "item": "desk lamp", "qty": 2}]
  }
}
```

A cursor ID is an int64, so it needs `$numberLong`. Use `"id": {"$numberLong": "0"}` when all
documents are in `firstBatch`. For a write, give the reply of the command, for example
`{"n": 1}` for an insert.

## Redis

A plain JSON value, or an object for a status or an error reply:

| Answer | Reply sent | Example commands |
|---|---|---|
| An integer, such as `1` | Integer (`:1`) | `INCR`, `DECR`, `DEL`, `EXISTS`, `EXPIRE`, `TTL`, `LLEN`, `SADD`, `HSET` |
| A string, such as `"10"` | Bulk string | `GET`, `HGET`, `LPOP` |
| `null` | Null reply | `GET` of a missing key |
| An array, such as `["a", "b"]` | Array of the items, each by these rules | `LRANGE`, `SMEMBERS`, `MGET` |
| `{"status": "OK"}` | Simple string (`+OK`) | `SET`, `PING` (`{"status": "PONG"}`) |
| `{"error": "ERR wrong type"}` | Error | Any command that fails |
| `true` or `false` | Integer 1 or 0 | |
| A number with a fraction, such as `2.5` | Bulk string | `INCRBYFLOAT` |

An object has exactly one key, `status` or `error`, with a string value. Other objects are
refused. For an integer reply, write the integer itself, not an object:

```json
42
```

A client may send commands of its own when it connects. Replay answers `HELLO`, `AUTH`, `SELECT`,
`CLIENT`, `PING`, and `READONLY` with a neutral reply, so the client can connect. It does not do
this for `INFO`. ioredis sends `INFO` as a ready check after it connects, and replay reports the
call as `diverged` until you answer it. Give a string for the key `redis:info:<12 hex digits>`
(the `diverged` output prints the key), for example `"redis_version:7.2.0\r\n"`. You can also
turn the check off in the client with `enableReadyCheck: false`.

Your Redis client reads the reply type, so an `INCR` answer must be an integer, not a string and
not `{"status": ...}`. The `diverged` output gives a reply of the right type for common
commands: `1` for integer commands, `[]` for array commands, `"value"` for bulk string commands,
and `{"status": "OK"}` for the others.

## Faults

A fault makes the call fail, so you can test the retry or fallback path of an app. Replay sends
no reply and closes the connection. The app sees a closed connection at once, and not a 30 second
wait. The shapes are the same for every protocol:

```json
{"error": "connection_refused"}
```

```json
{"error": "timeout", "after_ms": 250}
```

| Fault | Effect |
|---|---|
| `connection_refused` | Closes the connection at once. It takes no other key. |
| `timeout` | Waits `after_ms`, then closes the connection. `after_ms` is an integer from 0 to 60000. The default is 0. |

Both words are reserved. Any other key, a non-integer `after_ms`, or an `after_ms` above 60000
is refused. For HTTP, no other `error` value is allowed.

For Postgres, MySQL, Redis, and MongoDB, any other `error` string sends a protocol error:

| Protocol | Reply for `{"error": "message"}` |
|---|---|
| Postgres | `ErrorResponse` with SQLSTATE `XX000` |
| MySQL | `ERR` packet with code 1105 |
| Redis | Error reply `-message` |
| MongoDB | `{"ok": 0, "errmsg": "message", "code": 1}` |

The object shapes `{"error": {"code": ..., "message": ...}}` of Postgres and MySQL still work.
