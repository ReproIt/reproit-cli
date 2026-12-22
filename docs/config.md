# Configuration reference

`reproit init` writes `.reproit/config.toml`. Every key is optional. A missing key takes the default below. An unknown key or an out-of-range value stops the command before any process starts.

## `[app]`

| Key | Type | Default | Limits |
|---|---|---|---|
| `command` | list of strings | `[]` (init sets it) | No empty argument. Replay needs it |
| `port_env` | string | `"PORT"` | Environment variable name. Replay sets it to a free port |
| `ready_timeout_ms` | integer | `30000` | 1 to 600000 |
| `request_timeout_ms` | integer | `30000` | 1 to 600000 |

## `[env]`

The names (strings) of the variables that hold the backend URLs: `database` (default `"DATABASE_URL"`), `redis` (`"REDIS_URL"`), `mysql` (`"MYSQL_URL"`), `mssql` (`"MSSQL_URL"`), `mongodb` (`"MONGODB_URL"`), `nats` (`"NATS_URL"`), `amqp` (`"AMQP_URL"`), and `kafka` (`"KAFKA_BROKERS"`, one bare `host:port`). Each must be an environment variable name. For RabbitMQ apps that read `RABBITMQ_URL`, set `amqp = "RABBITMQ_URL"`.

### SQL Server values

`[env] mssql` takes a URL (`mssql://user:pass@host:port/db?...` or `sqlserver://...`, default port 1433) or an ADO.NET connection string.

An ADO.NET string is `;`-separated `key=value` pairs. Keys are case-insensitive and spaces in them are ignored (`User ID`, `Initial Catalog`). A value may be quoted with `'` or `"` (a doubled quote is a literal quote) or braced as `{...}` (`}}` is a literal `}`). A quoted value may hold `;` and `=`.

- The server key is `Server`, `Data Source`, `Address`, `Addr`, or `Network Address`. The value is `host`, `host,port`, or `tcp:host,port`. The default port is 1433. `(local)` and `.` mean `127.0.0.1`.
- A named instance (`host\instance`) is refused, because the SQL Server Browser lookup is not supported. Give `host,port`. The prefixes `np:`, `lpc:`, and `via:` are refused too.
- The app gets the same string with only the host and port of the server changed, written as `127.0.0.1,<port>`. The key spelling, the order, the `tcp:` prefix, and all other pairs stay byte for byte.
- The proxy never offers TLS to the app. So the app string always says `Encrypt=False` (an existing `Encrypt` value is replaced, a missing one is appended). A URL gets `encrypt=false` in the same way. `TrustServerCertificate` stays as written.
- The proxy uses TLS to the real server when `Encrypt` is `true`, `yes`, `mandatory`, or `strict` (URL: query `encrypt`). A missing `Encrypt` counts as off, and the proxy relays plaintext.
- When `TrustServerCertificate` is `true` or `yes` (URL: `trustServerCertificate=true`), record mode accepts any server certificate, as the app would. With `Encrypt=Strict` it is always checked. Otherwise the certificate is checked against the system roots and `upstream_ca`.

## `[proxy]`

| Key | Type | Default | Limits |
|---|---|---|---|
| `control`, `http`, `postgres`, `redis`, `mysql`, `mongodb`, `nats`, `amqp`, `kafka`, `mssql` | string | `127.0.0.1:7410` to `7418` in that order, and `7419` for `mssql`. `init` writes free ports | `ip:port`. `control` must be a loopback address. Port 0 picks a free port at each start. A database, cache, or broker proxy runs in record mode only when its `[env]` variable is set |
| `no_proxy` | string | `""` | Passed to the app as `NO_PROXY` in record mode |
| `upstream_ca` | string | none | PEM file of extra CAs for TLS to real Postgres, Redis, MySQL, SQL Server, MongoDB, RabbitMQ (`amqps://`), and HTTPS upstreams. Path relative to the project root. Must exist |
| `postgres_tls` | `"require"`, `"prefer"`, `"off"` | none | TLS to the real Postgres. It replaces the mode in the URL. See below |
| `idle_timeout_secs` | integer | `300` | 1 to 604800 |

### Postgres TLS

The mode is `postgres_tls`, else `sslmode` (or `ssl`) in the URL, else `PGSSLMODE`, else `prefer`. An unknown `sslmode`, `ssl`, or `PGSSLMODE` is refused: the proxy warns and the app uses the database directly. `sslrootcert=system` (or `PGSSLROOTCERT=system`) counts as `verify-full`. `upstream_ca` turns on `require` with a certificate check, unless the mode is `disable` or `postgres_tls` is set to `off` or `prefer`.

