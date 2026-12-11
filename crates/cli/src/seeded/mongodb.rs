//! The MongoDB seed part of seeded replay (decision 228): one node of a replica
//! set, as a hosted MongoDB is, so transactions run. The app reaches it only
//! through the replay channel. Each run starts from the schema that `[seeded] migrate` made.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use reproit_engine::bridge::Store;
use reproit_engine::seed::mongodb::{Documents, Found};
use reproit_engine::serve::SeededCall;
use reproit_record::{Capture, config};
use tempfile::TempDir;

use super::reach::{Daemon, Route};
use super::shared::{self, Lease, POOL};
use super::{Address, Local, READY_TIMEOUT, argv, output};
use crate::app;
use crate::error::CliError;

/// The `[seeded] mongodb` directory of this machine (decision 186).
pub const ENV_MONGODB_BIN: &str = "REPROIT_SEEDED_MONGODB_BIN";
/// MongoDB 8 refuses to start on Linux 6.19 to 7.0.13 (SERVER-121912), such
/// as the Docker Desktop VM of macOS, where MongoDB 7 runs.
const IMAGES: [&str; 2] = ["docker.io/library/mongo:8", "docker.io/library/mongo:7"];
/// The endpoints where the first image refused to start for its kernel: the
/// rest of the process starts the next image there at once (decision 350).
static REFUSED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
/// No diagnostics, little cache, `sleep` (decision 253), no slow query log (decision 349).
const FAST: &str = "--setParameter diagnosticDataCollectionEnabled=false --wiredTigerCacheSizeGB \
                    0.25 --setParameter enableTestCommands=1 --slowms 2147483647";
/// Runs the `mongosh` script on stdin. `$0` is `mongosh` and `$1` the URL.
const RUN_SCRIPT: &str = "f=$(mktemp) && cat > \"$f\" && \"$0\" --quiet --norc \"$1\" \
                          --file \"$f\"; s=$?; rm -f \"${f:?}\"; exit $s";
const OPTIONS: &str = "directConnection=true&serverSelectionTimeoutMS=5000";
/// Drops the app's databases, then makes the kept collections and indexes.
const RESET: &str = r#"const schema = EJSON.parse(SCHEMA, { relaxed: false });
const own = ["admin", "config", "local"];
for (const { name } of db.adminCommand({ listDatabases: 1, nameOnly: true }).databases) {
  if (!own.includes(name)) db.getSiblingDB(name).dropDatabase();
}
for (const { database, name, options, indexes } of schema) {
  const target = db.getSiblingDB(database);
  target.createCollection(name, options);
  if (indexes.length > 0) target.runCommand({ createIndexes: name, indexes });
}
"#;
/// Prints the collections and indexes of every database of the app.
const SCHEMA: &str = r#"const own = ["admin", "config", "local"];
const schema = [];
for (const { name: database } of db.adminCommand({ listDatabases: 1, nameOnly: true }).databases) {
  if (own.includes(database)) continue;
  const target = db.getSiblingDB(database);
  for (const { name, type, options } of target.getCollectionInfos()) {
    if (name.startsWith("system.")) continue;
    const all = type === "collection" ? target.getCollection(name).getIndexes() : [];
    schema.push({ database, name, options, indexes: all.filter((index) => index.name !== "_id_") });
  }
}
print(EJSON.stringify(schema, { relaxed: false }));
"#;
/// Prints unique index fields by namespace. A partial or sparse index skips documents: no key.
const UNIQUE: &str = r#"const plain = (i) => i.unique && !i.sparse && !i.partialFilterExpression
  && Object.values(i.key).every((v) => typeof v === "number");
const dbs = db.adminCommand({ listDatabases: 1, nameOnly: true }).databases.map((d) => d.name);
print(JSON.stringify(dbs.flatMap((d) => db.getSiblingDB(d).getCollectionInfos({ type: "collection" })
  .flatMap(({ name }) => db.getSiblingDB(d).getCollection(name).getIndexes().filter(plain)
  .map((i) => [[d, name], Object.keys(i.key)])))));
"#;

/// The temporary MongoDB and the documents to seed. Dropping it stops it.
pub struct Mongo {
    address: Address,
    /// A command that runs a `mongosh` script from stdin against the server.
    pub(super) shell: Vec<OsString>,
    /// Containers: the tool and the container name.
    container: Option<(String, String)>,
    process: Option<Child>,
    documents: Documents,
    /// The collections and indexes after `[seeded] migrate`, as Extended JSON.
    schema: String,
    /// The slot of a shared server (decision 349), or `None` for the run's own.
    lease: Option<Lease>,
    _dir: tempfile::TempDir,
}

