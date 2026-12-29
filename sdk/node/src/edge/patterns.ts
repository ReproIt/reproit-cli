// A copy of crates/capsule/src/redact/patterns.json, as TypeScript so that no build needs settings.
export default {
  "about": [
    "The secrets of free text, for the CLI, the Node.js and Python SDKs, and Cloud. See docs/redaction-architecture.md.",
    "A match of `head`, then of `tail` right after it, is a secret: the group `secret`, or else all of it.",
    "A match with the group `no` is none. It skips text that no later start can match, so a scan takes linear time.",
    "`start`: `any` place, the start of a `word`, or a `part` of a name, which can also follow a `_`.",
    "`escapes`: `keep` leaves an escaped character as it is, because an escaped `&` is a part of its value.",
    "`only`: the rule of one product, `cli` (with the SDKs) or `cloud`."
  ],
  "escape": "(?<control>\\x1b\\[[0-?]*[ -/]*[@-~]|[\\x00-\\x08\\x0b\\x0c\\x0e-\\x1f\\x7f-\\x9f])|(?<mark>\\\\[abefnrtv0]|(?:\\[|%5[Bb])[0-9;]{0,8}m)|(?<code>\\\\u[0-9A-Fa-f]{4}|\\\\x[0-9A-Fa-f]{2}|%[0-9A-Fa-f]{2}|\\\\/)",
  "rules": [
    {"id": "signed-url", "start": "any", "escapes": "keep", "ignore_case": true, "head": "[?&](?:x-amz-[a-z0-9-]+|signature|expires|awsaccesskeyid|sig|token|access_token)=", "tail": "(?<secret>[^&\\s\"']+)"},
    {"id": "url-login", "start": "any", "escapes": "keep", "head": "://", "tail": "(?<secret>[^/\\s@\"']+)@"},
    {"id": "reproit", "start": "any", "head": "reproit_live_", "tail": "[A-Za-z0-9_-]+"},
    {"id": "private-key", "start": "any", "head": "-----BEGIN [A-Z ]*PRIVATE KEY-----", "tail": "(?:[\\s\\S]*?-----END [A-Z ]*PRIVATE KEY-----|(?<no>[\\s\\S]*))"},
    {"id": "private-key-cut", "why": "Cloud cuts a long text, also inside a key.", "only": "cloud", "start": "any", "head": "-----BEGIN [A-Z ]*PRIVATE KEY-----", "tail": "(?:[\\s\\S]*?-----END [A-Z ]*PRIVATE KEY-----|[\\s\\S]*)"},
    {"id": "bearer", "start": "word", "ignore_case": true, "head": "bearer", "tail": "\\s+(?<secret>[A-Za-z0-9._~+/=-]+)"},
    {"id": "jwt", "start": "word", "head": "eyJ", "tail": "[A-Za-z0-9_-]+(?:\\.[A-Za-z0-9_-]+\\.[A-Za-z0-9_-]*|(?<no>))"},
    {"id": "aws", "start": "word", "head": "(?:AKIA|ASIA)", "tail": "[0-9A-Z]{16}"},
    {"id": "github", "start": "any", "head": "(?:gh[pousr]_|github_pat_)", "tail": "[A-Za-z0-9_]{16,}(?:\\.[A-Za-z0-9_-]+)*"},
    {"id": "slack", "start": "any", "head": "(?:xox[abp]|xapp)-", "tail": "[A-Za-z0-9-]{10,}"},
    {"id": "google", "start": "any", "head": "AIza", "tail": "[A-Za-z0-9_-]{30,}"},
    {"id": "gitlab", "start": "any", "head": "glpat-", "tail": "[A-Za-z0-9_-]{16,}(?:\\.[A-Za-z0-9_-]+)*"},
    {"id": "npm", "why": "No `_` in the tail, so that `npm_config_cache` stays.", "start": "any", "head": "npm_", "tail": "[A-Za-z0-9]{30,}"},
    {"id": "webhook", "start": "any", "head": "whsec_", "tail": "[A-Za-z0-9+/=]{16,}"},
    {"id": "stripe", "start": "word", "head": "(?:sk|rk)_(?:live|test)_", "tail": "[A-Za-z0-9_-]+"},
    {"id": "openai", "why": "A long run with no `-`, so that a service named `sk-payments-api` stays.", "start": "word", "head": "sk-", "tail": "(?:(?:[A-Za-z0-9]+-)*[A-Za-z0-9_]{16,}[A-Za-z0-9_-]*|(?<no>(?:[A-Za-z0-9]+-)*))"},
    {"id": "openai-short", "only": "cli", "start": "word", "head": "sk-", "tail": "[A-Za-z0-9_-]{8,}"},
    {"id": "cookie", "why": "The whole header value. `cookie::Jar` is a path in code.", "start": "word", "escapes": "keep", "ignore_case": true, "head": "cookie:", "tail": "\\s*(?<secret>[^\\r\\n:\\s][^\\r\\n]*)"},
    {"id": "assigned", "why": "A leading backslash is an escaped quote.", "start": "part", "escapes": "keep", "ignore_case": true, "head": "(?:password|passwd|pwd|secret|api_key|apikey|token|reproit_key)\\s*=", "tail": "\\s*(?<secret>\\\\*[^\\s&;\"'\\\\][^\\s&;\"']*)"},
    {"id": "basic", "only": "cloud", "start": "word", "ignore_case": true, "head": "basic", "tail": "\\s+(?<secret>[A-Za-z0-9._~+/=-]+)"},
    {"id": "url-code", "only": "cloud", "start": "any", "escapes": "keep", "ignore_case": true, "head": "[?&](?:code|key|auth|sid|session(?:_?id)?|jwt|otp)=", "tail": "(?<secret>[^&#\\s\"']+)"}
  ]
};
