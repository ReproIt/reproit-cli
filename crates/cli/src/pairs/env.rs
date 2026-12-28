//! What record and replay do with the pairs. Record picks one server for each proxy. Replay
//! points every pair at a proxy, also one whose server record did not take.

use std::collections::BTreeMap;
use std::net::SocketAddr;

use reproit_proxy::Mode;
use reproit_record::Protocol;

use super::{Lookup, MARKER, MAX_KEPT, Pair, Server, find, read_shape, same_server};
use crate::appenv::{Addrs, AppEnv, postgres_env};
use crate::config::{EnvNames, PostgresTls};
use crate::upstream::record_mode;
use crate::urls::parse_dep;

/// The protocols that a pair can name.
const PROTOCOLS: [Protocol; 3] = [Protocol::Postgres, Protocol::Redis, Protocol::Mysql];

/// The pair that record mode takes the upstream of one proxy from.
#[derive(Debug)]
pub struct Source {
    pub pair: Pair,
    /// The URL that stands for the pair, with its TLS settings.
    pub url: String,
}

/// What record mode does with the pairs.
#[derive(Debug, Default)]
pub struct Recording {
    /// For a protocol with no usable URL variable, or with a pair that `[env]` names.
    pub sources: Vec<Source>,
    /// URL variables that name another server than the source, so the app keeps them.
    pub hidden: Vec<String>,
    /// The pairs that name the recorded server, which the app gets pointed at the proxy.
    pub rewrite: Vec<Pair>,
    pub warnings: Vec<String>,
    /// Every pair, for `Capture::backend_env`.
    pub shapes: BTreeMap<String, String>,
}

impl Recording {
    #[must_use]
    pub fn source(&self, protocol: Protocol) -> Option<&Source> {
        self.sources.iter().find(|source| source.pair.protocol == Some(protocol))
    }

    /// How the proxy of `protocol`, whose URL variable is `name`, reaches its server.
    pub fn mode(
        &self,
        protocol: Protocol,
        name: &str,
        inherited: Lookup,
        ca_pem: Option<&[u8]>,
        tls: Option<PostgresTls>,
    ) -> Option<Mode> {
        let Some(source) = self.source(protocol) else {
            return record_mode(protocol, name, inherited, ca_pem, tls);
        };
        let host_var = source.pair.host_var.as_str();
        let value = |name: &str| {
            if name == host_var { Some(source.url.clone()) } else { inherited(name) }
        };
        let mut mode = record_mode(protocol, host_var, &value, ca_pem, tls);
        if let (Some(Mode::Record { upstream, .. }), Some(address)) =
            (&mut mode, source.pair.upstream())
        {
            *upstream = address;
        }
        mode
    }

    /// `names` for the warnings of the proxies, which name the variable that gave the server.
    #[must_use]
    pub fn names(&self, names: &EnvNames) -> EnvNames {
        let mut shown = names.clone();
        for (protocol, name) in [
            (Protocol::Postgres, &mut shown.database),
            (Protocol::Redis, &mut shown.redis),
            (Protocol::Mysql, &mut shown.mysql),
        ] {
            if let Some(source) = self.source(protocol) {
                name.clone_from(&source.pair.host_var);
            }
        }
        shown
    }

    /// Points the variables of each recorded pair at its proxy.
    pub fn apply(&self, env: &mut AppEnv, addrs: &Addrs, get: Lookup, has_ca: bool) {
        for pair in &self.rewrite {
            let Some(protocol) = pair.protocol else { continue };
            let Some(addr) = proxy(addrs, protocol) else { continue };
            set(env, pair, addr, (get, has_ca));
        }
    }
}

