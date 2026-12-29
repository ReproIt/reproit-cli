//! The real binary in a temp project: `init`, `list`, `check`, errors, and the MCP server.

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Output;

use reproit_cli::project::Project;
use reproit_engine::RecordStats;
use reproit_record::{Capture, Protocol};
use serde_json::{Value, json};

mod common;

fn reproit(dir: &Path, args: &[&str]) -> Output {
    common::reproit(dir, &[], args)
}

fn json_of(dir: &Path, args: &[&str]) -> Value {
    serde_json::from_slice(&reproit(dir, args).stdout).unwrap()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The Unix mode bits. Windows has no such bits, so the mode checks run on Unix only.
#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn init_then_empty_list_and_check() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let out = reproit(dir, &["init", "--", "node", "server.js"]);
    assert!(out.status.success(), "{out:?}");
    let base = dir.join(".reproit");
    let config = std::fs::read_to_string(base.join("config.toml")).unwrap();
    assert!(config.contains(r#"command = ["node", "server.js"]"#), "{config}");
    let key = std::fs::read_to_string(base.join("local.key")).unwrap();
    assert_eq!(key.trim().len(), 64);
    #[cfg(unix)]
    assert_eq!(mode(&base.join("local.key")), 0o600);
    #[cfg(unix)]
    assert_eq!(mode(&base.join("ca.key")), 0o600);
    let cert = std::fs::read_to_string(base.join("ca.pem")).unwrap();
    let bundle = std::fs::read_to_string(base.join("ca-bundle.pem")).unwrap();
    assert!(cert.contains("BEGIN CERTIFICATE") && bundle.starts_with(&cert));
    let ignore = std::fs::read_to_string(base.join(".gitignore")).unwrap();
    for line in ["local.key", "ca.key", "captures/"] {
        assert!(ignore.lines().any(|l| l == line), "{ignore}");
    }
    // Kept checks are committed, so no rule may cover checks/.
    assert!(!ignore.lines().any(|l| ["*", "/", "checks/", "checks"].contains(&l)), "{ignore}");

    // A second init keeps the config and the key. --force replaces only the config.
    std::fs::write(base.join("config.toml"), "[app]\ncommand = [\"x\"]\n").unwrap();
    assert!(reproit(dir, &["init"]).status.success());
    assert!(std::fs::read_to_string(base.join("config.toml")).unwrap().contains("\"x\""));
    assert!(reproit(dir, &["init", "--force"]).status.success());
    assert!(std::fs::read_to_string(base.join("config.toml")).unwrap().contains("[sink]"));
    assert_eq!(std::fs::read_to_string(base.join("local.key")).unwrap(), key);

    // The commands find the project from a subfolder.
    let sub = dir.join("src");
    std::fs::create_dir(&sub).unwrap();
    let out = reproit(&sub, &["list"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(stdout(&out).trim(), "no captures");
    assert_eq!(json_of(&sub, &["list", "--json"]), empty_list());

    let out = reproit(&sub, &["check"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let want = r#"no checks found. Run "reproit keep <id>" and commit .reproit/checks."#;
    assert_eq!(stdout(&out).trim(), want);
    assert_eq!(json_of(&sub, &["check", "--json"]), json!({"result": "pass", "checks": []}));

    // --cloud points [sink] at Cloud, keeps the other sections, and gives the next step.
    let out = reproit(dir, &["init", "--cloud", "http://127.0.0.1:9"]);
    assert!(stdout(&out).contains("next: export REPROIT_API_KEY="), "{out:?}");
    let config = std::fs::read_to_string(base.join("config.toml")).unwrap();
    let config = reproit_cli::config::Config::parse(&config).unwrap();
    assert_eq!(config.sink.kind, reproit_cli::config::SinkKind::Cloud);
    assert_eq!(config.sink.cloud_url, "http://127.0.0.1:9");
    assert_eq!(config.app.port_env, "PORT");
    assert_eq!(reproit(dir, &["init", "--cloud", "http://example.com"]).status.code(), Some(2));

    // A kept check goes, but Cloud cannot be reached: the capture stays there, so remove says so.
    let id = "f-1797166492921-18bb0d50";
    std::fs::create_dir_all(base.join("checks")).unwrap();
    std::fs::write(base.join(format!("checks/{id}.cap")), "x").unwrap();
    let out = common::reproit(dir, &[("REPROIT_API_KEY", "k")], &["remove", id]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(stdout(&out).contains(&format!("cannot remove {id} from the sink")), "{out:?}");
    assert!(!base.join(format!("checks/{id}.cap")).exists());
}

/// A checkout or an image has `ca.pem` but not the git-ignored `ca.key`. The run then makes its
/// own CA, so that HTTPS interception stays on. It gives the app the bundle, says so, and
/// removes the bundle when it ends.
#[cfg(unix)]
#[test]
fn proxy_without_ca_key_uses_a_ca_of_its_own() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    assert!(reproit(dir, &["init", "--", "true"]).status.success());
    let base = dir.join(".reproit");
    std::fs::remove_file(base.join("ca.key")).unwrap();
    let app = r#"echo "$SSL_CERT_FILE" > seen.txt; head -n 2 "$NODE_EXTRA_CA_CERTS" >> seen.txt"#;
    let out = reproit(dir, &["proxy", "--", "sh", "-c", app]);
    assert!(out.status.success(), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(".reproit/ca.key is missing"), "{stderr}");
    let seen = std::fs::read_to_string(dir.join("seen.txt")).unwrap();
    let mut lines = seen.lines();
    let bundle = Path::new(lines.next().unwrap());
    assert!(bundle.parent().unwrap().ends_with(".reproit/cache"), "{seen}");
    assert_eq!(lines.next(), Some("-----BEGIN CERTIFICATE-----"), "{seen}");
    let committed = std::fs::read_to_string(base.join("ca.pem")).unwrap();
    assert!(!committed.contains(lines.next().unwrap()), "a new CA, not the committed one");
    assert!(!bundle.exists(), "the bundle is removed when the run ends");
}

/// On a read-only root filesystem, `[store] cache_dir` takes the temporary CA bundle and the
/// record ID, which otherwise go under `.reproit`.
/// Root ignores permissions, so there the test only proves where the files go.
#[cfg(unix)]
#[test]
fn proxy_on_a_read_only_project_writes_to_cache_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let writable = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    assert!(reproit(dir, &["init", "--", "true"]).status.success());
    let base = dir.join(".reproit");
    std::fs::remove_file(base.join("ca.key")).unwrap();
    let config = std::fs::read_to_string(base.join("config.toml")).unwrap();
    let chmod = |mode| std::fs::set_permissions(&base, std::fs::Permissions::from_mode(mode));
    chmod(0o555).unwrap();
    let enforced = std::fs::write(base.join("probe"), "").is_err();
    let without = reproit(dir, &["proxy", "--", "true"]);
    chmod(0o755).unwrap();
    let cache = writable.path().join("cache");
    let with_cache = format!("{config}\n[store]\ncache_dir = {cache:?}\n");
    std::fs::write(base.join("config.toml"), with_cache).unwrap();
    chmod(0o555).unwrap();
    let out = reproit(dir, &["proxy", "--", "sh", "-c", r#"echo "$SSL_CERT_FILE" > seen.txt"#]);
    chmod(0o755).unwrap();
    if enforced {
        let stderr = String::from_utf8_lossy(&without.stderr);
        assert!(!without.status.success(), "{without:?}");
        assert!(stderr.contains("ca-bundle-"), "{stderr}");
        assert!(stderr.contains("set `[store] cache_dir` to a writable folder"), "{stderr}");
    }
    assert!(out.status.success(), "{out:?}");
    let seen = std::fs::read_to_string(dir.join("seen.txt")).unwrap();
    assert_eq!(Path::new(seen.trim()).parent(), Some(cache.as_path()), "{seen}");
    assert!(cache.join("record-source").is_file());
}

/// `reproit proxy` with no `-- <argv>` runs `[app] command` from the project root.
#[cfg(unix)]
#[test]
fn proxy_without_argv_runs_the_app_command() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let app = r#"echo "$REPROIT_MODE" > ran.txt"#;
    assert!(reproit(dir, &["init", "--", "sh", "-c", app]).status.success());
    std::fs::create_dir(dir.join("sub")).unwrap();
    let out = reproit(&dir.join("sub"), &["proxy"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(std::fs::read_to_string(dir.join("ran.txt")).unwrap(), "record\n");
}

#[test]
fn errors_exit_two() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    // No project at all.
    let out = reproit(dir, &["list"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("reproit init"));
    // A project with no key names both key sources.
    assert!(reproit(dir, &["init"]).status.success());
    std::fs::remove_file(dir.join(".reproit/local.key")).unwrap();
    let out = reproit(dir, &["check", "--json"]);
    assert_eq!(out.status.code(), Some(2));
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    let message = json["message"].as_str().unwrap();
    assert!(message.contains("REPROIT_KEY") && message.contains("local.key"), "{message}");
    // A bad ID and a missing capture.
    assert!(reproit(dir, &["init"]).status.success());
    assert_eq!(reproit(dir, &["keep", "nope"]).status.code(), Some(2));
    let out = reproit(dir, &["f-1797166492921-18bb0d50", "--json"]);
    assert_eq!(out.status.code(), Some(2));
    let json = serde_json::from_slice::<Value>(&out.stdout).unwrap();
    assert_eq!(json["result"], "error");
    // The error names the ID that was typed, not the sink file.
    let message = json["message"].as_str().unwrap();
    assert!(message.contains("no capture f-1797166492921-18bb0d50 ") && !message.contains(".cap"));
    assert_eq!(reproit(dir, &["frobnicate"]).status.code(), Some(2));
}

#[test]
fn mcp_initialize_list_and_call() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    assert!(reproit(dir, &["init"]).status.success());
    let system = "[[service]]\nname = \"a\"\npath = \".\"\n";
    std::fs::write(dir.join(".reproit/system.toml"), system).unwrap();
    let requests = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
               "params": {"protocolVersion": "2025-03-26", "capabilities": {}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
               "params": {"name": "list", "arguments": {"kept": true}}}),
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call",
               "params": {"name": "check", "arguments": {}}}),
        json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call",
               "params": {"name": "replay", "arguments": {"id": "bad"}}}),
        json!({"jsonrpc": "2.0", "id": 6, "method": "ping"}),
        json!({"jsonrpc": "2.0", "id": 8, "method": "tools/call", "params": {"name": "trace",
               "arguments": {"trace_id": "t1", "services": ["a"]}}}),
        json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": {"name": "create",
               "arguments": {"spec": {"request": {"method": "GET", "path": "/x"},
                                      "calls": {"pg:select:nothex": {"rows": []}}}}}}),
        json!({"jsonrpc": "2.0", "id": 7, "method": "nope"}),
    ];
    // The last line is not JSON at all and gets a parse error.
    let lines: Vec<String> =
        requests.iter().map(Value::to_string).chain(["not json".into()]).collect();
    let out = common::mcp(dir, &[], &lines);
    let replies: Vec<Value> = out.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    // One reply per request with an id, plus the parse error. The notification gets none.
    assert_eq!(replies.len(), 10, "{replies:#?}");
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(replies[0]["result"]["serverInfo"]["name"], "reproit");
    let tools = replies[1]["result"]["tools"].as_array().unwrap();
    let names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["list", "show", "replay", "keep", "check", "trace", "create"]);
    let text = |reply: &Value| -> Value {
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    };
    assert_eq!(replies[2]["id"], 3);
    assert_eq!(text(&replies[2]), empty_list());
    assert_eq!(replies[2]["result"]["isError"], false);
    assert_eq!(text(&replies[3])["result"], "pass");
    assert_eq!(replies[4]["result"]["isError"], true);
    assert_eq!(text(&replies[4])["result"], "error");
    assert_eq!(replies[5]["result"], json!({}));
    // trace finds no capture of t1 in service a, and create refuses a bad call key.
    for (reply, want) in
        [(&replies[6], "no capture has trace t1"), (&replies[7], "pg:select:nothex")]
    {
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        let message = text(reply)["message"].as_str().unwrap().to_owned();
        assert!(message.contains(want), "{message}");
    }
    assert_eq!(replies[8]["error"]["code"], -32601);
    assert_eq!(replies[9]["error"]["code"], -32700);
}

