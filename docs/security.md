# Security and data handling

What Repro It stores, where the data goes, who holds the keys, and how data
is deleted.

## What a capture holds

A capture is one request that failed, crashed, or took a new success path.

| Part | Content |
|---|---|
| Request | Method, path, headers, and body. A body above 256 KiB keeps only its digest and size. |
| Response | Status, headers, body, and the error identity (type, frame, function, route, message). |
| Effects | Each dependency call and its result: HTTP, database (SQL, parameters, rows), cache, clock, random values, timers, environment reads, crypto, and spawned jobs. |
| Prefix | At most 64 earlier operations of the same process, at most 4 MiB. |
| Metadata | Revision, runtime, SDK version, request ID, the masked subjects, and the ID of the mask key. |

Redaction runs in the engine before data is written to disk or sent. By
default it replaces every string in a request, a response, an outbound HTTP
call, SQL parameters and rows, MongoDB commands and results, cache values,
and job messages with a keyed mask (decision 244). These stay raw, because
they are clearly not personal data: numbers, booleans, null, a token of at
most 32 characters of `[A-Za-z0-9_.-]` (so no `@`), an ISO date or time, a
UUID, and the random values of the capture. Binary data stays raw: a binary
body, and bytes in an SQL value (`\x` and hex). Protocol headers, the URL
scheme and host, SQL text, cache keys, environment values (their own rule),
and the error type, frame, function, and route also stay. An error text
keeps its words, but each value that is masked elsewhere is replaced in it.
A text that the app made from a random value (`todos/7/<uuid>`, with only
plain parts besides) stays raw too, and so does white space only.
`[redact] keep` keeps more strings raw by JSON path, whose last name also
names an SQL column. `[redact] keep_bodies` keeps the request body of a route
(`POST /files`). A kept value still gets each rule below.

The rules below run first and also apply to plain values. They replace each
of these values with a keyed mask:

- Credential headers (`authorization`, `cookie`, `set-cookie`, `x-api-key`,
  and others) and `[redact] headers`.
- Each string under a secret name (`password`, `token`, `secret`, `api_key`,
  `session_id`, `cvv`, `card_number`, and similar), in bodies, queries, SQL
  parameters, and result rows.
- The `[redact] fields` rules. `init` adds `$.email`, `$.password`, `$.token`.
- Environment values with a secret name (`*_KEY`, `*_SECRET`, `*_TOKEN`,
  `*_PASSWORD`, and similar) or a secret shape: a URL or connection string
  with credentials, a private key, a known token format, or a high-entropy
  string of 20 or more characters. Plain values (numbers, booleans, names,
  URLs without credentials) stay raw. `[redact] keep_env` keeps a value.
  Also connection URL passwords.
- Signed tokens and password hashes that crypto calls make.
- Emails, phone numbers, US Social Security numbers, and card numbers in any
  text, also URL-encoded.

A rule mask keeps the shape of the value, so replay still matches it. A
default mask is `redacted-` and 32 hex digits, and replay matches it too.
A name or a street address that is one plain token (`Ann`, `Main-St`) stays
in clear unless a person field or a `[redact] fields` rule names it. A
longer name or address gets a default mask.
- **The journal** gets the rules but not default masking, because it runs
  on the request path and has a CPU budget. So the journal and a sealed
  crash object keep the strings that only default masking would mask,
  under the seal. The journal is sealed with a per-process key and deleted
  after a clean exit. A sealed crash object holds the journal records under
  a record key sealed to `[sink] public_key` until it expires. A crash
  capture gets default masking when it is built: at the next start before
  upload, and in the CLI when it opens a sealed crash object. Every CLI
  output of a crash capture is default-masked.
Never stored: the clear value of a masked field, the input and key of a
crypto call (only their digests), the journal key (never written to disk), and
the seal private key (the app never reads it, and `init` never prints it).

## Data flow

