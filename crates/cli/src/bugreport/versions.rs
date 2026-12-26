//! The versions of the SDK, the runtime, the frameworks, and the drivers in the manifests of the
//! project folder. A package that is not in the list can be private, so its name is not shown.

use std::io::Read;
use std::path::Path;

use serde_json::{Map, Value};
use toml::Table;

use super::settings::REDACTED;

/// A longer manifest is not read. A `uv.lock` of a large project is about 1 MiB.
const MAX_BYTES: u64 = 16 << 20;
const MAX_VERSION_CHARS: usize = 40;
/// A longer run of digits is no version. A date (`20260131`) has 8.
const MAX_DIGITS: usize = 8;

/// Names in lower case.
const PACKAGES: &str = " \
    @reproit/node express fastify hono next koa pg postgres mysql mysql2 mssql tedious redis ioredis \
    @redis/client mongodb mongoose nats amqplib kafkajs @prisma/client prisma @prisma/adapter-pg \
    typeorm sequelize drizzle-orm knex undici axios typescript \
    reproit fastapi starlette django flask uvicorn gunicorn psycopg psycopg2 psycopg2-binary \
    psycopg-binary asyncpg sqlalchemy pymysql mysqlclient aiomysql asyncmy pyodbc pymssql pymongo \
    motor nats-py pika aio-pika aiokafka kafka-python confluent-kafka httpx requests aiohttp \
    axum tower tower-http tokio hyper reqwest sqlx diesel tokio-postgres mysql_async tiberius \
    async-nats lapin rdkafka tonic sea-orm \
    reproit.efcore npgsql npgsql.entityframeworkcore.postgresql mysqlconnector mysql.data \
    pomelo.entityframeworkcore.mysql microsoft.data.sqlclient system.data.sqlclient dapper \
    microsoft.entityframeworkcore microsoft.entityframeworkcore.sqlserver stackexchange.redis \
    mongodb.driver nats.net nats.client rabbitmq.client masstransit grpc.net.client ";

fn is_listed(name: &str) -> bool {
    !name.contains(' ') && PACKAGES.contains(&format!(" {} ", name.to_ascii_lowercase()))
}

/// `text` when it is a version or a range. A URL, a path, or a Git reference is not.
fn version(text: &str) -> Value {
    const WORDS: [&str; 14] = [
        "a",
        "alpha",
        "b",
        "beta",
        "canary",
        "dev",
        "net",
        "netstandard",
        "next",
        "post",
        "pre",
        "preview",
        "rc",
        "x",
    ];
    let words = text.split(|c: char| !c.is_ascii_alphabetic()).filter(|word| !word.is_empty());
    let digits = text.split(|c: char| !c.is_ascii_digit()).map(str::len).max();
    let ok = text.len() <= MAX_VERSION_CHARS
        && digits.is_some_and(|len| (1..=MAX_DIGITS).contains(&len))
        && text.chars().all(|c| c.is_ascii_alphanumeric() || " ^~<>=!*.,|-".contains(c))
        && words.into_iter().all(|word| WORDS.contains(&word));
    if ok || text == "*" { text.trim().into() } else { REDACTED.into() }
}

type Found = Map<String, Value>;

fn add(found: &mut Found, name: &str, text: &str) {
    if is_listed(name) {
        found.insert(name.to_ascii_lowercase(), version(text));
    }
}

/// The versions by manifest. A manifest that is missing or does not parse is left out.
pub fn read(dir: &Path) -> Value {
    let mut out = Map::new();
    let mut put = |name: &str, read: fn(&str) -> Option<Found>| {
        if let Some(found) = text(&dir.join(name)).and_then(|text| read(&text)) {
            out.insert(name.to_owned(), found.into());
        }
    };
    put("package.json", package_json);
    put("pyproject.toml", pyproject);
    put("uv.lock", uv_lock);
    put("Cargo.toml", cargo);
    let projects = crate::project::dir_entries(dir).unwrap_or_default();
    let is_csproj = |path: &Path| path.extension().is_some_and(|ext| ext == "csproj");
    let mut paths: Vec<_> = projects.iter().map(std::fs::DirEntry::path).collect();
    paths.retain(|path| is_csproj(path));
    paths.sort();
    // The file name is the name of the app, so the projects get numbers.
    let found = paths.iter().filter_map(|path| Some(csproj(&text(path)?)));
    for (n, found) in (1..).zip(found) {
        out.insert(format!("{n}.csproj"), found.into());
    }
    out.into()
}

