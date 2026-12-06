//! The MongoDB seed part of seeded replay (decision 228): a temporary
//! MongoDB in a container (`mongo:8`), or from the `[seeded] mongodb`
//! binaries. It is the one node of a replica set, as a hosted MongoDB is, so
//! transactions run. It listens on a Unix socket where it can, and the app
//! reaches it only through a relay. `mongosh` writes the documents. Each run
//! starts from empty databases that hold the collections and indexes that
//! `[seeded] migrate` made.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use reproit_engine::seed::mongodb::Documents;
use reproit_engine::serve::{Divergence, SeededCall};
use reproit_record::{Capture, System, config};

use super::{Address, READY_TIMEOUT, argv, output};
use crate::app;
use crate::error::CliError;

pub use reproit_engine::seed::mongodb::server_failure;

/// The socket of the relay in the replay directory. The SDK connects to it.
#[cfg(unix)]
pub const SOCKET: &str = "mongodb.sock";
#[cfg(unix)]
pub const ENV_SEEDED_MONGODB: &str = "REPROIT_SEEDED_MONGODB";
/// The `[seeded] mongodb` directory of this machine (decision 186).
pub const ENV_MONGODB_BIN: &str = "REPROIT_SEEDED_MONGODB_BIN";
const IMAGE: &str = "mongo:8";
/// A temporary server needs no diagnostics and little cache.
const FAST: [&str; 4] = [
    "--setParameter",
    "diagnosticDataCollectionEnabled=false",
    "--wiredTigerCacheSizeGB",
    "0.25",
];
/// Runs the `mongosh` script on stdin. `$0` is `mongosh` and `$1` the URL.
const RUN_SCRIPT: &str = "f=$(mktemp) && cat > \"$f\" && \"$0\" --quiet --norc \"$1\" \
                          --file \"$f\"; s=$?; rm -f \"${f:?}\"; exit $s";
const OPTIONS: &str = "directConnection=true&serverSelectionTimeoutMS=5000";
/// Drops every database of the app, then makes the collections and indexes
/// of `schema` again.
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

/// The temporary MongoDB and the documents to seed. Dropping it stops it.
pub struct Mongo {
    address: Address,
    /// A command that runs a `mongosh` script from stdin against the server.
    shell: Vec<OsString>,
    /// Containers: `rm -f` of the container.
    stop: Option<Command>,
    process: Option<Child>,
    /// The port of the replica set member.
    port: u16,
    documents: Documents,
    /// The collections and indexes after `[seeded] migrate`, as Extended JSON.
    schema: String,
    _dir: tempfile::TempDir,
}

impl Mongo {
    /// The server, when the capture holds a MongoDB call. Containers when
    /// `containers` allows them and Docker or Podman runs, else the
    /// `[seeded] mongodb` binaries.
    pub fn start(
        capture: &Capture,
        file: &config::Seeded,
        machine: Option<OsString>,
        containers: bool,
    ) -> Result<Option<Mongo>, CliError> {
        let effects = capture.operations().flat_map(|op| &op.effects);
        let mut calls = effects.filter_map(|effect| effect.call.statement());
        if !calls.any(|(system, ..)| system == System::Mongodb) {
            return Ok(None);
        }
        let bin = match machine.map(PathBuf::from) {
            Some(path) if path.is_absolute() && path.is_dir() => Some(path),
            Some(path) => {
                let reason = format!(
                    "{ENV_MONGODB_BIN} must be the absolute path of a directory, not \"{}\"",
                    path.display()
                );
                return Err(CliError::Usage(reason));
            }
            None => file.mongodb.clone(),
        };
        let dir = tempfile::Builder::new()
            .prefix("reproit-mongodb-")
            .tempdir();
        let dir = dir.map_err(|e| CliError::io("temporary directory", &e))?;
        let info = ["info", "--format", "{{.ServerVersion}}"];
        let runs =
            |tool: &&str| containers && output(Command::new(tool).args(info), "", tool).is_ok();
        let mut mongo = match (["docker", "podman"].into_iter().find(runs), bin) {
            (Some(tool), _) => container(tool, dir)?,
            (None, Some(bin)) => local(&bin, dir)?,
            (None, None) => {
                let reason = format!(
                    "seeded replay of MongoDB needs Docker or Podman, or a local mongod and \
                     mongosh: set {ENV_MONGODB_BIN} on this machine, or [seeded] mongodb in \
                     reproit.toml, to the directory that holds both"
                );
                return Err(CliError::Replay(reason));
            }
        };
        mongo.documents = Documents::of(capture);
        mongo.wait_ready()?;
        Ok(Some(mongo))
    }

