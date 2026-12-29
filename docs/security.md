# Security

| Question | Answer |
|---|---|
| Who can open a capture? | Anyone with `REPROIT_KEY`. A sink holds only encrypted captures |
| Does Cloud get the key? | No. `REPROIT_API_KEY` is a separate secret |
| What can Cloud read? | The [metadata fields](#what-cloud-can-read), after redaction |
| Is every secret redacted? | No. Redaction finds [known names and patterns](#redaction). Encryption covers the rest |

## Capture key

```bash
export REPROIT_KEY="<the 64 hex digits in .reproit/local.key>"
```

`reproit` seals each capture with XChaCha20-Poly1305 and a random nonce before it writes the capture to a sink.

| Where | Key source |
|---|---|
| Development | `.reproit/local.key`. `reproit init` writes it with mode 0600, and git ignores it |
| Production and CI | `REPROIT_KEY`. It has priority over the file |
| Neither | `reproit` stops with exit code 2 |

- **Share it safely.** Each person who replays needs the same key. Use a secret store or a password manager, never chat, email, or git.
- **Do not make a second key.** `reproit init` never replaces a key. On a clone with no key, set `REPROIT_KEY` and do not run `init`.
- **Keep it out of images.** Add `.reproit/local.key` and `.reproit/ca.key` to [`.dockerignore`](deploying.md#docker).

### Rotate the key

There is no rotate command, and a capture does not name its key. Old captures and kept checks open only with the old key.

1. Put a new `REPROIT_KEY` in the secret store.
2. Record the failures again and keep the new captures.
3. Delete the old captures with `reproit remove <id>`, or keep the old key to open them.

## API key scopes

| Scope | Give it to | If it leaks |
|---|---|---|
| `ingest` | Production apps | Can upload captures and read the trace IDs of recent failures. Cannot read or delete a capture |
| `ci` | CI jobs and coding agents | Can read metadata, download encrypted captures, and report check results |
| `admin` | Developer machines | Can also rename and delete captures |

No scope can decrypt a capture without `REPROIT_KEY`. Setup is in [Cloud and notifications](cloud-and-notifications.md#api-key-scopes).

## What Cloud can read

Cloud stores these fields without encryption. The SDKs that record in process send the same fields.

| Field | Content |
|---|---|
| `id` | Capture ID, which holds the time of the failure |
| `route` | Method and path, without the query. For a job, `job:<name>` |
| `status`, `http_status` | `failed` or `process_crashed`, and the HTTP status |
| `error_kind`, `error_message` | Exception type and message, at most 500 characters each |
| `error_fingerprint` | Error kind with the first app frame, or with the route. At most 128 characters |
| `service`, `trace_id` | Service name and trace ID |
| `origin`, `kind`, `name` | How the capture was made, failure or success, and its display name |

- Cloud also gets the size of each encrypted capture, and the commit, branch, and results of `reproit check`.
- Before the upload, the CLI masks known secret patterns in the route, the error fields, and the name. Cloud masks them again before it stores them.
- **Other data stays readable.** An email address, or an ID in a path or in an error message, matches no pattern. Do not put personal data in error messages.
- Cloud sends the redacted summary to the Slack, Linear, and Jira integrations that you connect.

## Redaction

Redaction is on by default and runs before encryption. It covers captures, notices, Cloud metadata, and proxy warnings.

| Found by | Examples |
|---|---|
| Header name | `authorization`, `cookie`, `set-cookie`, `proxy-authorization`, `x-api-key`, `x-auth-token`, `x-csrf-token`, `x-amz-security-token` |
| Field name | `password`, `passwd`, `secret`, `token`, `apikey`, `accesskey`, `privatekey`, `credential`, `authorization`, `cardnumber`, `cvv`, `ssn` |
| Pattern in text | Bearer tokens, JWTs, `AKIA...`, `ASIA...`, `sk_live_...`, `sk-...`, `reproit_live_...`, `whsec_...`, tokens of GitHub, GitLab, Slack, Google, and npm, private keys, presigned URL signatures, URL passwords |

Replies of databases, caches, and brokers are the exception: they stay exact in the encrypted capture, because replay needs the exact bytes. `reproit show` and the MCP tool `show` decode these replies and redact them again before they print. They mask a column by its name, also behind an alias or as a JSON key, and mask the whole reply when they cannot follow a secret to its column. `show` also prints the `verify_auth` claims with these rules, and masks `jti`, `sid`, `nonce`, and session IDs in them. The subject, email, and roles stay. A value that `show` masks by its name, or that the request held as a secret, is also masked where it occurs again in the output. A secret of 3 to 7 bytes is masked there only as a whole word. A secret with no known name or pattern, such as a code in a `notes` column, is still shown. Read the output before you share it.

A replayed app gets the exact replies, so its errors, its calls, and its log lines can quote a secret. Each output of a replay hides what `show` hides: the text, `--json`, `--markdown`, MCP, and the lines that the app prints. With `--debug`, the app writes to your terminal directly, and nothing is masked.

A field matches when its name contains one of these words, without regard to case, `-`, `_`, or `.`. Fields are found in JSON, also in a text that holds JSON, in form bodies, the query, and quoted text. A text that holds JSON keeps each other byte, with its spaces and the order of its names, because an app can use the text as it is.

A JSON number stays when only `token` matches its name and the name does not end in `token`, such as `max_tokens`, `token_count`, or `token_version`. To replace these too, add `token` or the full name to `fields`. A name that ends in `token` can hold a one-time code, so its number is replaced.

Add your own names in `.reproit/config.toml`:

```toml
[redact]
headers = ["x-internal-token"]
fields = ["national_id"]
```

Text that no replay reads has more rules: Cloud metadata, notices, proxy warnings, and the output of `show`. There, a name that ends in `pin` is blocked too. A number after a blocked name, a value after `name=`, and the value of a blocked column in a duplicate-key error are masked. Bytes in hex are masked when they name a secret or hold a token.

### Placeholders

Each secret becomes `tok_<16 hex>`, an HMAC under a random key that exists only while one capture is redacted. A secret gets the same placeholder everywhere in the capture, also where it is percent encoded or escaped for JSON, so a token lookup still replays. All other bytes of a body stay, with the order of its names, its spaces, and its escapes.

Your app can also read a secret back from a database, whose replies stay exact, and send it on. The recorded call then holds the placeholder. For this, the encrypted capture keeps a list of the replaced secrets that it still holds in another part, such as a reply, with their placeholders. The list adds no secret that is not in the capture already. Replay uses it to compare calls. No command prints it, and an exported file does not have it.

Each service of a trace makes its own placeholders. `reproit trace` finds the pairs from the request that one service sent and the other one received, and uses one placeholder for both. The key does not come from the trace ID, because Cloud and logs can show that ID, and then a short password could be guessed from its placeholder.

An app that verifies a token in process rejects the placeholder. Use the [`verifyAuth` hook](sdks.md#hooks), which records only the claims.

### Masked values and the verdict

A placeholder is not the value that production had. A replay of the capture that reproduces the failure shows that the placeholders do not stop it. Without that replay, `reproit` does not call a changed result a sure fix: it gives a warning, or no verdict. The proof that a kept check carries is a hash of the capture and holds no value. See [the rules](protocol.md#proof-of-a-masked-capture).

### What stays exact inside the encrypted capture

| Data | Reason |
|---|---|
| A secret that your app sends in an outbound call from its own config | Only blocked headers, and secrets found in the inbound request, HTTP replies, or recorded values, are replaced in outbound calls |
| Reply bytes of databases, caches, and brokers | Wire data is never changed |
| A value under a secret name in the claims that `verify_auth` returned | The app compares the claims, and a name such as `authTokenType` does not say that its value is a secret. It is replaced in every other part, it leaves the error message and the assert reason, and `show` and replay mask it. A secret pattern, and a field in `[redact] fields`, are replaced in the claims too |
| gRPC and protobuf bodies, and binary bodies | They are not searched. gRPC headers are redacted. The strings and numbers of a MongoDB command are searched for the secrets of the request |
| Environment values read with the `env(name)` hook | They are not searched. Do not read a secret through this hook. Read it from the environment directly |
| Random bytes that the SDK records, such as those of `secrets.token_hex` or `crypto.getRandomValues` | Replay must give the same ID again. A token that your app makes from them can be rebuilt from the capture. `reproit show` leaves them out |
| A secret under 8 bytes, outside the field that held it | A short value matches unrelated text. Replay compares both forms as equal. The error message and the assert reason are not exact: they reach Cloud and notices, so each short secret in them becomes `[REDACTED]`. A secret under 4 bytes is masked there only as a whole word |
| A number, a list, or an object under a blocked name, or a cookie field, in a text that holds JSON, such as a queue message in an HTTP body | A new text would not match the call that your app makes from it. The other strings under a blocked name are replaced. The error message, the assert reason, and `reproit show` do not show these values. The Node and Python SDKs replace each value in the event of a job |
| A secret with no known name or pattern | Redaction cannot find it |

- The proxy never records the login exchange of NATS, AMQP, and Kafka, or a MongoDB login.
- A lookup by a hash of a redacted token diverges in replay.
- `[redact] inbound = false` keeps the inbound request exact, still encrypted. See the [tradeoff](config.md#redact).

### Compressed bodies

Redaction decodes `gzip`, `deflate`, `br`, and `zstd` HTTP bodies and broker messages, also stacked ones, to find their secrets. The stored bytes stay exact, so the app gets the same bytes in replay. The secrets leave the error message, the assert reason, and the output of each command. A compressed call in a divergence shows only its size. gRPC and protobuf messages have no field names, so redaction cannot tell which of their strings is a secret. No error message, assert reason, or printed app line repeats a string of 8 bytes or more from such a message, compressed or not. A shorter one can show there.

A body is unreadable when its encoding is unknown, its bytes are broken, it has more than 4 encodings, it decodes to more than 8 MiB, or the compressed bodies of one capture decode to more than 32 MiB. Then the error message and the assert reason become `[REDACTED] (a compressed body cannot be read, so its secrets are not known)`, and replay and `show` mask each text of the capture.

Versions up to 0.4.8 of the CLI and of the Node and Python SDKs did not decode compressed bodies. This version also masks their captures when it reads them. It cannot change the metadata that Cloud already has, or a notice that was sent.

The recorders for serverless and edge apps use the same rules, and stop after 2 seconds. Some runtimes cannot decode each encoding. A body in such an encoding is unreadable:

| Recorder | Unreadable |
|---|---|
| Node.js on Lambda and Vercel | `zstd`, when `node:zlib` of the Node.js version does not have it |
| Workers and Vercel Edge | `zstd` and `br`, when `DecompressionStream` of the runtime does not have them. A `gzip` body with more than one member |
| Python on Lambda | `br`. `zstd` before Python 3.14 |

## Exported files

`reproit export <id> [--out <path>]` writes a file that is not encrypted, so that you can share a bug in public. It first replaces the values. Then it replays the file offline and checks that the same failure occurs. **Run `reproit show <path>` and read all of the output before you share the file.**

| Data | In the file |
|---|---|
| Texts in bodies, queries, SQL literals and parameters, Redis commands, and replies | A placeholder of the same kind, such as `str_001`, `user_1@example.invalid`, or a UUID. One value has one placeholder, so IDs and joins agree |
| Credentials | `tok_<16 hex>` in the inbound request. Removed from outbound calls and replies |
| Forwarding, tracing, and internal headers, `Host`, and environment values | Removed |
| Hosts, IP addresses, and paths | Placeholders. An error keeps only the base name of its file and the line |
| Numbers and dates under a name such as `phone`, `pin`, `birth`, `zip`, or `passport`, and texts of 7 or more digits | Placeholders. A long number keeps its side of the 32, 53, and 64-bit limits |
| Service name, trace ID, and display name | Removed |
| Error message | A placeholder. The error type stays, and a replay prints the message of your app |

In a URL and a form, each part that stays keeps its percent encoding byte for byte. A placeholder gets the encoding that the signs of the old value had, so that your app sends the same bytes for it.

If the file does not reproduce the result, `export` first names what the replay points to: a field of the response that differs, or a value that the SQL holds too. Then it lists all columns and fields with replaced values (at most 200 in the text), so that you can choose what to keep with `--keep-column` or `--keep-value`. It does not suggest a name when keeping it would put a private value into the file. `export` also warns, by column or field name, when a kept value can be a password hash, a key, or other private data.

**These stay, so look for them:**

- Numbers, dates, and booleans under other names. An amount, an age, or an integer ID is exact.
- The names of recorded values, because replay looks each value up by its name. An ID inside a name, such as `quota:<user id>`, changes as it changes in the data. A name that holds a secret or an email address is replaced, and `export` warns.
- Table and column names, names of JSON, form, and Redis hash fields, and lowercase words in a URL path. A name that looks like an ID, or that has a dot, becomes a placeholder. A key such as `{"alice": 3}` does not.
- In the replies to the type lookups of a Postgres driver: names that every server has, such as `pg_catalog`, `public`, and `int4`, one-letter type codes, and names that the SQL or a column of the file shows already. The catalogs name every object of the database, so each other table, column, type, or enum label becomes a placeholder, the same one as in your data. If your driver maps a type or a label by its name, keep it with `--keep-value <name>`. A statement that also reads a user table or a table of another schema is a user query, and its replies keep no such names.
- The capture ID, which holds the time of the failure, and the recorded clock and `Math.random` values.
- Each value that you keep. `--keep-column <name>` keeps the values of a column or a field, and `--keep-value <literal>` keeps one value. You can repeat both.

The export writes a compressed body of the request, of an HTTP reply, or of the response decoded and without `content-encoding`, so that its values can be replaced.

**The export fails closed.** It writes no file for a protocol other than HTTP, Postgres, MySQL, and Redis, or for a body or reply that it cannot decode, such as an image or protobuf, also compressed. A compressed body with an unknown encoding, broken bytes, or more than 4 MiB of decoded text stops it. The message names the call: its phase, its number, its method, and its URL without the query. No option raises this limit. A database value of an unknown binary type also stops it. A private value that is still in the file also stops it, and the message names its column or field, never the value. `--no-verify` skips only the replay.

**A file from a stranger is data only.** Replay never takes a command or an environment variable from it, also after someone edits it. The command comes from your `.reproit/config.toml`, or from `-- <cmd>`. The file does not say which backend variables your app needs, so set them in your shell or in `.env`, as to run the app. Replay points each one at a local proxy and never at your server ([protocol.md](protocol.md#backends-in-replay)). The recorded timezone is not in the file, so set `TZ` yourself for a timezone bug. `reproit` refuses a file with no `portable` and `scrubbed` marks. These marks are not a signature: they do not show who made the file, or that it is clean.

Your app still runs on input from the file. To check a file from a public issue, use a container with no network, as in the [GitHub workflow example](../examples/github-verify-issue-cap).

## Bug reports

`reproit bugreport [<id>] [--out <path>]` writes JSON that you can read in full and then share. It copies only the values in this table. It does not redact a full dump.

| Part | What it holds |
|---|---|
| Environment | CLI version, OS, and CPU type |
| `dependencies` | Versions of the SDK, the runtime, and well-known frameworks and drivers, from `package.json`, `pyproject.toml`, `uv.lock`, `Cargo.toml`, and `*.csproj` in the project folder. Other packages are left out |
| `config` | The settings in `.reproit/config.toml`. Switches, numbers, `[sink] kind`, and `postgres_tls` stay. Each other value is `<redacted>` |
| `health` | The counters that `reproit proxy` saved in a local sink, or `null` with another sink |
| `errors` | Problems that the command found, such as a missing key, in fixed words. The proxy keeps no log file, so its earlier warnings are not here |
| `capture`, with an ID | Kind, status, protocols, and for each call the command, the message types, the Postgres column type OIDs, the HTTP status, the header names, and the SQL without values. `ticks_summary` counts the recorded clock, random, UUID, auth, environment, and value reads. It has no value and no name |
| `replay_verdict` | The latest local replay: capture ID, verdict, `startup`, `diverged_at_call`, and `same_sql_different_params`. With an ID, it is `null` unless that replay was of this capture |

- **Names stay.** The SQL keeps table and column names, and HTTP and broker calls keep header names. Check that these names are not private.
- **SQL that is not clear is cut.** Where servers read a text in different ways, such as a backslash in a literal, the rest of the statement becomes `<cut>`.
- **Call keys are left out**, because a key holds a digest of the values, and a short value can be guessed from it.
- **Replay first.** `reproit <id>`, `keep`, `check`, and `create` save the structure of their last replay in `.reproit/cache/last-replay.json`, which git ignores. `[store] cache_dir` moves it. The file holds only the fields in the table: no SQL, value, body, header, or error text. A replay that ends in an error removes the file. `reproit trace` does not write it.
- `diverged_at_call` is the `n` of the recorded call that replay expected. It is `null` when nothing diverged, or when replay had used every recorded call of that protocol.
- Without an ID, the command opens no network connection. With an ID, it reads the capture from your sink.
- It never reads `.env` files.

## HTTPS interception

`reproit init` makes a local certificate authority (CA), so that the proxy can record HTTPS calls.

| File in `.reproit/` | Content | Commit it |
|---|---|---|
| `ca.pem` | CA certificate | Yes |
| `ca-bundle.pem` | CA certificate and the system roots | Optional |
| `ca.key` | CA private key, mode 0600 | Never. It can sign a certificate for any host |

- `reproit proxy` gives the bundle only to the app that it starts, in `NODE_EXTRA_CA_CERTS`, `SSL_CERT_FILE`, and `REQUESTS_CA_BUNDLE`.
- **No `ca.key`, as in an image:** each run makes its own CA, writes the bundle to `.reproit/cache/`, says so on stderr, and removes the bundle when it ends.
- **To replace the CA:** delete `ca.pem` and `ca.key`, then run `reproit init` again.
- Do not add the CA to a trust store, except for .NET on macOS.

| Client | Problem | Fix |
|---|---|---|
| .NET on macOS | It ignores `SSL_CERT_FILE`, and HTTPS fails with `PartialChain` | Trust the CA with the commands below. .NET on Linux needs nothing |
| Go on macOS and Windows, with less than `go 1.27` in `go.mod` | It ignores `SSL_CERT_FILE`, and HTTPS fails | Add `godebug x509sslcertoverrideplatform=1` to `go.mod`. Go on Linux needs nothing |
| Rust `reqwest` 0.13 on macOS and Windows, and the `native-tls` backend | They ask the system and ignore `SSL_CERT_FILE` | Use `reqwest` 0.12 with `rustls-tls-native-roots`, or add the roots with the code below |
| Java clients other than `ReproitHttp` | The JDK does not read `SSL_CERT_FILE` | Use `ReproitHttp.sslContext()` and `trustManager()`. See [Outbound calls](sdks.md#outbound-calls) |

```rust
// reqwest 0.13
let mut http = reqwest::Client::builder();
if let Ok(file) = std::env::var("SSL_CERT_FILE") {
    http = http.tls_certs_only(reqwest::Certificate::from_pem_bundle(&std::fs::read(file)?)?);
}
```

When an app refuses the CA, `reproit proxy` prints a warning that names the host.

```bash
security add-trusted-cert -r trustRoot -k ~/Library/Keychains/login.keychain-db .reproit/ca.pem
security remove-trusted-cert .reproit/ca.pem   # when you are done
```

While the CA is trusted, every app of that user trusts it.

## TLS notes

The app talks to the proxy on loopback. The proxy opens its own TLS connection to the real server.

| Postgres setting | Connection to the server |
|---|---|
| `sslmode=disable`, `[proxy] postgres_tls = "off"` | Plaintext, also with `upstream_ca` |
| `sslmode=prefer`, `postgres_tls = "prefer"`, or no setting | TLS when the server offers it. The certificate is not checked |
| `sslmode=require` | TLS. The certificate is not checked, as in libpq |
| `sslmode=verify-ca`, `verify-full`, `sslrootcert=system`, `[proxy] upstream_ca` | TLS. The certificate is checked |

- When the app uses TLS to the proxy and the proxy does not check the server, `reproit proxy` prints a warning.
- SCRAM channel binding cannot pass through a proxy. The proxy removes `SCRAM-SHA-256-PLUS` from the offer of the server, and the client uses `SCRAM-SHA-256`.
- The proxy sets `channel_binding=disable` in the URL of the app. A client that requires channel binding in code cannot connect.

For [host and port variables](config.md#host-and-port-variables), the certificate check uses the host name of your variable. The app gets the TLS settings beside the pair turned off, because its connection ends at the proxy on loopback. A capture holds the names of these variables and no host, port, or password, and no warning prints a value. Replay takes these names from the capture, so a later change of `[env]` cannot leave one of them on the real server ([protocol.md](protocol.md#backends-in-replay)).

The exact mode rules are in [Postgres TLS](config.md#postgres-tls). SQL Server rules are in [SQL Server values](config.md#sql-server-values).
