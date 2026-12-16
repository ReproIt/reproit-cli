# Security

## The capture key

Every capture is sealed with one key before it leaves the process: XChaCha20-Poly1305 with a
random nonce. The sink (a local folder, an S3-compatible bucket, or Repro It Cloud) holds only
ciphertext. The key is 64 hex characters.

- Development: `reproit init` writes the key to `.reproit/local.key` with mode 0600. It adds
  `local.key` to `.reproit/.gitignore`. Never commit it.
- Production and CI: set `REPROIT_KEY` to the key. When it is set, it wins over the file.
- If neither exists, `reproit` stops with an error. It never makes a key on its own after
  `init`, and `init` never replaces an existing key.

## Share the key

Anyone who replays a capture needs the same key. Put it in a secret store, for example a CI
secret or a team password manager. Pass it to a teammate through that store. Do not send it by
chat or email, and do not commit it. In CI, expose it as the `REPROIT_KEY` secret, as in
[ci-github-actions.yml](ci-github-actions.yml).

With Repro It Cloud, the capture key stays with you. Cloud gets redacted metadata and the
sealed blob. It never gets the key. A Cloud API key (`REPROIT_API_KEY`) is a separate secret
for the Cloud service. Keep it in the secret store too.

## Rotate the key

The CLI has no rotate command. A capture carries no key ID, and one key opens every capture
in a sink. Today you rotate like this:

1. Generate a new key and put it in the secret store as `REPROIT_KEY`.
2. New captures are sealed with the new key.
3. Captures sealed with the old key cannot be opened with the new one. Keep the old key as long
   as you need those captures, or delete them with `reproit remove <id>`.

A kept check in `.reproit/checks` is sealed with the key that was current when you kept it. After
a rotation, `reproit check` can open it only with that key. Keep the check again from a new
capture, or keep the old key for CI.

## The HTTPS CA

`reproit init` writes a development CA in `.reproit/`: `ca.pem` (certificate), `ca.key`
(private key, mode 0600, git-ignored), and `ca-bundle.pem` (the CA plus your system roots).
The proxy uses it to read HTTPS traffic of your app. `reproit proxy` passes the bundle to the
app it starts through `NODE_EXTRA_CA_CERTS`, `SSL_CERT_FILE`, and `REQUESTS_CA_BUNDLE`.

The CA is not added to the system or browser trust store. Only the app that `reproit proxy`
starts trusts it. Do not add `ca.pem` to a trust store (except for .NET on macOS, below) and
do not share `ca.key`. A holder of
`ca.key` can mint a certificate for any host that a client trusts this CA for. To replace the
CA, delete `ca.pem` and `ca.key` and run `reproit init` again.

### .NET on macOS

.NET on macOS validates certificates with the system Keychain and ignores `SSL_CERT_FILE`, so
the `SslStream` of an app that `reproit proxy` starts rejects the proxy CA (`PartialChain`).
Trust `.reproit/ca.pem` in the macOS Keychain:

```sh
security add-trusted-cert -r trustRoot -k ~/Library/Keychains/login.keychain-db .reproit/ca.pem
```

This makes every app of that user trust the CA, so remove it with `security remove-trusted-cert`
when you stop using `reproit proxy`, and never share `ca.key`. On Linux, .NET reads
`SSL_CERT_FILE`, which `reproit proxy` sets, so no step is needed.

## What redaction protects

Redaction is on by default. It masks, before a capture is sealed:

- auth headers and cookies,
- JSON fields such as `password` and `token`,
- bearer tokens, JWTs, AWS keys, `sk-` and `reproit_live_` keys, private keys, presigned URL
  query signatures, and URL passwords in text.

Each secret becomes a placeholder, so replay still works. Redaction applies to the stored
capture, to notices (Slack, Linear), to the metadata sent to Cloud, and to the sink warning lines
that `reproit proxy` prints to stderr. It is pattern based. A secret in a free-text field with
no known shape is not found. Encryption with the capture key covers that case at rest.

`[redact] inbound = false` in `.reproit/config.toml` keeps the inbound request exact. It stays
encrypted, but it is not redacted.
