//! `reproit init`: make `.reproit/` with a config, a dev key, and a CA for HTTPS interception.

use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use anyhow::{Context, Result, anyhow};
use reproit_engine::Cipher;
use reproit_proxy::Ca;

use crate::config::{CLOUD_KEY_ENV, Config, DIR, FILE};
use crate::key;
use crate::servers::free_ports;

pub const CA_CERT: &str = "ca.pem";
pub const CA_KEY: &str = "ca.key";
pub const CA_BUNDLE: &str = "ca-bundle.pem";

const SYSTEM_BUNDLES: [&str; 2] = ["/etc/ssl/cert.pem", "/etc/ssl/certs/ca-certificates.crt"];

const TEMPLATE: &str = r#"# Repro It project settings. See docs/protocol.md.

[app]
# The argv that starts your app (no shell). Replay needs it.
command = __COMMAND__
# Replay sets this variable to a free port, and the app must listen on it.
port_env = "PORT"
ready_timeout_ms = 30000
request_timeout_ms = 30000

[env]
# The variables that hold the database and cache URLs.
database = "DATABASE_URL"
redis = "REDIS_URL"

[proxy]
# Record-mode listen addresses. Init picked ports that were free, so that two projects on one
# machine do not collide. Port 0 picks a free port at each start.
control = "127.0.0.1:__PORT__"
http = "127.0.0.1:__PORT__"
postgres = "127.0.0.1:__PORT__"
redis = "127.0.0.1:__PORT__"
mysql = "127.0.0.1:__PORT__"
mssql = "127.0.0.1:__PORT__"
mongodb = "127.0.0.1:__PORT__"
nats = "127.0.0.1:__PORT__"
amqp = "127.0.0.1:__PORT__"
kafka = "127.0.0.1:__PORT__"
no_proxy = ""

[sink]
# "local" keeps captures in `path`. "s3" uses bucket, endpoint, region, and prefix, with
# credentials from AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY, and AWS_SESSION_TOKEN.
# "cloud" sends sealed captures to Repro It Cloud (cloud_url = "https://cloud.reproit.com",
# api_key_env = "REPROIT_API_KEY"). The capture key never leaves this machine.
kind = "local"
path = ".reproit/captures"

[redact]
# Extra header names and JSON field names to remove from captures.
headers = []
fields = []
"#;

/// The config text with `argv` as the app command and free loopback ports for the proxies.
///
/// # Errors
/// No loopback port is free.
pub fn config_text(argv: &[String]) -> Result<String> {
    let command = toml::Value::Array(argv.iter().cloned().map(toml::Value::String).collect());
    let mut text = TEMPLATE.replace("__COMMAND__", &command.to_string());
    for port in free_ports(TEMPLATE.matches("__PORT__").count())? {
        text = text.replacen("__PORT__", &port.to_string(), 1);
    }
    Ok(text)
}

/// # Errors
/// A file cannot be written, or key or CA generation fails.
pub fn run(
    dir: &Path,
    force: bool,
    argv: &[String],
    cloud: bool,
    out: &mut impl Write,
) -> Result<()> {
    let base = dir.join(DIR);
    std::fs::create_dir_all(&base).with_context(|| format!("cannot create {}", base.display()))?;
    let config = base.join(FILE);
    if force || !config.exists() {
        std::fs::write(&config, config_text(argv)?)
            .with_context(|| format!("cannot write {}", config.display()))?;
        writeln!(out, "wrote {}", config.display())?;
    } else if !cloud {
        // With --cloud the config is rewritten next, so "kept" would be wrong.
        writeln!(out, "kept {} (use --force to replace)", config.display())?;
    }
    // A new key would make every stored capture unreadable, so an existing key always stays.
    if write_new(&base.join(key::FILE), Cipher::generate().to_hex().as_bytes(), 0o600)? {
        writeln!(out, "wrote {}", base.join(key::FILE).display())?;
    }
    write_ca(&base, out)?;
    write_new(
        &base.join(".gitignore"),
        b"local.key\nca.key\ncaptures/\ncache/\nrecord-source\n",
        0o644,
    )?;
    Ok(())
}

