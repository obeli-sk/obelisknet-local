//! The browser integration table of app.toml, `[cloud.integrations.<name>]` with
//! `type = "browser"`, as both the cloud and local hosts read it.
use crate::AllowedHost;
use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};

/// The Obelisk `http_server` debug sessions reach.
pub const DEBUG_SERVER: &str = "debug";

/// Resolved browser settings.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub allowed_host: Vec<AllowedHostEntry>,
    /// Allows debug sessions, which reach only the loopback `debug` http_server.
    pub debug: bool,
    pub max_sessions: u32,
    pub session_memory_mb: u32,
    pub max_ttl_s: u32,
    pub user_agent: Option<String>,
}

/// One resolved `allowed_host` entry.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AllowedHostEntry {
    pub pattern: String,
    pub methods: Vec<String>,
    pub request_url_regex: Option<String>,
}

/// A memory size as written in app.toml, with the unit as its key like Obelisk's sizes.
#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SizeToml {
    Mib(u32),
    Gib(u32),
}

impl SizeToml {
    pub fn mib(self) -> Result<u32> {
        match self {
            Self::Mib(mib) => Ok(mib),
            Self::Gib(gib) => gib
                .checked_mul(1024)
                .ok_or_else(|| anyhow::anyhow!("Size of {gib} GiB is too large")),
        }
    }
}

/// A duration as written in app.toml, with the unit as its key like Obelisk's durations.
#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DurationToml {
    Seconds(u32),
    Minutes(u32),
    Hours(u32),
}

impl DurationToml {
    pub fn seconds(self) -> Option<u32> {
        match self {
            Self::Seconds(seconds) => Some(seconds),
            Self::Minutes(minutes) => minutes.checked_mul(60),
            Self::Hours(hours) => hours.checked_mul(3600),
        }
    }
}

/// A browser `allowed_host` entry as written in app.toml: `[[outbound_http.allowed_host]]`
/// without secret substitution, since the browser holds plaintext.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BrowserAllowedHostToml {
    pattern: Option<String>,
    /// Alternative to `pattern` + `request_url_regex`, as in Obelisk's `allowed_host`.
    url_prefix: Option<String>,
    url_regex_suffix: Option<String>,
    methods: Option<MethodsToml>,
    request_url_regex: Option<String>,
    secrets: Option<serde::de::IgnoredAny>,
    replace_in: Option<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum MethodsToml {
    All(String),
    List(Vec<String>),
}

impl BrowserAllowedHostToml {
    fn resolve(self) -> Result<AllowedHostEntry> {
        let (pattern, request_url_regex) = self.destination()?;
        ensure!(
            self.secrets.is_none() && self.replace_in.is_none(),
            "allowed_host `{pattern}`: secrets and replace_in are not supported, the browser holds plaintext"
        );
        let methods = match self.methods {
            None => {
                anyhow::bail!("allowed_host `{pattern}` needs methods, such as [\"GET\"] or \"*\"")
            }
            Some(MethodsToml::All(all)) if all == "*" => vec![all],
            Some(MethodsToml::All(other)) => {
                anyhow::bail!(
                    "allowed_host `{pattern}`: methods must be \"*\" or a list, not `{other}`"
                )
            }
            Some(MethodsToml::List(methods)) => {
                ensure!(
                    !methods.iter().any(|method| method == "*"),
                    "allowed_host `{pattern}`: use `methods = \"*\"` to allow all methods, not `methods = [\"*\"]`"
                );
                methods
            }
        };
        Ok(AllowedHostEntry {
            pattern,
            methods,
            request_url_regex,
        })
    }