/// `get` reads the environment of `reproit`.
#[must_use]
pub fn record(names: &EnvNames, get: Lookup) -> Recording {
    let pairs = find(names, get);
    let mut out = Recording {
        shapes: pairs
            .iter()
            .take(MAX_KEPT)
            .map(Pair::shape)
            .chain([(MARKER.to_owned(), String::new())])
            .collect(),
        warnings: pairs.iter().filter(|p| p.protocol.is_none()).map(Pair::unclear).collect(),
        ..Recording::default()
    };
    for protocol in PROTOCOLS {
        let mine = pairs.iter().filter(|p| p.protocol == Some(protocol));
        choose(&mut out, names, protocol, &mine.collect::<Vec<_>>(), get);
    }
    out
}

/// The server of one proxy: the pair that `[env]` names, else the URL variable, else the first
/// pair that the proxy can reach.
fn choose(out: &mut Recording, names: &EnvNames, protocol: Protocol, pairs: &[&Pair], get: Lookup) {
    if pairs.is_empty() {
        return;
    }
    let url_name = match protocol {
        Protocol::Postgres => &names.database,
        Protocol::Redis => &names.redis,
        _ => &names.mysql,
    };
    let url = get(url_name).and_then(|value| parse_dep(protocol, &value).ok());
    let at = |pair: &Pair| match &pair.server {
        Server::At { host, port } => Some((host.clone(), *port)),
        Server::Unusable(_) => None,
    };
    let mut usable = |pair: &&&Pair| match pair.url(get) {
        Ok(url) => url.is_some(),
        Err(why) => {
            out.warnings.push(not_recorded(&pair.host_var, why));
            false
        }
    };
    let configured = pairs.iter().filter(|p| p.configured).find(&mut usable);
    let from_pair =
        configured.or_else(|| url.is_none().then(|| pairs.iter().find(&mut usable)).flatten());
    let (source, server) = if let Some(&pair) = from_pair {
        let server = at(pair);
        let same = |url: &crate::urls::DepUrl| {
            server.as_ref().is_some_and(|(h, p)| same_server((url.host(), url.port()), (h, *p)))
        };
        if let Ok(Some(value)) = pair.url(get) {
            out.sources.push(Source { pair: pair.clone(), url: value });
        }
        if get(url_name).is_some() && !url.as_ref().is_some_and(same) {
            out.hidden.push(url_name.clone());
            out.warnings.push(format!(
                "reproit: ${} and ${url_name} name different servers. The proxy records ${}, \
                 and the app uses ${url_name} directly",
                pair.host_var, pair.host_var
            ));
        }
        (pair.host_var.clone(), server)
    } else {
        let server = url.map(|url| (url.host().to_owned(), url.port()));
        (url_name.clone(), server)
    };
    for &pair in pairs {
        match (&pair.server, &server) {
            (Server::At { host, port }, Some((h, p))) => {
                if same_server((host, *port), (h, *p)) {
                    out.rewrite.push(pair.clone());
                } else {
                    out.warnings.push(format!(
                        "reproit: ${} and ${source} name different servers. The proxy records \
                         ${source}. To record ${} instead, name it in [env] of \
                         .reproit/config.toml as \"{}:{}\"",
                        pair.host_var, pair.host_var, pair.host_var, pair.port_var
                    ));
                }
            }
            (Server::Unusable(why), _) => out.warnings.push(not_recorded(&pair.host_var, why)),
            (Server::At { .. }, None) => {}
        }
    }
}

fn not_recorded(name: &str, why: &str) -> String {
    format!("reproit: ${name} is not recorded, and the app uses it directly: {why}")
}

/// What replay knows of the capture and of the `.env` files.
#[derive(Clone, Copy)]
pub struct Replayed<'a> {
    /// The environment of `reproit`.
    pub shell: Lookup<'a>,
    /// The entries of the `.env` files.
    pub files: &'a [(String, String)],
    /// The protocols that the capture or an answer calls.
    pub used: &'a [Protocol],
    /// A call or an answer of the capture is a Redis one. `used` of an authored capture holds
    /// every protocol, also with no such call.
    pub redis_called: bool,
    pub recorded: Option<&'a BTreeMap<String, String>>,
    pub has_ca: bool,
}

