# Security

## Capture key

Every capture is sealed before it leaves the process (XChaCha20-Poly1305, random nonce). Sinks hold only ciphertext. The key is 64 hex characters.

| Where | Key source |
|---|---|
| Development | `reproit init` writes `.reproit/local.key` (mode 0600, git-ignored). Never commit it |
| Production, CI | `REPROIT_KEY`. It wins over the file |
| Neither | `reproit` stops with an error. `init` never replaces a key |

- **Share:** anyone who replays needs the same key. Use a secret store (CI secret, password manager), never chat, email, or git. Cloud never gets the key. `REPROIT_API_KEY` is a separate Cloud secret.
- **Rotate:** there is no rotate command and captures hold no key ID. Put a new `REPROIT_KEY` in the store. Old captures and kept checks open only with the old key: keep it, re-keep the checks from new captures, or delete old captures with `reproit remove <id>`.

## Redaction

On by default, before sealing. Masks auth headers, cookies (also in the JSON of a job or a body), JSON fields like `password` and `token`, bearer tokens, JWTs, AWS, Stripe, `sk-`, and `reproit_live_` keys, private keys, presigned URL signatures, and URL passwords.

- Each secret becomes `tok_<16 hex>` (per-capture HMAC). The same secret gets the same placeholder in the request and all outbound calls, and call keys are recomputed, so token lookups replay with no live token stored.
- Applies to captures, notices, Cloud metadata, and proxy warnings.
- Pattern based: a secret with no known shape in free text is not found. Encryption still covers it at rest.
- Binary wire payloads are never changed. gRPC and protobuf bodies (by content type) are not searched or changed, only their headers are redacted. Secrets under 8 bytes are replaced only in their source field. Lookups by a hash of a redacted token diverge on replay.
- `[redact] inbound = false` keeps the inbound request exact (still encrypted). Prefer the `verifyAuth` hook ([sdks.md](sdks.md#hooks)). See [config.md](config.md#redact) for the tradeoff and every other setting.

## Local HTTPS CA

`reproit init` writes `.reproit/ca.pem`, `ca.key` (0600, git-ignored), and `ca-bundle.pem` (CA plus system roots). `reproit proxy` passes the bundle only to the app it starts, through `NODE_EXTRA_CA_CERTS`, `SSL_CERT_FILE`, and `REQUESTS_CA_BUNDLE`. Never add it to a trust store (except below) and never share `ca.key`: it can mint certificates for any host. To replace it, delete `ca.pem` and `ca.key` and rerun `reproit init`.

A checkout or a container image has `ca.pem` but not `ca.key`. Then each `reproit proxy` or replay run makes a CA of its own, writes its bundle to `.reproit/cache/`, gives that bundle to the app through the same variables, says so on stderr, and removes the bundle when it ends. An app that trusts only the committed `ca.pem` (for example through a system trust store) must get `ca.key` too.

## TLS notes

The app talks to the Postgres proxy on loopback, in plaintext or with a certificate of the local CA, and the proxy talks TLS to the server. As in libpq, `sslmode=require` and `prefer` do not check the certificate of the server. `verify-ca`, `verify-full`, `sslrootcert=system`, and `[proxy] upstream_ca` check it. `sslmode=disable` and `[proxy] postgres_tls = "off"` turn TLS off, also with `upstream_ca`, and `postgres_tls = "prefer"` turns the check off. When the app uses TLS to the proxy and the server is not checked, `reproit proxy` prints a warning. SCRAM channel binding (`SCRAM-SHA-256-PLUS`) cannot work across the two legs, so the proxy removes it from the server's offer, and the client uses plain `SCRAM-SHA-256`. The proxy changes `channel_binding` in the app's URL to `disable`. A client that requires it in code cannot connect.

| Platform | Problem | Fix |
|---|---|---|
| .NET on macOS | Ignores `SSL_CERT_FILE`, HTTPS fails with `PartialChain` | `security add-trusted-cert -r trustRoot -k ~/Library/Keychains/login.keychain-db .reproit/ca.pem`. Every app of the user then trusts it, so remove it with `security remove-trusted-cert` when done. Linux .NET needs nothing |
| Rust `reqwest` | Default TLS backend may ignore `SSL_CERT_FILE` (502) | Use a backend that reads system roots, or `ClientBuilder::add_root_certificate` with `.reproit/ca.pem` |