| Step | Where | What is stored |
|---|---|---|
| 1. App and SDK | Server process | The SDK hooks record each operation in memory. |
| 2. Journal | Server disk, `REPROIT_JOURNAL_DIR` (default `.reproit/journal/`) | Redacted records, sealed with a per-process key. File mode `0600`. The file is deleted after a clean exit. |
| 3. Sealed capture | Server process | The engine redacts the capture, then seals it to `[sink] public_key` (age, ML-KEM-768 and X25519). |
| 4. Spool | Journal directory, `spool/` | Sealed captures that could not upload yet. |
| 5. Sink | Your bucket or directory | `captures/<id>.json` (sealed), and one empty `subjects/<mask>/<id>.json` per subject. |
| 6. CLI | Developer machine or CI | `bugs`, `reproit <id>`, `keep`, and `check` read the sink and open captures with `REPROIT_PRIVATE_KEY`, or else with the key file. |
| 7. Kept checks | Repository, `reproit/kept/<id>.json` | Minimized, redacted, and not sealed. `keep` gives each random value new bytes, refuses data that looks secret, and lists each stored field for review. |

Without `[sink] public_key`, the SDK writes and uploads no capture. A reader
of the sink without the private key sees object names, sizes, and times. The
names under `subjects/` hold masks, not clear values.

## Keys

| Key | Kind | Where it lives | Who holds it |
|---|---|---|---|
| Seal public key | age public key | `[sink] public_key` in `reproit.toml` | The repository and the app |
| Seal private key | age private key | The key file `reproit/keys/<project>-<hash>.key` in the user config folder (mode 0600, or a user-only ACL on Windows), and the CI secret `REPROIT_PRIVATE_KEY` | Developers and CI. Never the server. |
| Mask key | 32 or more random bytes | The mask key file `reproit/keys/<project>-<hash>.redact-key` beside the private key file, and the server secret `REPROIT_REDACT_KEY` or `REPROIT_REDACT_KEY_FILE` | The server, and the people who run `remove --subject` |

`reproit init` makes the seal key pair and the mask key. It writes the private
key to the key file and prints only its path, never the key (decision 236).
Copy the file into the CI secret, for example with
`gh secret set REPROIT_PRIVATE_KEY < <path>`. It writes the mask key to a
file beside the key file in the same way, and prints only its path (decision
250). The mask key is the one secret of the server. Copy its file into the
server's secret store, for example with
`gh secret set REPROIT_REDACT_KEY < <path>`, or mount it as a file and set
`REPROIT_REDACT_KEY_FILE`. Never commit a secret, and never print one into a
log.

**Seal key rotation.** `reproit init --rotate-key` makes a new key pair. It
writes the new public key to `[sink] public_key`, so the SDK seals only with
the newest key. It writes a new key file with the new private key and the old
keys, and removes the old file. The key file and `REPROIT_PRIVATE_KEY` can hold
several private keys, one per line or separated by spaces. The CLI opens a
capture with any key that it has. Copy the new file into the CI secret. Keep an
old private key until the captures sealed with it expire (`retention_days`).

**Mask key rotation.** Set a new `REPROIT_REDACT_KEY` on the server. The same
value then gets a different mask. The effects are:

- Grouping does not change. The group key is the error type, the file, the
  function, and the route. Masks are not part of it.
- Kept checks still run. A check compares masks exactly only when its mask
  key ID is the key of the replay. Otherwise any value matches a mask.
- `remove --subject` finds only data masked with the key it is given. To
  erase a person from older captures and kept checks, run it again with the
  old key in `REPROIT_REDACT_KEY_FILE` or `REPROIT_REDACT_KEY`. Keep the old
  key while that data exists.

Without a valid mask key (not set, empty, or below 32 bytes), the SDK does
not record. It logs one error that says how to make a key, and the app runs
as usual. `reproit init --check` fails for the same reason.

**Loss and leaks.**

| Event | Effect | What to do |
|---|---|---|
| Seal private key lost | Nobody can open the captures sealed with it. `remove` opens a capture before it deletes it, so it fails for these captures. | Rotate the key. The old captures expire with `retention_days`. You can also delete them in the bucket. |
| Seal private key leaked | A reader of the sink can open the captures sealed with it. | Rotate the key. Delete the captures sealed with the old key. Remove the old key from all holders after that. |
| Mask key lost | `remove --subject` cannot find the older data. | Set a new key. The older captures expire. Review older kept checks by hand. |
| Mask key leaked | A holder can mask a guessed value and find it in a capture, a kept check, or a `subjects/` name. | Set a new key. Keep the old key only in the secret store for `remove --subject`. |