    /// The URL for `[seeded] migrate` (`MONGODB_URL`).
    pub fn url(&self) -> String {
        let host = match &self.address {
            Address::Unix(socket) => encoded(socket),
            Address::Tcp(address) => address.clone(),
        };
        format!("mongodb://{host}/?{OPTIONS}")
    }

    /// Keeps the collections and indexes that `[seeded] migrate` made.
    pub fn keep_schema(&mut self) -> Result<(), CliError> {
        let schema = self.script(SCHEMA)?;
        schema.trim().clone_into(&mut self.schema);
        Ok(())
    }

    /// Before each run: empty databases with the kept schema.
    pub fn reset(&self) -> Result<(), CliError> {
        let schema = match self.schema.as_str() {
            "" => "[]",
            kept => kept,
        };
        let literal = serde_json::Value::String(schema.to_owned()).to_string();
        self.script(&RESET.replacen("SCHEMA", &literal, 1))
            .map(drop)
    }

    /// After the app's startup: the recorded documents.
    pub fn seed(&self) -> Result<(), CliError> {
        if self.documents.is_empty() {
            return Ok(());
        }
        self.script(&self.documents.script()).map(drop)
    }

    pub fn alive(&self) -> Result<(), CliError> {
        let reply = self.script("print(db.adminCommand({ ping: 1 }).ok);")?;
        match reply.trim() {
            "1" => Ok(()),
            other => Err(CliError::Replay(format!("MongoDB: ping gave {other}"))),
        }
    }

    pub fn incomplete(&self, calls: &[SeededCall], rows: usize) -> Option<Divergence> {
        self.documents.incomplete(calls, rows)
    }

