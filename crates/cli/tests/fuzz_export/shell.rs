//! An app that needs a variable of a backend that the capture does not use. Replay of the file
//! gives it a proxy for each server that the shell names, and never the server.

use std::net::SocketAddr;

use reproit_cli::appenv::{Addrs, EnvMode, app_env, used_protocols};
use reproit_cli::config::EnvNames;
use reproit_record::Capture;

use crate::plant::Person;

const NAMES: [(&str, &str); 8] = [
    ("DATABASE_URL", "postgres://"),
    ("REDIS_URL", "redis://"),
    ("MYSQL_URL", "mysql://"),
    ("MSSQL_URL", "sqlserver://"),
    ("MONGODB_URL", "mongodb://"),
    ("NATS_URL", "nats://"),
    ("AMQP_URL", "amqp://"),
    ("KAFKA_BROKERS", ""),
];

pub fn needs_its_backends(p: &mut Person, read: &Capture) {
    let mut shell: Vec<(&str, String)> = Vec::new();
    for (name, scheme) in NAMES {
        if p.rng.chance(60) {
            shell.push((name, format!("{scheme}{}.live:6000", p.word())));
        }
    }
    let addr = Some(SocketAddr::from(([127, 0, 0, 1], 9)));
    let addrs = Addrs {
        control: SocketAddr::from(([127, 0, 0, 1], 1)),
        http: SocketAddr::from(([127, 0, 0, 1], 2)),
        postgres: addr,
        redis: addr,
        mysql: addr,
        mssql: addr,
        mongodb: addr,
        nats: addr,
        amqp: addr,
        kafka: addr,
    };
    let used = used_protocols(read, &[]);
    let mode = EnvMode::Replay {
        port_env: "PORT",
        port: 8,
        used: &used,
        recorded: read.backend_env.as_ref(),
        mongo_db: None,
        exported: true,
    };
    let inherited = |name: &str| shell.iter().find(|(n, _)| *n == name).map(|(_, v)| v.clone());
    let env = app_env(&mode, &addrs, &EnvNames::default(), &inherited, None).unwrap();
    assert!(env.unset.is_empty(), "{env:?}");
    for (name, _) in &shell {
        let got = env.set.iter().find(|(n, _)| n == name);
        let got = &got.unwrap_or_else(|| panic!("the app needs {name}: {env:?}")).1;
        assert!(got.contains("127.0.0.1") && !got.contains(".live"), "{name}={got}");
    }
}