impl Mongo {
    /// Containers when `containers` allows them and Docker or Podman runs,
    /// else the `[seeded] mongodb` binaries.
    pub fn start(
        capture: &Capture,
        file: &config::Seeded,
        machine: Option<OsString>,
        containers: bool,
    ) -> Result<Mongo, CliError> {
        let bin = machine.map(PathBuf::from);
        if let Some(path) = bin.as_ref().filter(|p| !p.is_absolute() || !p.is_dir()) {
            let reason = format!("{ENV_MONGODB_BIN} must be the absolute path of a directory");
            let shown = path.display();
            return Err(CliError::Usage(format!("{reason}, not \"{shown}\"")));
        }
        let bin = bin.or_else(|| file.mongodb.clone());
        let daemon = super::reach::container_tool(containers);
        let mut mongo = match (&daemon, bin) {
            (Ok(daemon), _) => first_ready(daemon, true)?,
            (Err(_), Some(bin)) => local(&bin, super::reach::temp_dir()?)?,
            (Err(silent), None) => {
                return Err(CliError::Replay(format!(
                    "seeded replay of MongoDB needs Docker or Podman, or a local mongod and \
                 mongosh: set {ENV_MONGODB_BIN} on this machine, or [seeded] mongodb in \
                 reproit.toml, to the directory that holds both{silent}"
                )));
            }
        };
        mongo.documents = Documents::of(capture);
        let endpoint = daemon.as_ref().map_or("local binaries", |d| &d.endpoint);
        super::reach::reach("MongoDB", &mongo.address, endpoint)?;
        Ok(mongo)
    }

    /// Keeps the collections and indexes that `[seeded] migrate` made, and resets to them.
    pub fn keep_schema(&mut self) -> Result<(), CliError> {
        self.script(SCHEMA)?.trim().clone_into(&mut self.schema);
        self.reset()
    }

    /// Empty databases with the kept schema: at the start, after migrate, before later runs.
    pub fn reset(&self) -> Result<(), CliError> {
        let schema = Some(self.schema.as_str()).filter(|kept| !kept.is_empty());
        let literal = serde_json::json!(schema.unwrap_or("[]")).to_string();
        let script = RESET.replacen("SCHEMA", &literal, 1);
        self.script(&script).map(drop)
    }

    /// After the app's startup: the recorded documents.
    pub fn seed(&self) -> Result<(), CliError> {
        let script = (self.documents.count() > 0).then(|| self.documents.script());
        script.map_or(Ok(()), |script| self.script(&script).map(drop))
    }

    pub fn alive(&self) -> Result<(), CliError> {
        let reply = self.script("print(db.adminCommand({ ping: 1 }).ok);")?;
        match reply.trim() {
            "1" => Ok(()),
            other => Err(CliError::Replay(format!("MongoDB: ping gave {other}"))),
        }
    }

    /// With the unique indexes of the server after the run (decision 293).
    pub fn incomplete(&self, live: &[SeededCall], rows: usize) -> Result<Found, CliError> {
        let unique = serde_json::from_str(self.script(UNIQUE)?.trim());
        let unique = unique.map_err(|e| CliError::Replay(format!("MongoDB indexes: {e}")))?;
        let documents = self.documents.clone().indexed(unique);
        Ok(documents.incomplete(live, rows))
    }

    /// Where the CLI forwards the app's MongoDB streams.
    pub fn address(&self) -> &Address {
        &self.address
    }

    pub(super) fn script(&self, script: &str) -> Result<String, CliError> {
        let mut command = Command::new(&self.shell[0]);
        output(command.args(&self.shell[1..]), script, "mongosh")
    }