fn empty_list() -> Value {
    json!({"bugs": [], "traces": [], "unreadable": [], "warnings": [], "dropped_ambiguous": 0,
           "ambiguous_by_protocol": {}})
}

fn capture(second: u64) -> Capture {
    common::failed_capture(1_797_166_490_000 + second * 1000, None)
}

#[tokio::test]
async fn list_scopes_alias_and_ambiguity_warning() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    assert!(reproit(dir, &["init"]).status.success());
    let project = Project::at(dir.to_path_buf()).unwrap();
    let [old, new, check] = [2, 3, 1].map(capture);
    project.store.save(&old).await.unwrap();
    project.store.save(&new).await.unwrap();
    project.write_check(&new).unwrap();
    project.write_check(&check).unwrap();
    for (host, protocol, n) in [("h1", Protocol::Redis, 2), ("h2", Protocol::Postgres, 1)] {
        let mut stats = RecordStats { dropped_ambiguous: n, ..RecordStats::default() };
        stats.ambiguous_by_protocol.insert(protocol, n + 1);
        project.store.save_stats(host, &stats).await.unwrap();
    }
    let rows = |args: &[&str]| -> Vec<(String, bool)> {
        let row = |r: &Value| (r["id"].as_str().unwrap().to_owned(), r["kept"].as_bool().unwrap());
        json_of(dir, args)["bugs"].as_array().unwrap().iter().map(row).collect()
    };
    let [o, n, c] = [&old, &new, &check].map(|c| c.id.to_string());
    assert_eq!(rows(&["list", "--json"]), [(n.clone(), true), (o.clone(), false)]);
    assert_eq!(rows(&["list", "--kept", "--json"]), [(n.clone(), true), (c.clone(), true)]);
    assert_eq!(rows(&["bugs", "--all", "--json"]), [(n, true), (o, false), (c, true)]);
    let warning = "WARNING: 3 failed requests were dropped: untagged concurrent postgres and redis \
        traffic made them ambiguous. Use instrumentPg(pg) or \
        instrumentRedis(Redis) in Node, PgConnection, Psycopg2Connection, or instrument_redis() \
        in Python, reproit::tag_sql or hold_sql in Rust, ReproitCommandInterceptor (EF Core), \
        ReproitHandler (HttpClient), or Reproit.TagSql in .NET, reproit.Open or \
        reproit.TagSQL in Go, ReproitDataSource in Java. For StackExchange.Redis \
        use AddReproitLease. See docs/sdks.md#attribution.";
    let json = json_of(dir, &["list", "--json"]);
    assert_eq!(json["warnings"], json!([warning]));
    let sdks = include_str!("../../../docs/sdks.md");
    assert!(sdks.contains("\n## Attribution\n"), "the warning names a docs/sdks.md section");
    assert_eq!(json["ambiguous_by_protocol"], json!({"postgres": 2, "redis": 3}));
    assert_eq!(json["dropped_ambiguous"], 3);
    assert_eq!(stdout(&reproit(dir, &["list"])).lines().next(), Some(warning));
    assert_eq!(reproit(dir, &["list", "--kept", "--all"]).status.code(), Some(2));
    let help = stdout(&reproit(dir, &["--help"]));
    assert!(help.contains("list") && !help.contains("bugs"), "{help}");
}

