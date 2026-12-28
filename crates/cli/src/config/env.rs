//! `[env]`: the variables of the app that name its backends.

use anyhow::{Result, ensure};
use reproit_record::Protocol;
use serde::Deserialize;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct EnvNames {
    pub database: String,
    pub redis: String,
    pub mysql: String,
    pub mssql: String,
    pub mongodb: String,
    pub nats: String,
    pub amqp: String,
    pub kafka: String,
    /// The `HOST:PORT` values of the file. Their keys then keep the default URL variable.
    #[serde(skip)]
    pub pairs: Vec<PairName>,
}

/// A host variable and a port variable that `[env]` names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairName {
    pub protocol: Protocol,
    pub host: String,
    pub port: String,
}

impl Default for EnvNames {
    fn default() -> Self {
        Self {
            database: "DATABASE_URL".into(),
            redis: "REDIS_URL".into(),
            mysql: "MYSQL_URL".into(),
            mssql: "MSSQL_URL".into(),
            mongodb: "MONGODB_URL".into(),
            nats: "NATS_URL".into(),
            amqp: "AMQP_URL".into(),
            kafka: "KAFKA_BROKERS".into(),
            pairs: Vec::new(),
        }
    }
}

impl EnvNames {
    /// True when `variable` holds the URL of one of the proxies.
    #[must_use]
    pub fn contains(&self, variable: &str) -> bool {
        const PROXIES: [&str; 8] =
            ["postgres", "redis", "mysql", "mssql", "mongodb", "nats", "amqp", "kafka"];
        PROXIES.iter().any(|proxy| self.of(proxy) == Some(variable))
    }

    /// The variable that holds the upstream URL of the proxy `name`. HTTP has none.
    #[must_use]
    pub fn of(&self, name: &str) -> Option<&str> {
        Some(match name {
            "postgres" => &self.database,
            "redis" => &self.redis,
            "mysql" => &self.mysql,
            "mssql" => &self.mssql,
            "mongodb" => &self.mongodb,
            "nats" => &self.nats,
            "amqp" => &self.amqp,
            "kafka" => &self.kafka,
            _ => return None,
        })
    }

    /// Moves each `HOST:PORT` value to `pairs`.
    ///
    /// # Errors
    /// A value is not a pair of variable names, or its backend takes no pair.
    pub(super) fn split_pairs(&mut self) -> Result<()> {
        let defaults = Self::default();
        let keys = [
            ("database", &mut self.database, &defaults.database, Protocol::Postgres),
            ("redis", &mut self.redis, &defaults.redis, Protocol::Redis),
            ("mysql", &mut self.mysql, &defaults.mysql, Protocol::Mysql),
        ];
        for (key, value, default, protocol) in keys {
            let Some((host, port)) = value.split_once(':') else { continue };
            let named = super::is_env_name(host) && super::is_env_name(port) && host != port;
            ensure!(named, "[env] {key} = {value:?} is not HOST_VARIABLE:PORT_VARIABLE");
            self.pairs.push(PairName { protocol, host: host.into(), port: port.into() });
            value.clone_from(default);
        }
        Ok(())
    }
}