    /// The relay at `at` and the app's environment value for it.
    #[cfg(unix)]
    pub fn relay(
        &self,
        at: &Path,
    ) -> Result<(super::relay::Relay, (&'static str, String)), String> {
        let relay = super::relay::Relay::start("MongoDB", at, &self.address)?;
        Ok((
            relay,
            (ENV_SEEDED_MONGODB, at.to_string_lossy().into_owned()),
        ))
    }

    fn script(&self, script: &str) -> Result<String, CliError> {
        let mut command = Command::new(&self.shell[0]);
        output(command.args(&self.shell[1..]), script, "mongosh")
    }

    /// Waits until the server is the primary of its replica set, which it
    /// starts on the first check that reaches it.
    fn wait_ready(&mut self) -> Result<(), CliError> {
        let port = self.port;
        let ready = format!(
            "try {{ rs.status(); }} catch (error) {{ rs.initiate({{ _id: \"rs\", members: \
             [{{ _id: 0, host: \"127.0.0.1:{port}\" }}] }}); }}\n\
             print(db.hello().isWritablePrimary ? \"ready\" : \"waiting\");\n"
        );
        let started = Instant::now();
        while started.elapsed() <= READY_TIMEOUT {
            if let Some(Ok(Some(status))) = self.process.as_mut().map(Child::try_wait) {
                let reason = format!("mongod ended with {status} before it was ready");
                return Err(CliError::Replay(reason));
            }
            if self
                .script(&ready)
                .is_ok_and(|out| out.trim().ends_with("ready"))
            {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let reason = format!("the seeded MongoDB did not start within {READY_TIMEOUT:?}");
        Err(CliError::Replay(reason))
    }
}

impl Drop for Mongo {
    fn drop(&mut self) {
        if let Some(stop) = &mut self.stop {
            let _ = output(stop, "", "stop");
        }
        if let Some(mut child) = self.process.take() {
            let _ = (child.kill(), child.wait());
        }
    }
}

/// MongoDB in a container. On Linux it listens on a Unix socket in a mounted
/// directory and has no network. Docker Desktop on macOS cannot share a Unix
/// socket with the host, so there it publishes a loopback port.
fn container(tool: &str, dir: tempfile::TempDir) -> Result<Mongo, CliError> {
    let name = format!("reproit-seeded-{}-mongodb", app::random_token());
    let linux = cfg!(target_os = "linux");
    let sockets = dir.path().join("mongodb");
    std::fs::create_dir(&sockets).map_err(|e| CliError::io("seeded socket directory", &e))?;
    let mut run = Command::new(tool);
    run.args(["run", "-d", "--rm", "--name", name.as_str()]);
    if linux {
        // The server runs as another user, so it must create its socket in
        // the mounted directory. `z` relabels it for SELinux hosts.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let open = std::fs::Permissions::from_mode(0o777);
            std::fs::set_permissions(&sockets, open)
                .map_err(|e| CliError::io("seeded socket directory", &e))?;
        }
        let volume = format!("{}:/sock:z", sockets.display());
        run.args(["--network", "none", "-v", volume.as_str()]);
    } else {
        run.args(["-p", "127.0.0.1::27017"]);
    }
    run.args([IMAGE, "mongod", "--replSet", "rs", "--port", "27017"]);
    run.args(FAST);
    if linux {
        run.args(["--bind_ip", "127.0.0.1", "--unixSocketPrefix", "/sock"]);
    } else {
        run.args(["--bind_ip_all"]);
    }
    run.args(["--filePermissions", "0777"]);
    let mut stop = Command::new(tool);
    stop.args(["rm", "-f", name.as_str()]);
    let url = format!("mongodb://127.0.0.1:27017/?{OPTIONS}");
    let shell = [
        tool, "exec", "-i", &name, "sh", "-c", RUN_SCRIPT, "mongosh", &url,
    ];
    // Built first, so an error below still removes the container.
    let mut mongo = Mongo {
        address: Address::Unix(sockets.join("mongodb-27017.sock")),
        shell: argv(&shell),
        stop: Some(stop),
        process: None,
        port: 27017,
        documents: Documents::default(),
        schema: String::new(),
        _dir: dir,
    };
    output(&mut run, "", &format!("{tool} run {IMAGE}"))?;
    if !linux {
        let mut query = Command::new(tool);
        let text = output(query.args(["port", &name, "27017/tcp"]), "", "port")?;
        let address = text.lines().next().unwrap_or_default().trim().to_owned();
        mongo.address = Address::Tcp(address);
    }
    Ok(mongo)
}

/// `mongod` and `mongosh` from the `[seeded] mongodb` directory. The server
/// listens on a Unix socket and on a loopback port, which the replica set
/// needs to name its member.
fn local(bin: &Path, dir: tempfile::TempDir) -> Result<Mongo, CliError> {
    if let Some(program) = ["mongod", "mongosh"]
        .into_iter()
        .find(|p| !bin.join(p).is_file())
    {
        let reason = format!("[seeded] mongodb has no {program} in {}", bin.display());
        return Err(CliError::Replay(reason));
    }
    let path = dir.path().to_owned();
    let data = path.join("db");
    std::fs::create_dir(&data).map_err(|e| CliError::io("seeded MongoDB directory", &e))?;
    let listener = std::net::TcpListener::bind("127.0.0.1:0");
    let port = listener.and_then(|l| l.local_addr()).map(|a| a.port());
    let port = port.map_err(|e| CliError::io("a free port for mongod", &e))?;
    let log = std::fs::File::create(path.join("mongod.log")).map(Stdio::from);
    let log = log.map_err(|e| CliError::io("seeded server log", &e))?;
    let mut mongod = Command::new(bin.join("mongod"));
    mongod
        .arg("--dbpath")
        .arg(&data)
        .arg("--unixSocketPrefix")
        .arg(&path);
    mongod.args([
        "--replSet",
        "rs",
        "--bind_ip",
        "127.0.0.1",
        "--port",
        &port.to_string(),
    ]);
    let process = mongod.args(FAST).stdout(log).stderr(Stdio::null()).spawn();
    let process = process.map_err(|e| CliError::Replay(format!("mongod: {e}")))?;
    let socket = path.join(format!("mongodb-{port}.sock"));
    let url = format!("mongodb://{}/?{OPTIONS}", encoded(&socket));
    let mongosh = bin.join("mongosh");
    let shell = [
        "sh".as_ref(),
        "-c".as_ref(),
        RUN_SCRIPT.as_ref(),
        mongosh.as_os_str(),
        url.as_ref(),
    ];
    Ok(Mongo {
        address: Address::Unix(socket),
        shell: argv(&shell),
        stop: None,
        process: Some(process),
        port,
        documents: Documents::default(),
        schema: String::new(),
        _dir: dir,
    })
}

/// A socket path as the host of a MongoDB URL: percent-encoded.
fn encoded(path: &Path) -> String {
    let keep = |byte: u8| byte.is_ascii_alphanumeric() || b"-._~".contains(&byte);
    let text = path.to_string_lossy();
    let byte = |byte: u8| {
        if keep(byte) {
            char::from(byte).to_string()
        } else {
            format!("%{byte:02X}")
        }
    };
    text.bytes().map(byte).collect()
}

#[cfg(test)]
#[cfg(unix)]
mod tests;