fn text(path: &Path) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let mut text = String::new();
    file.take(MAX_BYTES + 1).read_to_string(&mut text).ok()?;
    (text.len() as u64 <= MAX_BYTES).then_some(text)
}

fn package_json(text: &str) -> Option<Found> {
    let json: Value = serde_json::from_str(text).ok()?;
    let mut found = Found::new();
    for group in ["devDependencies", "dependencies"] {
        for (name, value) in json[group].as_object().into_iter().flatten() {
            add(&mut found, name, value.as_str().unwrap_or_default());
        }
    }
    if let Some(node) = json["engines"]["node"].as_str() {
        found.insert("(node)".to_owned(), version(node));
    }
    Some(found)
}

fn pyproject(text: &str) -> Option<Found> {
    let toml: Table = toml::from_str(text).ok()?;
    let mut found = Found::new();
    let project = toml.get("project");
    let listed = project.and_then(|p| p.get("dependencies")?.as_array());
    for line in listed.into_iter().flatten().filter_map(toml::Value::as_str) {
        // `name[extra]>=1.2; marker`
        let line = line.split(';').next().unwrap_or_default();
        let end = line.find(|c: char| !(c.is_ascii_alphanumeric() || "._-".contains(c)));
        let (name, rest) = line.split_at(end.unwrap_or(line.len()));
        let spec = rest.split_once(']').map_or(rest, |(_, spec)| spec).trim();
        add(&mut found, name, if spec.is_empty() { "*" } else { spec });
    }
    let poetry = toml.get("tool").and_then(|t| t.get("poetry")?.get("dependencies"));
    dependencies(&mut found, poetry);
    let python = project.and_then(|p| p.get("requires-python")?.as_str());
    if let Some(python) = python {
        found.insert("(python)".to_owned(), version(python));
    }
    Some(found)
}

fn uv_lock(text: &str) -> Option<Found> {
    let toml: Table = toml::from_str(text).ok()?;
    let mut found = Found::new();
    for package in toml.get("package")?.as_array()? {
        let field = |name| package.get(name).and_then(toml::Value::as_str);
        if let (Some(name), Some(text)) = (field("name"), field("version")) {
            add(&mut found, name, text);
        }
    }
    Some(found)
}

fn cargo(text: &str) -> Option<Found> {
    let toml: Table = toml::from_str(text).ok()?;
    let mut found = Found::new();
    dependencies(&mut found, toml.get("workspace").and_then(|w| w.get("dependencies")));
    dependencies(&mut found, toml.get("dependencies"));
    let rust = toml.get("package").and_then(|p| p.get("rust-version")?.as_str());
    if let Some(rust) = rust {
        found.insert("(rust)".to_owned(), version(rust));
    }
    Some(found)
}

/// `name = "1"` and `name = { version = "1" }`. An entry without a version, such as
/// `{ workspace = true }`, keeps what another table said.
fn dependencies(found: &mut Found, table: Option<&toml::Value>) {
    for (name, value) in table.and_then(toml::Value::as_table).into_iter().flatten() {
        if let Some(text) = value.as_str().or_else(|| value.get("version")?.as_str()) {
            add(found, name, text);
        }
    }
}

fn csproj(text: &str) -> Found {
    let mut found = Found::new();
    let between = |text: &str, from: &str, to: &str| {
        let (_, rest) = text.split_once(from)?;
        rest.split_once(to).map(|(value, _)| value.to_owned())
    };
    for item in text.split("<PackageReference").skip(1) {
        let Some(name) = between(item, "Include=\"", "\"") else { continue };
        let text = between(item, "Version=\"", "\"").or_else(|| between(item, "<Version>", "<"));
        if let Some(text) = text {
            add(&mut found, &name, &text);
        }
    }
    if let Some(target) = between(text, "<TargetFramework>", "<") {
        found.insert("(target)".to_owned(), version(&target));
    }
    found
}