    /// The host pattern and request regex, from `pattern` or from `url_prefix`. Mirrors
    /// Obelisk's `allowed_host_destination` so both forms mean the same in either table.
    fn destination(&self) -> Result<(String, Option<String>)> {
        match (&self.pattern, &self.url_prefix) {
            (Some(pattern), None) => {
                ensure!(
                    self.url_regex_suffix.is_none(),
                    "allowed_host `{pattern}`: url_regex_suffix requires url_prefix"
                );
                Ok((pattern.clone(), self.request_url_regex.clone()))
            }
            (None, Some(prefix)) => {
                ensure!(
                    self.request_url_regex.is_none(),
                    "allowed_host `{prefix}`: url_prefix cannot be combined with request_url_regex"
                );
                let invalid_url = || {
                    format!("allowed_host `{prefix}`: url_prefix must be an absolute HTTP(S) URL")
                };
                let url = url::Url::parse(prefix).map_err(|_| anyhow::anyhow!(invalid_url()))?;
                ensure!(
                    matches!(url.scheme(), "http" | "https") && url.host_str().is_some(),
                    invalid_url()
                );
                ensure!(
                    url.username().is_empty()
                        && url.password().is_none()
                        && url.query().is_none()
                        && url.fragment().is_none()
                        && !url.host_str().is_some_and(|host| host.contains('*')),
                    "allowed_host `{prefix}`: url_prefix cannot contain credentials, query parameters, fragments, or wildcards"
                );
                let suffix = self.url_regex_suffix.as_deref().unwrap_or("");
                ensure!(
                    !suffix.starts_with('^'),
                    "allowed_host `{prefix}`: url_regex_suffix must not start with ^"
                );
                // Validate separately so the suffix cannot close the generated group.
                regex::Regex::new(suffix).with_context(|| {
                    format!("allowed_host `{prefix}`: cannot parse url_regex_suffix `{suffix}`")
                })?;
                // The prefix is literal, except for the `/` that `Url` adds to a bare origin.
                let literal = match url.as_str().strip_suffix('/') {
                    Some(origin) if url.path() == "/" && !prefix.ends_with('/') => origin,
                    _ => url.as_str(),
                };
                let regex = format!(r"\A[^ ]+ {}(?:{suffix})", regex::escape(literal));
                Ok((url.origin().ascii_serialization(), Some(regex)))
            }
            _ => anyhow::bail!("allowed_host needs exactly one of pattern or url_prefix"),
        }
    }
}

/// Browser settings as written in app.toml.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserToml {
    #[serde(default)]
    allowed_host: Vec<BrowserAllowedHostToml>,
    #[serde(default = "BrowserToml::max_sessions")]
    max_sessions: u32,
    #[serde(default = "BrowserToml::session_memory")]
    session_memory: SizeToml,
    #[serde(default = "BrowserToml::max_ttl")]
    max_ttl: DurationToml,
    #[serde(default = "BrowserToml::engine")]
    engine: String,
    user_agent: Option<String>,
}

impl BrowserToml {
    fn max_sessions() -> u32 {
        1
    }
    fn session_memory() -> SizeToml {
        SizeToml::Mib(128)
    }
    fn max_ttl() -> DurationToml {
        DurationToml::Minutes(30)
    }
    fn engine() -> String {
        "lightpanda".to_owned()
    }

    /// Settings of integration `name`; `debug` is up to the caller.
    pub fn resolve(self, name: &str) -> Result<Settings> {
        ensure!(
            self.engine == "lightpanda",
            "Cloud integration `{name}`: engine must be \"lightpanda\""
        );
        let max_ttl_s = self
            .max_ttl
            .seconds()
            .ok_or_else(|| anyhow::anyhow!("Cloud integration `{name}`: max_ttl is too large"))?;
        let allowed_host = self
            .allowed_host
            .into_iter()
            .map(BrowserAllowedHostToml::resolve)
            .collect::<Result<_>>()
            .map_err(|err| anyhow::anyhow!("Cloud integration `{name}`: {err}"))?;
        Ok(Settings {
            allowed_host,
            // Set from the policy once parsed.
            debug: false,
            max_sessions: self.max_sessions,
            session_memory_mb: self.session_memory.mib()?,
            max_ttl_s,
            user_agent: self.user_agent,
        })
    }
}