    /// Waits until member `port` is the primary of its replica set, which the first check starts.
    fn wait_ready(&mut self, port: u16) -> Result<(), CliError> {
        let ready = format!(
            "try {{ rs.status(); }} catch (error) {{ rs.initiate({{ _id: \"rs\", members: \
             [{{ _id: 0, host: \"127.0.0.1:{port}\" }}] }}); }}\n\
             print(db.hello().isWritablePrimary ? \"ready\" : \"waiting\");\n"
        );
        let started = Instant::now();
        while started.elapsed() <= READY_TIMEOUT {
            let out = self.script(&ready);
            if out.is_ok_and(|out| out.trim().ends_with("ready")) {
                return Ok(());
            }
            if let Some(cause) = self.ended() {
                let reason = format!("mongod ended before it was ready: {cause}");
                return Err(CliError::Replay(reason));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let reason = format!("the seeded MongoDB did not start within {READY_TIMEOUT:?}");
        Err(CliError::Replay(reason))
    }

    /// The exit status of a local `mongod` that ended, or the fatal log line of a container.
    fn ended(&mut self) -> Option<String> {
        if let Some(Ok(Some(status))) = self.process.as_mut().map(Child::try_wait) {
            return Some(status.to_string());
        }
        let (tool, name) = self.container.as_ref()?;
        let state = ["inspect", "--format", "{{.State.Running}}", name.as_str()];
        let running = output(Command::new(tool).args(state), "", "inspect").ok();
        running.filter(|running| running.trim() == "false")?;
        let logs = Command::new(tool).args(["logs", name]).output().ok()?;
        let text = String::from_utf8_lossy(&logs.stdout) + String::from_utf8_lossy(&logs.stderr);
        let killed = || super::reach::killed(tool, name);
        Some(
            fatal(&text)
                .or_else(killed)
                .unwrap_or_else(|| "the container stopped".to_owned()),
        )
    }
}

/// The message of the first fatal line of a `mongod` log.
fn fatal(log: &str) -> Option<String> {
    let parsed = |line: &str| serde_json::from_str::<serde_json::Value>(line).ok();
    let mut fatal = log.lines().filter_map(parsed).filter(|l| l["s"] == "F");
    fatal.find_map(|line| line["msg"].as_str().map(str::to_owned))
}

/// The first image whose server becomes ready. A server that ends before it
/// is ready gives way to the next image: at most one start per image.
fn first_ready(daemon: &Daemon, share: bool) -> Result<Mongo, CliError> {
    let mut ended = Vec::new();
    let refused = REFUSED
        .lock()
        .is_ok_and(|all| all.contains(&daemon.endpoint));
    for image in IMAGES.into_iter().skip(usize::from(refused)) {
        let mut mongo = container(daemon, image, super::reach::temp_dir()?, share)?;
        // A shared server holds no database of an ended run.
        match mongo.wait_ready(27017).and_then(|()| mongo.reset()) {
            Ok(()) if daemon.route == Route::Mount => return Ok(mongo),
            // A server that ended has no published port, so read it once ready.
            Ok(()) => {
                let name = mongo
                    .container
                    .as_ref()
                    .map_or("", |(_, name)| name.as_str());
                mongo.address = daemon.address(name, Store::Mongodb)?;
                return Ok(mongo);
            }
            Err(error) if mongo.ended().is_some() => {
                if image == IMAGES[0] && error.to_string().contains("known incompatibility") {
                    REFUSED
                        .lock()
                        .map(|mut all| all.push(daemon.endpoint.clone()))
                        .ok();
                }
                ended.push(format!("{image}: {error}"));
            }
            Err(error) => return Err(error),
        }
    }
    let reason = format!("no seeded MongoDB image started: {}", ended.join("; "));
    Err(CliError::Replay(reason))
}

impl Drop for Mongo {
    fn drop(&mut self) {
        // A shared server stays, with no database of this run.
        if let Some(_lease) = self.lease.take() {
            self.schema.clear();
            let _ = self.reset();
        } else if let Some((tool, name)) = &self.container {
            // `-v`: the volumes that the image declares outlive the container.
            let rm = ["rm", "-f", "-v", name];
            let _ = output(Command::new(tool).args(rm), "", "stop");
        }
        if let Some(mut child) = self.process.take() {
            let _ = (child.kill(), child.wait());
        }
    }
}

/// MongoDB in a container: a leased shared one when `share` (decision 349),
/// else its own. On a socket in a mounted folder (`Mount`), else on its port.
fn container(daemon: &Daemon, image: &str, dir: TempDir, share: bool) -> Result<Mongo, CliError> {
    let (tool, mounted) = (daemon.tool, daemon.route == Route::Mount);
    let bind = if mounted {
        "--bind_ip 127.0.0.1 --unixSocketPrefix /sock"
    } else {
        "--bind_ip_all"
    };
    let args =
        format!("{image} mongod --replSet rs --port 27017 {FAST} {bind} --filePermissions 0777");
    let args: Vec<&str> = args.split(' ').collect();
    let launch = |name: &str, sockets: &Path, labels: Vec<String>, args: &[String]| {
        let open = std::fs::create_dir_all(sockets).and_then(|()| super::reach::open(sockets));
        open.map_err(|e| CliError::io("seeded socket directory", &e))?;
        let mut run = Command::new(tool);
        // No `--rm`, so the log of a server that ended stays readable. Drop removes it.
        run.args(["run", "-d", "--name", name]).args(labels);
        // The data folder in memory, at most 2 GiB: no seeded document reaches the disk.
        run.args(["--tmpfs", "/data/db:mode=1777,size=2g"]);
        daemon.reachable(&mut run, Store::Mongodb, sockets, "/sock");
        output(run.args(args), "", &format!("{tool} run {image}")).map(drop)
    };
    let kind = format!("{:?} {args:?}", daemon.route);
    let own = format!("reproit-seeded-{}-mongodb", app::random_token());
    let at = (own, dir.path(), "mongodb");
    let placed = shared::place(daemon, (share, &kind, (POOL, 1)), at, &args, &launch)?;
    let (name, sockets, lease) = placed;
    let url = format!("mongodb://127.0.0.1:27017/?{OPTIONS}");
    let mut shell = argv(&shared::exec(tool, &name));
    shell.extend(argv(&["sh", "-c", RUN_SCRIPT, "mongosh", &url]));
    // Built first, so an error below still removes the container.
    let mongo = Mongo {
        address: Address::Unix(sockets.join("mongodb-27017.sock")),
        shell,
        container: Some((tool.to_owned(), name.clone())),
        process: None,
        documents: Documents::default(),
        schema: String::new(),
        lease,
        _dir: dir,
    };
    if mongo.lease.is_none() {
        let (labels, args) = (super::reach::labels(), shared::strings(&args));
        launch(&name, &sockets, labels, &args)?;
    }
    Ok(mongo)
}

/// A ready `mongod` from the `[seeded] mongodb` directory, on a Unix socket and
/// a loopback port, which the replica set needs to name its member.
fn local(bin: &Path, dir: tempfile::TempDir) -> Result<Mongo, CliError> {
    let absent = |program: &&str| !bin.join(program).is_file();
    if let Some(program) = ["mongod", "mongosh"].into_iter().find(absent) {
        let reason = format!("[seeded] mongodb has no {program} in {}", bin.display());
        return Err(CliError::Replay(reason));
    }
    let path = dir.path().to_owned();
    let data = path.join("db");
    std::fs::create_dir(&data).map_err(|e| CliError::io("seeded MongoDB directory", &e))?;
    let listener = std::net::TcpListener::bind("127.0.0.1:0");
    let port = listener.and_then(|l| l.local_addr()).map(|a| a.port());
    let port = port.map_err(|e| CliError::io("a free port for mongod", &e))?;
    let log = super::stores::log_file(&path, "mongod.log")?;
    let mut mongod = Command::new(bin.join("mongod"));
    mongod.arg("--dbpath").arg(&data);
    mongod.arg("--unixSocketPrefix").arg(&path);
    let args = format!("--replSet rs --bind_ip 127.0.0.1 --port {port} {FAST}");
    mongod.args(args.split(' ')).stdout(log);
    let process = mongod.stderr(Stdio::null()).spawn();
    let process = process.map_err(|e| CliError::Replay(format!("mongod: {e}")))?;
    let socket = path.join(format!("mongodb-{port}.sock"));
    let mut mongo = Mongo {
        address: Address::Unix(socket.clone()),
        shell: argv(&["sh", "-c", RUN_SCRIPT]),
        container: None,
        process: Some(process),
        documents: Documents::default(),
        schema: String::new(),
        lease: None,
        _dir: dir,
    };
    let mongosh = [
        bin.join("mongosh").into_os_string(),
        url(&Local::Unix(socket)).into(),
    ];
    mongo.shell.extend(mongosh);
    mongo.wait_ready(port).map(|()| mongo)
}

/// The URL of a server at `at`, also `MONGODB_URL` for `[seeded] migrate`.
pub(super) fn url(at: &Local) -> String {
    let host = match at {
        Local::Unix(socket) => encoded(socket),
        Local::Tcp(address) => address.clone(),
    };
    format!("mongodb://{host}/?{OPTIONS}")
}

/// A socket path as the host of a MongoDB URL: percent-encoded.
fn encoded(path: &Path) -> String {
    let keep = |byte: u8| byte.is_ascii_alphanumeric() || b"-._~".contains(&byte);
    let plain = |byte: u8| keep(byte).then(|| char::from(byte).to_string());
    let byte = |byte: u8| plain(byte).unwrap_or_else(|| format!("%{byte:02X}"));
    path.to_string_lossy().bytes().map(byte).collect()
}

#[cfg(test)]
mod tests;