/// Points each pair that the shell, a `.env` file, or the capture names at its proxy, so that
/// no replay reaches the real server. A pair that the recorded app did not have is removed, as
/// a URL variable is. Returns the variables that it set.
pub fn replay(env: &mut AppEnv, addrs: &Addrs, names: &EnvNames, capture: Replayed) -> Vec<String> {
    let Replayed { shell, files, used, redis_called, recorded, has_ca } = capture;
    let filed = |name: &str| {
        let found = files.iter().find(|(n, v)| n.eq_ignore_ascii_case(name) && !v.is_empty());
        found.map(|(_, value)| value.clone())
    };
    // The shell wins over a file, as in a loader.
    let get = |name: &str| shell(name).filter(|v| !v.is_empty()).or_else(|| filed(name));
    let mut pairs = find(names, &get);
    let only_recorded = recorded.into_iter().flatten().filter_map(|(name, shape)| {
        let known = pairs.iter().any(|pair| pair.host_var == *name);
        Pair::recorded(names, name, shape).filter(|_| !known)
    });
    let only_recorded: Vec<Pair> = only_recorded.collect();
    pairs.extend(only_recorded);
    // A capture of an older CLI cannot say which pairs the app had.
    let old = recorded.is_some_and(|r| !r.contains_key(MARKER));
    let mut claimed = Vec::new();
    for mut pair in pairs {
        let shape = recorded.and_then(|r| r.get(&pair.host_var));
        // Record settled the type and the names, also when this machine cannot tell.
        if let Some((protocol, port_var)) = shape.and_then(|s| read_shape(s)) {
            pair.protocol = protocol.or(pair.protocol);
            port_var.clone_into(&mut pair.port_var);
        }
        let called = pair.protocol.is_some_and(|p| used.contains(&p));
        let wanted = if pair.protocol == Some(Protocol::Redis) {
            // Else it is a job queue, for the stand-in. An older CLI recorded no pair, so the
            // Redis calls of its captures came from the URL variable. A capture that names no
            // variables, such as an exported file, has them from a pair when no URL is set.
            shape.is_some() || recorded.is_none() && redis_called && get(&names.redis).is_none()
        } else {
            recorded.is_none()
                || old
                || shape.is_some()
                || called
                || filed(&pair.host_var).is_some()
        };
        if wanted {
            let addr = pair.protocol.and_then(|p| proxy(addrs, p)).unwrap_or_else(|| {
                eprintln!("{}", pair.unclear());
                SocketAddr::from(([127, 0, 0, 1], 1))
            });
            claimed.extend(set(env, &pair, addr, (&get, has_ca)));
        } else if pair.protocol != Some(Protocol::Redis) {
            env.unset.extend([pair.host_var, pair.port_var]);
        }
    }
    claimed
}

fn proxy(addrs: &Addrs, protocol: Protocol) -> Option<SocketAddr> {
    match protocol {
        Protocol::Postgres => addrs.postgres,
        Protocol::Redis => addrs.redis,
        Protocol::Mysql => addrs.mysql,
        _ => None,
    }
}

/// Sets the variables of `pair`, over any earlier value of the same name, and returns the names.
fn set(
    env: &mut AppEnv,
    pair: &Pair,
    addr: SocketAddr,
    (get, has_ca): (Lookup, bool),
) -> Vec<String> {
    let mut vars = Vec::new();
    if pair.protocol == Some(Protocol::Postgres) {
        vars.extend(postgres_env(get, has_ca));
    }
    vars.extend(pair.app_vars(addr, get));
    let mut names = Vec::new();
    for (name, value) in vars {
        env.set.retain(|(set, _)| *set != name);
        env.unset.retain(|unset| *unset != name);
        names.push(name.clone());
        env.set.push((name, value));
    }
    names
}