#[tokio::test]
async fn rename_names_a_kept_check_by_id_only() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    assert!(reproit(dir, &["init"]).status.success());
    let project = Project::at(dir.to_path_buf()).unwrap();
    let (kept, loose) = (capture(1), capture(2));
    project.write_check(&kept).unwrap();
    project.store.save(&loose).await.unwrap();
    let id = kept.id.to_string();
    let out = stdout(&reproit(dir, &["rename", &id, "  no coupon  "]));
    assert_eq!(out.trim(), format!("renamed no coupon ({id})"));
    let list = stdout(&reproit(dir, &["list", "--kept"]));
    assert!(list.starts_with(&format!("[bug] no coupon ({id})  kept")), "{list}");
    assert_eq!(project.load_check(&kept.id).unwrap().name.as_deref(), Some("no coupon"));
    // Names are never keys, and only kept checks take one without Cloud.
    assert_eq!(reproit(dir, &["rename", "no coupon", "x"]).status.code(), Some(2));
    assert_eq!(reproit(dir, &["rename", &loose.id.to_string(), "x"]).status.code(), Some(2));
    assert_eq!(reproit(dir, &["rename", &id, &"x".repeat(81)]).status.code(), Some(2));
    assert_eq!(stdout(&reproit(dir, &["rename", &id, ""])).trim(), format!("unnamed {id}"));
    assert_eq!(project.load_check(&kept.id).unwrap().name, None);
}