| Mode | Connection to the server |
|---|---|
| `disable`, `"off"` | Plaintext |
| `prefer`, `allow` | TLS when the server offers it, else plaintext. The certificate is not checked |
| `require` | TLS always. The certificate is not checked, unless `upstream_ca`, `sslrootcert`, `PGSSLROOTCERT`, or the Prisma `sslaccept=strict` is set |
| `verify-ca`, `verify-full`, `ssl=true` | TLS always. The certificate must match the host and a trusted CA |

An app that turns `ssl` on in code gets TLS from the proxy, with a certificate of the CA that `reproit init` made.

## `[record]`

| Key | Type | Default | Limits |
|---|---|---|---|
| `cooldown_secs` | integer | `60` | 0 to 604800. Repeats of the same failure shape in this window write no capture. 0 writes all |
| `ignore_paths` | list of strings | `/health`, `/healthz`, `/ready`, `/readyz`, `/livez`, `/metrics` | At most 64. Each starts with `/`, has no `?`, `#`, or space, and is at most 256 bytes |
| `sample_success_cooldown_secs` | integer | `0` (off) | 0 to 604800. At most one success capture per route in this window, for behavior checks |
| `upstream_timeout_secs` | integer | `30` | 1 to 3600. Then the app gets a 504 |

## `[redact]`

| Key | Type | Default |
|---|---|---|
| `headers` | list of strings | `[]`. Extra header names to mask |
| `fields` | list of strings | `[]`. Extra JSON field names to mask |
| `inbound` | boolean | `true` |

- **`inbound = true` (default):** credentials and sensitive fields in the inbound request are masked before the capture is encrypted. Use the `verifyAuth` hook ([sdks.md](sdks.md#hooks)) and almost all bugs replay. In rare cases a bug that depends on the exact value of a redacted field does not reproduce. Fields are matched by name in JSON, form bodies, the query, and quoted text.
- **`inbound = false` (opt out):** the inbound request is kept exact, encrypted under your own key. Use it only when you must reproduce bugs inside auth or redacted fields and you accept that risk. In outbound calls only blocked headers and secrets already found elsewhere in the capture are replaced, so a password that the app sends from its own config stays exact in the sealed capture. See [security.md](security.md#redaction).
- **Limit:** gRPC and protobuf bodies (by content type) are not searched or rewritten: they are stored exactly, inside the encrypted capture. Their headers are still redacted.

## `[trace]`

| Key | Type | Default | Limits |
|---|---|---|---|
| `service` | string | project folder name | 1 to 64 of `A-Z a-z 0-9 _ . -` |
| `internal_hosts` | list of strings | `[]` | `host` or `host:port`. No empty entry, comma, space, or `/` |
| `tail_capture_secs` | integer | `0` (off) | 0 to 300 |
| `tail_buffer_mb` | integer | `32` | 1 to 1024 |

## `[sink]`

| Key | Type | Default | Limits |
|---|---|---|---|
| `kind` | `"local"`, `"s3"`, `"cloud"` | `"local"` | |
| `path` | string | `".reproit/captures"` | Not empty when `kind = "local"` |
| `bucket` | string | none | Required for `s3`. `bucket`, `endpoint`, `region` only with `s3` |
| `endpoint` | string | `https://s3.<region>.amazonaws.com` | Starts with `http://` or `https://` |
| `region` | string | `"us-east-1"` | |
| `prefix` | string | `""` | |
| `cloud_url` | string | `"https://cloud.reproit.com"` | `https://`, no user or password (`http://` only for localhost) |
| `api_key_env` | string | `"REPROIT_API_KEY"` | Environment variable name |

S3 credentials come from `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, and `AWS_SESSION_TOKEN`. `reproit init --cloud` sets `kind = "cloud"`.

## `[store]`

`max_bytes` (integer, default `536870912` = 512 MiB, at least `1048576`): the size quota of the local capture folder and the Cloud cache.

`cache_dir` (string, default `.reproit/cache`, relative to the project root or absolute): the folder of the Cloud cache and the temporary CA bundle. Set it to a writable folder when the root filesystem is read-only. If git tracks that folder, ignore it.

## `[notify]`

| Key | Type | Default | Limits |
|---|---|---|---|
| `cooldown_secs` | integer | `300` | 0 to 604800. Same-kind failures in this window send no notice |
| `slack_webhook_env` | string | none | Variable that holds the webhook URL |
| `[notify.linear]` | `api_key_env`, `team_id`, `url` | `url = "https://api.linear.app/graphql"` | `api_key_env` and `team_id` required |
| `[notify.jira]` | `url`, `project`, `email`, `token_env` | none | All four required |

Secrets are named by variable, never stored in the file. `reproit proxy` stops if a named variable is not set. URLs follow the `cloud_url` rule.

## `[check]`

`ignore_response_fields` (list of strings, default `[]`, at most 1000): JSON paths such as `$.items[0].id` that the response diff skips, with all below them.
