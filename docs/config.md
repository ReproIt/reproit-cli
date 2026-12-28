# Configuration reference

```toml
# .reproit/config.toml
[app]
command = ["node", "server.js"]

[env]
database = "DATABASE_URL"

[sink]
kind = "cloud"

[trace]
service = "shop"
```

`reproit init` writes this file. Every key is optional and has the default below. An unknown key or a value out of range stops the command before any process starts.

| Section | Sets |
|---|---|
| [`[app]`](#app) | How replay starts your app |
| [`[env]`](#env) | The variables that hold the backend URLs |
| [`[proxy]`](#proxy) | Listen addresses and TLS |
| [`[record]`](#record) | Which requests make a capture |
| [`[redact]`](#redact) | Extra names to redact |
| [`[trace]`](#trace) | Service name, peers, and tail capture |
| [`[sink]`](#sink), [`[store]`](#store) | Where captures go, and the size quota |
| [`[notify]`](#notify) | Slack, Linear, and Jira notices |
| [`[check]`](#check) | Fields that the response diff skips |

## `[app]`

| Key | Type | Default | Limits |
|---|---|---|---|
| `command` | list of strings | `[]` (`init` sets it) | No empty argument. Replay needs it |
| `port_env` | string | `"PORT"` | Variable name. Replay sets it to a free port |
| `ready_timeout_ms` | integer | `30000` | 1 to 600000 |
| `request_timeout_ms` | integer | `30000` | 1 to 600000 |

On Windows, a `command` such as `npm`, `npx`, `yarn`, or `pnpm` runs its `.cmd` or `.bat` file, so one config works on each OS. When `reproit` ends the app on Windows, it also ends every process that the app started.

## `[env]`

Each value is the name of the environment variable that holds the URL, not the URL. For an app with separate host and port variables, see [Host and port variables](#host-and-port-variables).

| Key | Default | Value of the variable |
|---|---|---|
| `database` | `"DATABASE_URL"` | Postgres URL |
| `mysql` | `"MYSQL_URL"` | MySQL URL |
| `mssql` | `"MSSQL_URL"` | [SQL Server URL or ADO.NET string](#sql-server-values) |
| `mongodb` | `"MONGODB_URL"` | MongoDB URL, `mongodb://` or `mongodb+srv://` |
| `redis` | `"REDIS_URL"` | Redis URL, `redis://` or `rediss://` |
| `nats` | `"NATS_URL"` | NATS URL |
| `amqp` | `"AMQP_URL"` | RabbitMQ URL, `amqp://` or `amqps://` |
| `kafka` | `"KAFKA_BROKERS"` | One `host:port`, not a list |

For example, for a RabbitMQ app that reads `RABBITMQ_URL`:

```toml
[env]
amqp = "RABBITMQ_URL"
```

### Host and port variables

Some apps have no URL. They name a server with a host variable and a port variable. `reproit` knows these pairs, with no config:

| Host and port variables | Server |
|---|---|
| `PGHOST`, `PGPORT` (also `PGHOSTADDR`) | Postgres |
| `POSTGRES_HOST`, `POSTGRES_PORT` | Postgres |
| `DB_POSTGRESDB_HOST`, `DB_POSTGRESDB_PORT` (n8n) | Postgres |
| `PAPERLESS_DBHOST`, `PAPERLESS_DBPORT` (Paperless-ngx) | `PAPERLESS_DBENGINE`: `mariadb` is MySQL, not set or `postgresql` is Postgres |
| `MYSQL_HOST`, `MYSQL_PORT` | MySQL or MariaDB |
| `REDIS_HOST`, `REDIS_PORT` | Redis or Valkey |
| `DB_HOST`, `DB_PORT` | Postgres or MySQL, from evidence |
| `DATABASE_HOST`, `DATABASE_PORT` | Postgres or MySQL, from evidence |

For other names, or to settle a type, give `database`, `mysql`, or `redis` the two variable names with a `:` between them:

```toml
[env]
database = "DB_HOST:DB_PORT"
```

The URL variable of that backend then has its default name.

For `DB_HOST` and `DATABASE_HOST`, `reproit` takes the first evidence that exists:

1. The pair in `[env]`.
2. `DB_CONNECTION`, `DB_TYPE`, `DB_CLIENT`, `DB_ENGINE`, `DB_DRIVER`, `DB_DIALECT`, or `DB_ADAPTER` (with `DATABASE_` for `DATABASE_HOST`). The values must agree.
3. Port `5432` (Postgres) or `3306` (MySQL).
4. `DATABASE_URL` or `MYSQL_URL` that names the same host and port.

If there is no clear answer, the app uses that server directly, and `reproit` prints the `[env]` line that solves it.

| Rule | Detail |
|---|---|
| Both variables | `reproit` sets the host variable and the port variable. The app must read both |
| No port variable | The default port of the server type |
| Host that holds a port (`db:5432`) | Accepted. The app gets the same form |
| IPv6 host | With or without brackets |
| Unix socket, host list, URL in the host variable | Not recorded. Replay still points it at the proxy |
| URL variable and pair of one server | Both point at the proxy |
| URL variable and pair of two servers | The URL wins, unless `[env]` names the pair. `reproit` prints a warning |
| Two pairs of one type and two servers | The first in the table wins, or the pair in `[env]` |

Record mode reads the variables from its own environment, not from `.env` files. Export these variables, or start `reproit proxy` from the shell that has them.

A replay in a clean shell sets the host and port variables of the capture, also when you removed their `[env]` line after the record. It does not set the other variables of your app, such as `DB_TYPE=postgresdb` for n8n. Keep those in `.env` or in the app command.

**TLS settings beside a pair.** `<PREFIX>` is the host variable without `HOST`.

| Variables | Connection to the server | The app gets |
|---|---|---|
| `<PREFIX>SSLMODE`, `<PREFIX>SSLROOTCERT` (Postgres) | As [Postgres TLS](#postgres-tls) | `<PREFIX>SSLMODE=disable` |
| `<PREFIX>SSLMODE`, `<PREFIX>SSL_MODE` (MySQL) | As the MySQL `ssl-mode` | `DISABLED` |
| `<PREFIX>TLS`, `<PREFIX>SSL` = `true` (Redis) | TLS | `false` |
| `DB_POSTGRESDB_SSL_ENABLED`, `_CA`, `_REJECT_UNAUTHORIZED` (n8n) | TLS. The certificate is checked, unless `_REJECT_UNAUTHORIZED` is `false` | TLS off |

The certificate check uses the host name of your variable, not `127.0.0.1`. For a private CA, set `[proxy] upstream_ca`, because the proxy does not read the CA text in `DB_POSTGRESDB_SSL_CA`. A client certificate of n8n cannot go through the proxy. `reproit` does not read `_FILE` variables or `PAPERLESS_DB_OPTIONS`.

### SQL Server values

```bash
MSSQL_URL="sqlserver://user:pass@host:1433/shop?encrypt=true"
MSSQL_URL="Server=tcp:host,1433;Database=shop;User Id=app;Password=secret;Encrypt=True"
```

The variable takes a `mssql://` or `sqlserver://` URL, or an ADO.NET connection string. The default port is 1433.

| Part of an ADO.NET string | Rule |
|---|---|
| Keys | Case and spaces are ignored, as in `User ID` and `Initial Catalog` |
| Quoted value | Use `'`, `"`, or `{...}` around a value that holds `;` or `=`. Double the closing mark to write it |
| Server key | `Server`, `Data Source`, `Address`, `Addr`, or `Network Address` |
| Server value | `host`, `host,port`, or `tcp:host,port`. `(local)` and `.` mean `127.0.0.1` |
| Refused | A named instance (`host\instance`), and the prefixes `np:`, `lpc:`, and `via:` |

**TLS to the real server**

| Setting | Result |
|---|---|
| `Encrypt` is `true`, `yes`, `mandatory`, or `strict` | TLS |
| No `Encrypt` | Plaintext |
| `TrustServerCertificate` is `true` or `yes` | Any certificate is accepted, except with `Encrypt=Strict` |
| Other cases with TLS | The certificate is checked against the system roots and `upstream_ca` |

The app gets the same value with the host and port of the proxy and with `Encrypt=False`, because the proxy offers no TLS to the app. All other pairs stay as you wrote them.

## `[proxy]`

| Key | Type | Default | Limits |
|---|---|---|---|
| `control` | string | `127.0.0.1:7410` | `ip:port` on a loopback address |
| `http` | string | `127.0.0.1:7411` | `ip:port` |
| `postgres` | string | `127.0.0.1:7412` | `ip:port` |
| `redis` | string | `127.0.0.1:7413` | `ip:port` |
| `mysql` | string | `127.0.0.1:7414` | `ip:port` |
| `mongodb` | string | `127.0.0.1:7415` | `ip:port` |
| `nats` | string | `127.0.0.1:7416` | `ip:port` |
| `amqp` | string | `127.0.0.1:7417` | `ip:port` |
| `kafka` | string | `127.0.0.1:7418` | `ip:port` |
| `mssql` | string | `127.0.0.1:7419` | `ip:port` |
| `no_proxy` | string | `""` | The app gets it as `NO_PROXY` in record mode |
| `upstream_ca` | string | none | PEM file of extra CAs, relative to the project root. It must exist |
| `postgres_tls` | string | none | `"require"`, `"prefer"`, or `"off"`. See [Postgres TLS](#postgres-tls) |
| `idle_timeout_secs` | integer | `300` | 1 to 604800 |

- `reproit init` writes free ports. Port 0 picks a free port at each start.
- A database, cache, or broker proxy starts in record mode only when its `[env]` variable is set.
- `upstream_ca` applies to Postgres, Redis, MySQL, SQL Server, MongoDB, RabbitMQ (`amqps://`), and HTTPS servers.

### Postgres TLS

| Mode | Connection to the server |
|---|---|
| `disable`, `"off"` | Plaintext |
| `prefer`, `allow` | TLS when the server offers it, else plaintext. The certificate is not checked |
| `require` | TLS always. The certificate is not checked, except in the cases below |
| `verify-ca`, `verify-full`, `ssl=true` | TLS always. The certificate must match the host and a trusted CA |

The proxy takes the first of these that is set:

1. `[proxy] postgres_tls`
2. `sslmode` or `ssl` in the URL
3. `PGSSLMODE`
4. `prefer`

- `require` checks the certificate if you also set `upstream_ca`, `sslrootcert`, `PGSSLROOTCERT`, or the Prisma option `sslaccept=strict`.
- `sslrootcert=system` or `PGSSLROOTCERT=system` counts as `verify-full`.
- `upstream_ca` turns on `require` with a certificate check, except with `disable`, `postgres_tls = "off"`, or `postgres_tls = "prefer"`.
- For an unknown `sslmode`, `ssl`, or `PGSSLMODE`, the proxy prints a warning and the app uses the database directly.
- An app that turns on `ssl` in code gets TLS from the proxy, with a certificate of the local CA.

## `[record]`

| Key | Type | Default | Limits |
|---|---|---|---|
| `cooldown_secs` | integer | `60` | 0 to 604800. A repeated failure shape in this window writes no capture. 0 writes all |
| `sample_success_cooldown_secs` | integer | `0` (off) | 0 to 604800. At most one success capture for each route in this window |
| `ignore_paths` | list of strings | `/health`, `/healthz`, `/ready`, `/readyz`, `/livez`, `/metrics` | At most 64 exact paths. Each starts with `/`, has no `?`, `#`, or space, and is at most 256 bytes |
| `upstream_timeout_secs` | integer | `30` | 1 to 3600. After it, the app gets a 504 |

## `[redact]`

| Key | Type | Default | Meaning |
|---|---|---|---|
| `headers` | list of strings | `[]` | Extra header names to redact |
| `fields` | list of strings | `[]` | Extra field names to redact in JSON, form bodies, the query, and quoted text |
| `inbound` | boolean | `true` | Redact the inbound request |

| `inbound` | Inbound request in the capture | Use it when |
|---|---|---|
| `true` | Credentials and sensitive fields are redacted, then encrypted | Almost always, with the [`verifyAuth` hook](sdks.md#hooks) |
| `false` | Exact, and encrypted with your key | You must reproduce a bug inside auth or a redacted field, and you accept the risk |

With `true`, a bug that depends on the exact value of a redacted field does not reproduce. Both settings leave [some data exact](security.md#what-stays-exact-inside-the-encrypted-capture) inside the encrypted capture. The built-in names are in [Redaction](security.md#redaction).

## `[trace]`

| Key | Type | Default | Limits |
|---|---|---|---|
| `service` | string | project folder name | 1 to 64 of `A-Z a-z 0-9 _ . -` |
| `internal_hosts` | list of strings | `[]` | `host` or `host:port`, with no comma, space, or `/` |
| `tail_capture_secs` | integer | `0` (off) | 0 to 300 |
| `tail_buffer_mb` | integer | `32` | 1 to 1024 |

The setup is in [Traces](traces.md).

## `[sink]`

| Key | Type | Default | Limits |
|---|---|---|---|
| `kind` | string | `"local"` | `"local"`, `"s3"`, or `"cloud"` |
| `path` | string | `".reproit/captures"` | Not empty with `"local"` |
| `bucket` | string | none | Required with `"s3"`, refused with the others |
| `region` | string | `"us-east-1"` | Only with `"s3"` |
| `endpoint` | string | `https://s3.<region>.amazonaws.com` | Only with `"s3"`. Starts with `http://` or `https://` |
| `prefix` | string | `""` | Object name prefix in the bucket |
| `cloud_url` | string | `"https://cloud.reproit.com"` | `https://` with no user or password. `http://` only for localhost |
| `api_key_env` | string | `"REPROIT_API_KEY"` | Name of the variable that holds the Cloud key |

`reproit init --cloud` sets the Cloud sink. For S3:

```toml
[sink]
kind = "s3"
bucket = "my-captures"
region = "us-east-1"
```

The S3 credentials come from `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, and the optional `AWS_SESSION_TOKEN`.

## `[store]`

| Key | Type | Default | Meaning |
|---|---|---|---|
| `max_bytes` | integer | `536870912` (512 MiB) | Size quota of the local capture folder and the Cloud cache. At least 1048576 |
| `cache_dir` | string | `.reproit/cache` | Folder of the Cloud cache and the temporary CA bundle, relative to the project root or absolute |

Set `cache_dir` to a writable folder when the root filesystem is read-only. If the folder is in your repository, add it to `.gitignore`.

## `[notify]`

| Key | Type | Default | Limits |
|---|---|---|---|
| `cooldown_secs` | integer | `300` | 0 to 604800. A failure of the same kind in this window sends no notice |
| `slack_webhook_env` | string | none | Variable that holds the webhook URL |
| `linear.api_key_env`, `linear.team_id` | string | none | Both are required for Linear |
| `linear.url` | string | `"https://api.linear.app/graphql"` | Same URL rule as `cloud_url` |
| `jira.url`, `jira.project`, `jira.email`, `jira.token_env` | string | none | All four are required for Jira |

Secrets are named by variable, never stored in the file. `reproit proxy` stops if a named variable is not set. A [complete example](cloud-and-notifications.md#notifications-without-cloud) is in Cloud and notifications.

## `[check]`

```toml
[check]
ignore_response_fields = ["$.created_at", "$.items[0].id"]
```

`ignore_response_fields` is a list of at most 1,000 JSON paths. The response diff skips each path and all fields below it.
