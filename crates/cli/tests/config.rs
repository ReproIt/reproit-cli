//! `.reproit/config.toml`: what parses, what is refused, the defaults, and URL checks.

use std::net::SocketAddr;

use reproit_cli::config::{Config, SinkKind};
use reproit_cli::init::config_text;

const NOTIFY: &str = "[notify]\nslack_webhook_env = \"SLACK\"\n\
    [notify.linear]\napi_key_env = \"K\"\nteam_id = \"t\"\n\
    [notify.jira]\nurl = \"https://x.io\"\nproject = \"P\"\nemail = \"e\"\ntoken_env = \"T\"";

#[test]
fn config_table() {
    let ok: &[&str] = &[
        "",
        "[app]\ncommand = [\"node\", \"server.js\"]\nport_env = \"APP_PORT\"",
        "[proxy]\ncontrol = \"127.0.0.1:0\"\nhttp = \"[::1]:7411\"",
        "[sink]\nkind = \"s3\"\nbucket = \"b\"\nendpoint = \"http://minio:9000\"\nprefix = \"p/\"",
        "[redact]\nheaders = [\"x-secret\"]\nfields = [\"ssn\"]",
        "[record]\nupstream_timeout_secs = 3600",
        "[store]\ncache_dir = \"/var/cache/reproit\"",
        NOTIFY,
    ];
    let custom = Config::parse("[env]\nmssql = \"DB_CONN\"\n[proxy]\nmssql = \"127.0.0.1:0\"");
    let custom = custom.unwrap();
    assert_eq!(
        (custom.env.mssql.as_str(), custom.proxy.mssql.as_str()),
        ("DB_CONN", "127.0.0.1:0")
    );
    let defaults = Config::parse("").unwrap();
    assert_eq!(defaults.env.mssql, "MSSQL_URL");
    assert_eq!(defaults.proxy.mssql, "127.0.0.1:7419");
    for text in ok {
        Config::parse(text).unwrap_or_else(|err| panic!("{text:?}: {err:#}"));
    }
    let bad: &[(&str, &str)] = &[
        ("[proxy]\ncontrol = \"0.0.0.0:7410\"", "loopback address"),
        ("[proxy]\ncontrol = \"[::]:7410\"", "loopback address"),
        ("[proxy]\ncontrol = \"10.1.2.3:7410\"", "loopback address"),
        ("[app]\nunknown = 1", "unknown field"),
        ("[nope]", "unknown field"),
        ("[app]\ncommand = [\"\"]", "empty argument"),
        ("[app]\nport_env = \"1PORT\"", "environment variable name"),
        ("[env]\ndatabase = \"DB URL\"", "environment variable name"),
        ("[env]\nmssql = \"MS SQL\"", "[env] mssql"),
        ("[proxy]\nmssql = \"localhost:7419\"", "not an ip:port"),
        ("[app]\nready_timeout_ms = 0", "must be 1 to"),
        ("[app]\nrequest_timeout_ms = 600001", "must be 1 to"),
        ("[proxy]\nidle_timeout_secs = 0", "must be 1 to"),
        ("[proxy]\nidle_timeout_secs = 604801", "must be 1 to"),
        ("[record]\nupstream_timeout_secs = 3601", "must be 1 to 3600"),
        ("[proxy]\nhttp = \"localhost:7411\"", "not an ip:port"),
        ("[sink]\nkind = \"s3\"", "needs a bucket"),
        ("[sink]\nkind = \"s3\"\nbucket = \"b\"\nendpoint = \"minio\"", "http://"),
        ("[sink]\nkind = \"ftp\"", "unknown variant"),
        ("[sink]\nbucket = \"b\"", "need kind = \"s3\""),
        ("[sink]\npath = \"\"", "path is empty"),
        ("[app]\ncommand = \"node\"", "invalid type"),
        ("[notify]\nslack_webhook = \"https://hooks\"", "unknown field"),
        ("[notify]\nslack_webhook_env = \"A B\"", "environment variable name"),
        (
            "[notify.linear]\napi_key_env = \"K\"\nteam_id = \"t\"\nurl = \"http://x.io\"",
            "https://",
        ),
        ("[trace]\nservice = \"has space\"", "[trace] service"),
        ("[trace]\ninternal_hosts = [\"a,b\"]", "[trace] internal_hosts"),
        ("[notify]\ncooldown_secs = 604801", "[notify] cooldown_secs must be at most"),
        ("[record]\ncooldown_secs = 604801", "[record] cooldown_secs must be at most"),
        ("[record]\ncooldown_secs = -1", "invalid .reproit/config.toml"),
        ("[record]\nignore_paths = [\"health\"]", "[record] ignore_paths"),
        ("[record]\nignore_paths = [\"/a?b=1\"]", "[record] ignore_paths"),
        ("[record]\nignore_paths = [\"/a#b\"]", "[record] ignore_paths"),
        ("[record]\nignore_paths = [\"/a b\"]", "[record] ignore_paths"),
        ("[record]\nignore_paths = [\"a\"]", "[record] ignore_paths"),
        ("[store]\nmax_bytes = 1048575", "[store] max_bytes must be at least"),
        ("[store]\ncache_dir = \"\"", "[store] cache_dir is empty"),
    ];
    for (text, want) in bad {
        let err = format!("{:#}", Config::parse(text).expect_err(text));
        assert!(err.contains(want), "{text:?}: {err}");
    }
}

