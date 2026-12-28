# Redaction architecture

How Repro It finds secrets, and what it does with them. For the promises to users, see [security](security.md#redaction).

The code has three layers. A layer uses only the layers above it in this table.

| Layer | Question | Code |
|---|---|---|
| 1. Wire | Where are the values in these bytes? | `crates/capsule/src/wire/` |
| 2. Scanner | Which part of this text is a secret? | `crates/capsule/src/redact/scan.rs`, `patterns.json` |
| 3. Policy | What does a value become for this reader? | `redact/`, `show/`, `export/` |

## Layer 1: wire

`wire/` has one module for each format: `pg`, `mysql`, `mssql`, `bson`, `resp`, `http`, `json`, `protobuf`, and `compressed`. No module knows what a secret is.

- A reader gives typed values: a `Column`, its `Class` (number, date, text, UUID, and so on), and the cells of each row.
- An `edit_*` function gives each value to a callback and writes back only the values that change. Each other byte stays, also the order and the escapes of JSON.
- A reader returns `None` for bytes that it cannot read to the end. The caller then masks the whole value, or refuses the export. It never works on a part of a value.
- `wire::bytes::Bytes` is the only cursor. The proxy codecs use it through `proxy/src/reader.rs`, which gives each error a name.

## Layer 2: scanner

A secret can hide behind an escape: `\u001b[31msk-...`, `%0Atoken=`, or `\npassword=`. The scanner does not put escapes in its patterns. It works in two steps:

1. `View` decodes the text one time, and keeps a map from each place in the view to the original bytes.
2. Each rule of `patterns.json` runs on the view. The map gives the bytes of the secret in the text.

The `about` list in `patterns.json` explains each field of a rule. `Reader` says who gets the text. For `App`, a control character ends a token, because the text next to a secret must stay. For `Person`, a token that a control character splits is still found.

Rules about names, such as `password: "x"` and card numbers, are not in `patterns.json`. They differ between the CLI (`redact/text.rs`) and Cloud (`src/scrub.rs`), because Cloud can mask more than a replay permits.

### One rule list, four scanners

| Target | Scanner | Rules |
|---|---|---|
| CLI and Rust SDK | `crates/capsule/src/redact/scan.rs` | `patterns.json`, the source |
| Node.js SDK | `sdk/node/src/edge/scan.ts` | `patterns.ts`, a copy |
| Python SDK | `sdk/python/src/reproit/_scan.py` | `patterns.json`, a copy |
| Cloud | `src/scan.rs`, a copy | `src/patterns.json`, a copy |

Each target runs the same corpus, `crates/capsule/tests/secret_cases.json`: secrets, escaped forms, and texts that must stay, such as `npm_config_cache`. Each target also checks that its copy is equal to the source. A third item in a case is the result for Cloud, where its rules differ.

To change a rule:

1. Edit `patterns.json`, and add a case to `secret_cases.json`.
2. Copy the rules to the Node.js and Python SDKs.
3. Run `scripts/ci.sh core`.
4. Copy `scan.rs`, `patterns.json`, and `secret_cases.json` to Cloud. Run its CI after the CLI change is on `main`.

## Layer 3: policy

| Policy | Used by | A secret becomes | Other values |
|---|---|---|---|
| Record | The recorder, before the capture is sealed | `tok_<16 hex>`, the same in the whole capture | Stay exact, so replay works |
| Display | `show`, `replay`, `trace`, `bugreport`, metadata | `[REDACTED]` | Stay readable |
| Export | `export` | A placeholder of the same type | Replaced too, except short numbers, times, booleans, and system catalogs |

**Record** (`Redactor::redact` in `redact.rs`) has two passes. The first pass finds the secrets in all that replay gives the app. The second pass replaces them everywhere, also in the calls that the app made with them. Database replies stay exact, and encryption covers them. `link.rs` gives one secret the same placeholder in all captures of a trace.

**Display** (`Hider` in `redact/hide.rs`, `show/mask.rs`) also masks what Record leaves exact. `show/mask.rs` reads the SQL to find which reply columns hold a secret, also behind an alias. The bug report keeps only the shape of the SQL.

**Export** (`Scrubber` in `export/scrubber.rs`) is an allowlist. It replaces each value that no rule permits. It refuses a protocol or a reply that it cannot read to the end.

`show/tokens.rs` is the only SQL lexer of the CLI. When servers can read a text in different ways, it does not guess: a literal then goes to the end of the text.

## Checks

| Risk | Check |
|---|---|
| A secret in shown, exported, or uploaded text | `fuzz_redact`, `fuzz_show_bugreport`, `fuzz_export` ([soak](development.md#checks)) |
| A target that finds other secrets | The shared corpus in each target |
| A text that makes a scan slow | The linear-time test in each target |
| A replay that breaks | `dst_replay`, and the live tests of each SDK |