/// The MCP tools take answers as an object of call key to answer, or as `{key, answer}` items.
/// A bad answer is refused with the key before any replay starts.
#[test]
fn mcp_answers_take_inline_objects_and_name_bad_keys() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    assert!(reproit(dir, &["init"]).status.success());
    let id = "f-1797166492921-18bb0d50";
    let bad_shape = json!([{"key": "pg:query:abc123abc123", "answer": {"rows": []}}]);
    let cases = [
        (json!({"redis:get:0b1c2d3e4f5a": {"nope": 1}}), "redis:get:0b1c2d3e4f5a"),
        (bad_shape, "pg:query:abc123abc123"),
        (json!([{"key": "pg:query:abc123abc123"}]), "exactly one of file and answer"),
        (json!({"nokey": 1}), "not a call key"),
    ];
    let requests: Vec<String> = cases
        .iter()
        .enumerate()
        .map(|(n, (answers, _))| {
            json!({"jsonrpc": "2.0", "id": n, "method": "tools/call", "params":
                   {"name": "keep", "arguments": {"id": id, "answers": answers}}})
            .to_string()
        })
        .collect();
    let out = common::mcp(dir, &[], &requests);
    for (line, (_, want)) in out.lines().zip(&cases) {
        let reply: Value = serde_json::from_str(line).unwrap();
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains(want), "{want}: {text}");
    }
}