#[test]
fn defaults_and_template_agree() {
    let defaults = Config::parse("").unwrap();
    assert_eq!(defaults.app.port_env, "PORT");
    assert_eq!(defaults.app.ready_timeout_ms, 30_000);
    assert_eq!(defaults.env.database, "DATABASE_URL");
    assert_eq!(defaults.proxy.control, "127.0.0.1:7410");
    assert_eq!(defaults.proxy.idle_timeout_secs, 300);
    assert_eq!(Config::parse("[proxy]\nidle_timeout_secs = 9").unwrap().proxy.idle_timeout_secs, 9);
    assert_eq!(defaults.sink.kind, SinkKind::Local);
    assert_eq!(defaults.sink.path, ".reproit/captures");
    assert_eq!((defaults.store.max_bytes, defaults.record.cooldown_secs), (536_870_912, 60));
    let parse = |text: &str| Config::parse(text).unwrap_or_else(|err| panic!("{text}: {err:#}"));
    assert_eq!(parse("[store]\nmax_bytes = 1048576").store.max_bytes, 1 << 20);
    assert_eq!(defaults.store.cache_dir, None);
    let cache = parse("[store]\ncache_dir = \"tmp/cache\"").store.cache_dir;
    assert_eq!(cache.as_deref(), Some("tmp/cache"));
    assert_eq!(parse("[record]\ncooldown_secs = 0").record.cooldown_secs, 0);
    let paths = parse("[record]\ncooldown_secs = 5").record.ignore_paths;
    assert_eq!(paths, ["/health", "/healthz", "/ready", "/readyz", "/livez", "/metrics"]);
    assert_eq!(parse("[record]\nignore_paths = [\"/ping\"]").record.ignore_paths, ["/ping"]);
    assert_eq!(parse("[record]\nignore_paths = []").record.ignore_paths, Vec::<String>::new());
    let trace = parse("[trace]\nservice = \"gw\"\ninternal_hosts = [\"billing:8102\"]").trace;
    assert_eq!(trace.internal_hosts, ["billing:8102"]);
    parse(&format!("[record]\nignore_paths = {:?}", vec!["/a"; 64]));
    let long = format!("[record]\nignore_paths = [\"/{}\"]", "a".repeat(256));
    for bad in [long, format!("[record]\nignore_paths = {:?}", vec!["/a"; 65])] {
        let err = Config::parse(&bad).unwrap_err().to_string();
        assert!(err.contains("[record] ignore_paths"), "{err}");
    }
    // The template that init writes parses to the defaults plus its command.
    let argv = vec!["node".to_owned(), "a \"b\".js".to_owned()];
    assert_eq!(Config::parse(&config_text(&argv).unwrap()).unwrap().app.command, argv);
    // Init writes six distinct ports that were free, so two projects do not collide.
    let mut written = Config::parse(&config_text(&[]).unwrap()).unwrap();
    let p = &written.proxy;
    let ports = [&p.control, &p.http, &p.postgres, &p.redis, &p.mysql, &p.mongodb];
    let ports: std::collections::BTreeSet<u16> =
        ports.iter().map(|a| a.parse::<SocketAddr>().unwrap().port()).collect();
    assert!(ports.len() == 6 && !ports.contains(&0), "{ports:?}");
    assert!(ports.iter().all(|p| std::net::TcpListener::bind(("127.0.0.1", *p)).is_ok()));
    written.proxy = Config::parse("").unwrap().proxy;
    assert_eq!(written, defaults);
}

#[test]
fn upstream_ca_must_exist() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".reproit")).unwrap();
    std::fs::write(tmp.path().join(".reproit/config.toml"), "[proxy]\nupstream_ca = \"ca.pem\"")
        .unwrap();
    let err = format!("{:#}", Config::load(tmp.path()).unwrap_err());
    assert!(err.contains("upstream_ca"), "{err}");
    std::fs::write(tmp.path().join("ca.pem"), "").unwrap();
    let config = Config::load(tmp.path()).unwrap();
    assert_eq!(config.proxy.upstream_ca.as_deref(), Some("ca.pem"));
}