## Sink permissions

Give the app and the developers different credentials. Paths are relative to
the sink prefix. The app writes `captures/` and `subjects/`. At each start it
also writes, reads, lists, and deletes one object under `check/`. Without that
access, it logs one failed check and still uploads. Developers and CI read,
list, and delete in `captures/`, `subjects/`, and `check/`.

| Sink | App | Developers |
|---|---|---|
| `s3` | `s3:PutObject` on `captures/*`, `subjects/*`. For the start check: `s3:GetObject`, `s3:DeleteObject` on `check/*`, `s3:ListBucket` with prefix `check/`. | `s3:GetObject`, `s3:ListBucket`, `s3:DeleteObject`. For `init`: `s3:GetLifecycleConfiguration`, `s3:PutLifecycleConfiguration`. |
| `gcs` | `storage.objects.create`. For the start check: `storage.objects.get`, `storage.objects.list`, `storage.objects.delete`. | `storage.objects.get`, `list`, `delete`. For `init`: `storage.buckets.get`, `storage.buckets.update`. |
| `azure` | SAS or role with create and write. For the start check: read, list, delete. | Read, list, delete. The lifecycle policy needs Azure Resource Manager access. |
| `dir` | Write to the directory, list and delete in `captures/` and `subjects/`. | Read, list, delete. |

`init` sets the lifecycle rule for `s3` and `gcs`. It refuses to replace a
bucket rule that Repro It did not write, and prints the rule to merge. For
`azure`, it prints the rule and the `az storage account management-policy
create` command. The rule deletes `captures/` and the `subjects/` index after
`retention_days`.

## Upload failure policy

A slow or failed sink never blocks a request. Uploads run on one background
thread. It logs one line when uploads start to fail and one when they work
again. These bounds apply to each process:

| Bound | Value | Source |
|---|---|---|
| Upload queue | 16 captures and 32 MiB. A full queue drops the capture and counts it. | `crates/record/src/limits.rs:22-23` |
| Attempts per capture | 1, then 3 retries with a pause of 200 ms that doubles | `limits.rs:25`, `crates/engine/src/sink/upload.rs:19` |
| HTTP timeouts | 3 s to connect, 30 s per request, 5 s for a metadata server | `crates/engine/src/sink/http.rs:16-19` |
| Disk spool | 64 MiB. When full, the oldest capture is deleted first. One warning. | `limits.rs:86`, `sink/upload/spool.rs` |
| Spool retry | At start, after each success, and every 30 s | `upload.rs:20` |
| Disk full | The journal and the spool stop, with one warning. A thread tries again every 30 s. The app runs on. | `limits.rs:37`, `crates/engine/src/disk.rs` |
| Shutdown (`SIGTERM`) | The queue drains for at most 5 s. The rest goes to the spool. | `limits.rs:90` |
| Memory pressure | At 90% of the cgroup memory limit, read every 50 ms, the SDK uploads the unfinished operations. | `limits.rs:88`, `crates/engine/src/memory.rs:17` |
| Journal size | 256 MiB default, 64 MiB to 16 GiB. A cgroup limit makes it smaller, down to 8 MiB. | `limits.rs:26-30` |

## Deletion

- **Retention.** A capture expires after `[sink] retention_days`: default 30,
  at most 365. Its `subjects/` index objects expire with it. The bucket
  lifecycle rule deletes them for `s3`, `gcs`, and
  `azure`. For a `dir` sink, and for `.reproit/captures/` with no sink, the
  app deletes expired captures and index objects at each start, on its own
  thread, at most 10,000 each time.
- **One capture.** `reproit remove <id>` deletes the capture and its subject
  index objects. For a kept check, it needs `--reason <text>`.
- **One person.** `reproit remove --subject <value> --dry-run` lists every
  capture and kept check that holds the mask of the value. Without
  `--dry-run`, it deletes them and their index objects. It needs the
  mask key that the app recorded with. It refuses more than
  100,000 captures before it deletes anything. Commit the removed kept checks.
- The SDK drops a capture with more than 4,096 subjects, because
  `remove --subject` could not find all of them.