/// Points `[sink]` of the config in `dir` at Repro It Cloud. The other sections stay as they
/// are. The API key stays in the environment, never in the file.
///
/// # Errors
/// The config cannot be read or written, or the URL is not valid.
pub fn use_cloud(dir: &Path, url: &str, out: &mut impl Write) -> Result<()> {
    let path = dir.join(DIR).join(FILE);
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("cannot read {}", path.display()))?;
    let url_toml = toml::Value::String(url.to_owned());
    let sink = format!(
        "[sink]\nkind = \"cloud\"\ncloud_url = {url_toml}\napi_key_env = \"{CLOUD_KEY_ENV}\"\n"
    );
    let lines: Vec<&str> = text.lines().collect();
    let text = match lines.iter().position(|l| l.trim() == "[sink]") {
        Some(start) => {
            let rest = &lines[start + 1..];
            let end =
                rest.iter().position(|l| l.trim_start().starts_with('[')).unwrap_or(rest.len());
            let after = rest[end..].join("\n");
            format!("{}\n{sink}\n{after}\n", lines[..start].join("\n"))
        }
        None => format!("{text}\n{sink}"),
    };
    Config::parse(&text)?;
    std::fs::write(&path, &text).with_context(|| format!("cannot write {}", path.display()))?;
    writeln!(out, "updated [sink] in {} to use Cloud", path.display())?;
    let settings = format!("{}/app/settings", url.trim_end_matches('/'));
    writeln!(out, "next: export {CLOUD_KEY_ENV}=<an org API key from {settings}>")?;
    Ok(())
}

fn write_ca(base: &Path, out: &mut impl Write) -> Result<()> {
    let cert = base.join(CA_CERT);
    let bundle = base.join(CA_BUNDLE);
    if !cert.exists() || !base.join(CA_KEY).exists() {
        let ca = Ca::generate().map_err(|err| anyhow!("cannot make the CA: {err}"))?;
        replace_file(&base.join(CA_KEY), ca.key_pem.as_bytes(), 0o600)?;
        replace_file(&cert, ca.cert_pem.as_bytes(), 0o644)?;
        writeln!(out, "wrote {}", cert.display())?;
    }
    let text = bundle_text(&std::fs::read_to_string(&cert)?)?;
    replace_file(&bundle, text.as_bytes(), 0o644)
}

/// The CA bundle that the app trusts: the CA, then the system roots when the system has them.
pub(crate) fn bundle_text(cert_pem: &str) -> Result<String> {
    let mut text = cert_pem.to_owned();
    if let Some(system) = SYSTEM_BUNDLES.iter().find(|p| Path::new(p).is_file()) {
        text.push('\n');
        text.push_str(&std::fs::read_to_string(system)?);
    }
    Ok(text)
}

/// Writes `path` only if it does not exist. Returns whether it wrote.
fn write_new(path: &Path, data: &[u8], mode: u32) -> Result<bool> {
    match write_file(path, data, mode, false) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(err) => Err(err).with_context(|| format!("cannot write {}", path.display())),
    }
}

fn write_file(path: &Path, data: &[u8], mode: u32, replace: bool) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true);
    set_mode(&mut options, mode);
    if replace {
        options.create(true).truncate(true);
    } else {
        options.create_new(true);
    }
    options.open(path)?.write_all(data)
}

/// Sets the Unix mode of a new file. A Windows file takes the access rules of its folder.
#[cfg(unix)]
fn set_mode(options: &mut OpenOptions, mode: u32) {
    options.mode(mode);
}

#[cfg(windows)]
fn set_mode(_options: &mut OpenOptions, _mode: u32) {}

fn replace_file(path: &Path, data: &[u8], mode: u32) -> Result<()> {
    write_file(path, data, mode, true).with_context(|| format!("cannot write {}", path.display()))
}