#[test]
fn notify_targets_read_secrets_from_env_and_never_echo_them() {
    let notify = Config::parse(NOTIFY).unwrap().notify;
    let env = |slack: &'static str| {
        let vars = [("SLACK", slack), ("K", "k"), ("T", "t")];
        move |n: &str| vars.iter().find(|v| v.0 == n && !v.1.is_empty()).map(|v| v.1.to_owned())
    };
    assert_eq!(notify.targets(env("https://hooks.slack.com/s")).unwrap().len(), 3);
    let err = format!("{:#}", notify.targets(env("")).err().unwrap());
    assert!(err.contains("$SLACK"), "{err}");
    let err = format!("{:#}", notify.targets(env("http://hooks.slack.com/secret")).err().unwrap());
    assert!(err.contains("https://") && !err.contains("secret"), "{err}");
}

#[test]
fn cloud_sink_config() {
    let cloud = Config::parse("[sink]\nkind = \"cloud\"").unwrap();
    assert_eq!(cloud.sink.kind, SinkKind::Cloud);
    assert_eq!(cloud.sink.cloud_url, "https://cloud.reproit.com");
    assert_eq!(cloud.sink.api_key_env, "REPROIT_API_KEY");
    let local =
        "[sink]\nkind = \"cloud\"\ncloud_url = \"http://127.0.0.1:8080\"\napi_key_env = \"K\"";
    assert_eq!(Config::parse(local).unwrap().sink.cloud_url, "http://127.0.0.1:8080");
    for (text, want) in [
        ("[sink]\nkind = \"cloud\"\nbucket = \"b\"", "need kind = \"s3\""),
        ("[sink]\ncloud_url = \"http://cloud.example\"", "cloud_url must start with https://"),
        ("[sink]\napi_key_env = \"A-B\"", "not an environment variable name"),
    ] {
        let err = format!("{:#}", Config::parse(text).unwrap_err());
        assert!(err.contains(want), "{text:?}: {err}");
    }
}

fn tail(text: &str) -> anyhow::Result<(u64, u64)> {
    Config::parse(text).map(|c| (c.trace.tail_capture_secs, c.trace.tail_buffer_mb))
}

#[test]
fn tail_capture_defaults_off_and_rejects_values_out_of_range() {
    assert_eq!(tail("").unwrap(), (0, 32));
    assert_eq!(tail("[trace]\ntail_capture_secs = 300").unwrap(), (300, 32));
    assert_eq!(tail("[trace]\ntail_buffer_mb = 1024").unwrap(), (0, 1024));
    for bad in [
        "[trace]\ntail_capture_secs = 301",
        "[trace]\ntail_buffer_mb = 0",
        "[trace]\ntail_buffer_mb = 1025",
    ] {
        assert!(tail(bad).is_err(), "{bad}");
    }
}

/// Userinfo in front of a loopback name must not pass as loopback, in any channel.
#[test]
fn notice_urls_with_userinfo_are_refused_on_every_channel() {
    let bad = [
        "http://localhost:18306@10.0.0.1:18306/hook",
        "http://user@localhost/hook",
        "http://user:pw@127.0.0.1/hook",
        "http://127.0.0.1@10.0.0.1/hook",
        "https://user:pw@hooks.slack.com/s",
        "http://10.0.0.1/hook",
        "http://localhost.evil.example/hook",
        "not a url",
    ];
    let slack = Config::parse("[notify]\nslack_webhook_env = \"S\"").unwrap().notify;
    for url in bad {
        let env = |_: &str| Some(url.to_owned());
        assert!(slack.targets(env).is_err(), "slack accepted {url}");
        let linear =
            format!("[notify.linear]\napi_key_env = \"K\"\nteam_id = \"t\"\nurl = {url:?}");
        let jira = format!(
            "[notify.jira]\nurl = {url:?}\nproject = \"P\"\nemail = \"e\"\ntoken_env = \"T\""
        );
        let cloud = format!("[sink]\nkind = \"cloud\"\ncloud_url = {url:?}");
        for text in [linear, jira, cloud] {
            assert!(Config::parse(&text).is_err(), "accepted {url} in {text}");
        }
    }
    let good = |_: &str| Some("http://localhost:18306/hook".to_owned());
    assert_eq!(slack.targets(good).unwrap().len(), 1);
}
