//! `[notify]`: where failure notices go, and the checks on their URLs.

use anyhow::{Context, Result, bail};
use reproit_engine::Target;
use serde::Deserialize;

use super::is_env_name;

/// Failure notices. Secrets (keys, tokens, the Slack webhook URL) are named by env variable.
#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct Notify {
    /// Seconds in which a second failure of the same kind sends no notice.
    pub cooldown_secs: Option<u64>,
    pub slack_webhook_env: Option<String>,
    pub linear: Option<Linear>,
    pub jira: Option<Jira>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Linear {
    pub api_key_env: String,
    pub team_id: String,
    /// Default `https://api.linear.app/graphql`. Tests point it at a local server.
    pub url: Option<String>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Jira {
    pub url: String,
    pub project: String,
    pub email: String,
    pub token_env: String,
}

/// Plain `http` is allowed only to a loopback host (tests and local relays), because notices
/// carry tokens. The host comes from a real URL parse, so `http://localhost:1@10.0.0.1/` is
/// judged by `10.0.0.1`. Userinfo is refused for every scheme, since it hides the real host and
/// puts a secret in the URL. The message does not hold the URL, which can be secret.
pub(super) fn check_url(field: &str, text: &str) -> Result<()> {
    let parsed = url::Url::parse(text).ok();
    let valid = parsed.as_ref().is_some_and(|u| {
        let userinfo = !u.username().is_empty() || u.password().is_some();
        let tls = u.scheme() == "https";
        let local = u.scheme() == "http" && matches!(u.host_str(), Some("127.0.0.1" | "localhost"));
        !userinfo && (tls || local)
    });
    if !valid {
        bail!(
            "{field} must start with https:// and hold no user name or password \
             (http:// only for 127.0.0.1 or localhost)"
        );
    }
    Ok(())
}

impl Notify {
    /// The notice targets, secrets read through `env`. Load checks them with a stand-in `env`.
    /// # Errors
    /// A name or URL is not valid, or a named variable is not set.
    pub fn targets(&self, env: impl Fn(&str) -> Option<String>) -> Result<Vec<Target>> {
        let secret = |name: &str| {
            if !is_env_name(name) {
                bail!("[notify] {name:?} is not an environment variable name");
            }
            env(name).filter(|v| !v.is_empty()).with_context(|| format!("[notify] needs ${name}"))
        };
        let mut targets = Vec::new();
        if let Some(name) = &self.slack_webhook_env {
            let webhook = secret(name)?;
            check_url(&format!("${name}"), &webhook)?;
            targets.push(Target::Slack { webhook });
        }
        if let Some(Linear { api_key_env, team_id: team, url }) = &self.linear {
            let url = url.clone().unwrap_or_else(|| "https://api.linear.app/graphql".into());
            check_url("[notify.linear] url", &url)?;
            let team_id = team.clone();
            targets.push(Target::Linear { url, api_key: secret(api_key_env)?, team_id });
        }
        if let Some(Jira { url, project, email, token_env }) = &self.jira {
            check_url("[notify.jira] url", url)?;
            let (url, project, email) = (url.clone(), project.clone(), email.clone());
            targets.push(Target::Jira { url, project, email, token: secret(token_env)? });
        }
        Ok(targets)
    }
}