/// Resolves the browser integration table `name`, without its `type` and `env` keys.
pub fn parse(name: &str, table: &serde_json::Map<String, serde_json::Value>) -> Result<Settings> {
    let settings: serde_json::Map<_, _> = table
        .iter()
        .filter(|(key, _)| *key != "type" && *key != "env")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let settings: BrowserToml = serde_json::from_value(settings.into())
        .map_err(|err| anyhow::anyhow!("Cloud integration `{name}`: {err}"))?;
    settings.resolve(name)
}

/// Longest browser session TTL.
pub const MAX_TTL_S: u32 = 24 * 3600;

/// Checks settings any host can serve: entries, limits and the user agent. `debug_port` is the
/// loopback `debug` http_server, whose entries need `debug`.
pub fn validate(browser: &Settings, debug_port: u16) -> Result<()> {
    ensure!(
        !browser.allowed_host.is_empty(),
        "Browser integration needs an allowed_host entry"
    );
    for host in &browser.allowed_host {
        let compiled = AllowedHost::compile(
            &host.pattern,
            &host.methods,
            host.request_url_regex.as_deref(),
        )
        .map_err(|err| anyhow::anyhow!("Browser allowed_host: {err}"))?;
        ensure!(
            browser.debug || !compiled.targets_debug(debug_port),
            "Browser allowed_host `{}` is the debug server: list `{DEBUG_SERVER}` in public_http_servers",
            host.pattern
        );
    }
    ensure!(
        browser.max_sessions >= 1,
        "Browser max_sessions must be at least 1"
    );
    ensure!(
        browser.session_memory_mb >= 128,
        "Browser session_memory must be at least 128 MiB"
    );
    ensure!(
        (60..=MAX_TTL_S).contains(&browser.max_ttl_s),
        "Browser max_ttl must be between 1m and 24h"
    );
    ensure!(
        browser.user_agent.as_deref().is_none_or(crate::user_agent),
        "Browser user_agent must be printable ASCII without `Mozilla`"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(json: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
        json.as_object().unwrap().clone()
    }

    #[test]
    fn tables_resolve_with_defaults() {
        let settings = parse(
            "browser",
            &table(serde_json::json!({
                "type": "browser",
                "env": "BROWSER_URL",
                "allowed_host": [
                    {"pattern": "https://a.example.com", "methods": ["GET"]},
                    {"url_prefix": "https://b.example.com/api/", "methods": "*"},
                ],
                "session_memory": {"gib": 1},
            })),
        )
        .unwrap();
        assert_eq!(settings.max_sessions, 1);
        assert_eq!(settings.session_memory_mb, 1024);
        assert_eq!(settings.max_ttl_s, 1800);
        assert!(!settings.debug);
        assert_eq!(settings.allowed_host[1].pattern, "https://b.example.com");
        assert_eq!(
            settings.allowed_host[1].request_url_regex.as_deref(),
            Some(r"\A[^ ]+ https://b\.example\.com/api/(?:)")
        );
        validate(&settings, 9092).unwrap();
    }

    #[test]
    fn invalid_tables_are_refused() {
        let refused = |json| parse("browser", &table(json)).is_err();
        assert!(refused(
            serde_json::json!({"allowed_host": [{"pattern": "https://a.com"}]})
        ));
        assert!(refused(serde_json::json!({"engine": "chromium"})));
        assert!(refused(serde_json::json!({"unknown": 1})));
        let debug = parse(
            "browser",
            &table(serde_json::json!({
                "allowed_host": [{"pattern": "http://127.0.0.1:9092", "methods": ["GET"]}],
            })),
        )
        .unwrap();
        assert!(validate(&debug, 9092).is_err());
        assert!(
            validate(
                &Settings {
                    debug: true,
                    ..debug
                },
                9092
            )
            .is_ok()
        );
    }
}
