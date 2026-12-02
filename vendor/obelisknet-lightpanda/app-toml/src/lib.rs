//! The browser integration table of app.toml, `[cloud.integrations.<name>]` with
//! `type = "browser"`, resolved into the browser service's settings. The cloud and
//! obelisknet-local read app.toml through it; the service itself never does.
use anyhow::{Context as _, Result, bail, ensure};
use obelisknet_lightpanda_policy::{AllowedHostEntry, DebugSettings, Settings};
use serde::Deserialize;

/// The Obelisk `http_server` debug sessions reach.
pub const DEBUG_SERVER: &str = "debug";
/// The variable hints write debug entries with.
const DEBUG_BASE_URL: &str = "DEBUG_BASE_URL";

/// What the browser table may refer to outside itself.
pub struct Context {
    /// `debug` is in `public_http_servers`.
    debug_server: bool,
    /// `public_env` names declared as the `debug` server's `http-server-url`.
    debug_vars: Vec<String>,
    /// The host's debug server port, which those variables resolve to.
    debug_port: Option<u16>,
}

impl Context {
    /// Reads `public_http_servers` and `public_env` of the whole app.toml.
    pub fn new(app: &serde_json::Value, debug_port: Option<u16>) -> Self {
        let debug_server = app["public_http_servers"]
            .as_array()
            .is_some_and(|servers| servers.iter().any(|s| s.as_str() == Some(DEBUG_SERVER)));
        let debug_vars = app["public_env"]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, declaration)| {
                declaration["type"] == "internal"
                    && declaration["source"] == "http-server-url"
                    && declaration["http_server"] == DEBUG_SERVER
            })
            .map(|(name, _)| name.clone())
            .collect();
        Self {
            debug_server,
            debug_vars,
            debug_port,
        }
    }

    /// Replaces a leading debug server variable with the debug origin; true when replaced.
    /// Nothing else is substituted: the cloud resolves the table before the app runs.
    fn substitute(&self, value: &str) -> Result<(String, bool)> {
        if !value.contains("${") {
            return Ok((value.to_owned(), false));
        }
        let rest = value
            .strip_prefix("${")
            .and_then(|rest| rest.split_once('}'))
            .filter(|(name, rest)| {
                self.debug_vars.iter().any(|var| var == name) && !rest.contains("${")
            })
            .map(|(_, rest)| rest);
        let Some(rest) = rest else {
            bail!(
                "allowed_host `{value}`: the only variable allowed is a leading `public_env` declared as \
                 {{ type = \"internal\", source = \"http-server-url\", http_server = \"{DEBUG_SERVER}\" }}"
            );
        };
        ensure!(
            self.debug_server,
            "allowed_host `{value}` is the debug server: list `{DEBUG_SERVER}` in public_http_servers"
        );
        let port = self.debug_port.with_context(|| {
            format!("allowed_host `{value}` needs a `{DEBUG_SERVER}` http_server")
        })?;
        Ok((format!("http://127.0.0.1:{port}{rest}"), true))
    }

    /// The variable to write debug entries with.
    fn debug_var(&self) -> &str {
        self.debug_vars
            .first()
            .map_or(DEBUG_BASE_URL, String::as_str)
    }
}

/// The only browser integration of an app.toml as JSON, with its name and resolved settings.
pub fn browser(
    app: &serde_json::Value,
    debug_port: Option<u16>,
) -> Result<Option<(String, Settings)>> {
    let cx = Context::new(app, debug_port);
    let mut browsers = app["cloud"]["integrations"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, table)| table["type"] == "browser");
    let Some((name, table)) = browsers.next() else {
        return Ok(None);
    };
    if let Some((other, _)) = browsers.next() {
        bail!("Only one browser integration is allowed, found `{name}` and `{other}`");
    }
    let table = table
        .as_object()
        .with_context(|| format!("Cloud integration `{name}` is not a table"))?;
    Ok(Some((name.clone(), parse(name, table, &cx)?)))
}

/// Resolves and validates the browser integration table `name`, without its `type` and `env`
/// keys.
pub fn parse(
    name: &str,
    table: &serde_json::Map<String, serde_json::Value>,
    cx: &Context,
) -> Result<Settings> {
    let settings: serde_json::Map<_, _> = table
        .iter()
        .filter(|(key, _)| *key != "type" && *key != "env")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let settings: BrowserToml = serde_json::from_value(settings.into())
        .map_err(|err| anyhow::anyhow!("Cloud integration `{name}`: {err}"))?;
    let settings = settings
        .resolve(cx)
        .map_err(|err| anyhow::anyhow!("Cloud integration `{name}`: {err}"))?;
    settings.validate()?;
    Ok(settings)
}

/// An entry that would allow a denied request to `origin`, for denial events.
pub fn denial_hint(debug: bool, origin: &str, method: &str) -> String {
    let destination = if debug {
        format!("url_prefix = \"${{{DEBUG_BASE_URL}}}\"")
    } else {
        format!("pattern = \"{origin}\"")
    };
    format!("[[cloud.integrations.browser.allowed_host]]\n{destination}\nmethods = [\"{method}\"]")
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
    /// The entry, and whether it is for the debug server.
    fn resolve(mut self, cx: &Context) -> Result<(AllowedHostEntry, bool)> {
        let mut debug = false;
        for value in [&mut self.pattern, &mut self.url_prefix]
            .into_iter()
            .flatten()
        {
            let (substituted, replaced) = cx.substitute(value)?;
            *value = substituted;
            debug |= replaced;
        }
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
        let entry = AllowedHostEntry {
            pattern,
            methods,
            request_url_regex,
        };
        if !debug && let Some(port) = cx.debug_port {
            ensure!(
                !entry.compile()?.targets_debug(port),
                "allowed_host `{}` is the debug server, whose address the host decides: write it as `${{{}}}`",
                entry.pattern,
                cx.debug_var()
            );
        }
        Ok((entry, debug))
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
struct BrowserToml {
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

    fn resolve(self, cx: &Context) -> Result<Settings> {
        ensure!(self.engine == "lightpanda", "engine must be \"lightpanda\"");
        let max_ttl_s = self
            .max_ttl
            .seconds()
            .ok_or_else(|| anyhow::anyhow!("max_ttl is too large"))?;
        let mut allowed_host = Vec::new();
        let mut debug_allowed_host = Vec::new();
        for entry in self.allowed_host {
            match entry.resolve(cx)? {
                (entry, true) => debug_allowed_host.push(entry),
                (entry, false) => allowed_host.push(entry),
            }
        }
        let debug = if cx.debug_server {
            let port = cx.debug_port.with_context(|| {
                format!("public_http_servers lists `{DEBUG_SERVER}`, but there is no `{DEBUG_SERVER}` http_server")
            })?;
            Some(DebugSettings {
                port,
                allowed_host: debug_allowed_host,
            })
        } else {
            None
        };
        Ok(Settings {
            allowed_host,
            debug,
            max_sessions: self.max_sessions,
            session_memory_mb: self.session_memory.mib()?,
            max_ttl_s,
            user_agent: self.user_agent,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DEBUG_PORT: u16 = 9092;

    fn app(browser: serde_json::Value, extra: serde_json::Value) -> serde_json::Value {
        let mut app = json!({
            "cloud": {"integrations": {"browser": browser}},
            "public_env": {
                "BROWSER_URL": {},
                "DEBUG_BASE_URL": {"type": "internal", "source": "http-server-url", "http_server": "debug"},
            },
        });
        app.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        app
    }

    fn settings(browser: serde_json::Value, extra: serde_json::Value) -> Result<Settings> {
        Ok(super::browser(&app(browser, extra), Some(DEBUG_PORT))?
            .unwrap()
            .1)
    }

    #[test]
    fn tables_resolve_with_defaults() {
        let settings = settings(
            json!({
                "type": "browser",
                "env": "BROWSER_URL",
                "allowed_host": [
                    {"pattern": "https://a.example.com", "methods": ["GET"]},
                    {"url_prefix": "https://b.example.com/api/", "methods": "*"},
                ],
                "session_memory": {"gib": 1},
            }),
            json!({}),
        )
        .unwrap();
        assert_eq!(settings.max_sessions, 1);
        assert_eq!(settings.session_memory_mb, 1024);
        assert_eq!(settings.max_ttl_s, 1800);
        assert_eq!(settings.debug, None);
        assert_eq!(settings.allowed_host[1].pattern, "https://b.example.com");
        assert_eq!(
            settings.allowed_host[1].request_url_regex.as_deref(),
            Some(r"\A[^ ]+ https://b\.example\.com/api/(?:)")
        );
    }

    #[test]
    fn invalid_tables_are_refused() {
        let refused = |browser| settings(browser, json!({})).is_err();
        assert!(refused(
            json!({"type": "browser", "allowed_host": [{"pattern": "https://a.com"}]})
        ));
        assert!(refused(json!({"type": "browser", "engine": "chromium"})));
        assert!(refused(json!({"type": "browser", "unknown": 1})));
        assert!(refused(json!({"type": "browser"})));
    }

    #[test]
    fn debug_entries_use_the_debug_server_variable() {
        let browser = json!({
            "type": "browser",
            "allowed_host": [
                {"url_prefix": "${DEBUG_BASE_URL}/ui/", "methods": ["GET", "POST"]},
                {"pattern": "https://a.example.com", "methods": ["GET"]},
            ],
        });
        let debug = json!({"public_http_servers": ["debug"]});
        let resolved = settings(browser.clone(), debug.clone()).unwrap();
        assert_eq!(resolved.allowed_host.len(), 1);
        let debug_settings = resolved.debug.unwrap();
        assert_eq!(debug_settings.port, DEBUG_PORT);
        assert_eq!(
            debug_settings.allowed_host[0].request_url_regex.as_deref(),
            Some(r"\A[^ ]+ http://127\.0\.0\.1:9092/ui/(?:)")
        );
        // The variable needs the debug server, and the host's port.
        assert!(settings(browser.clone(), json!({})).is_err());
        assert!(super::browser(&app(browser, debug.clone()), None).is_err());
        // Only the debug server's variable is substituted.
        let entry = |entry| {
            settings(
                json!({"type": "browser", "allowed_host": [entry]}),
                debug.clone(),
            )
        };
        assert!(entry(json!({"url_prefix": "${BROWSER_URL}", "methods": "*"})).is_err());
        assert!(
            entry(json!({"url_prefix": "https://a.com/${DEBUG_BASE_URL}", "methods": "*"}))
                .is_err()
        );
        // A literal debug address is refused, so app.toml never fixes the port.
        let literal = entry(json!({"pattern": "http://127.0.0.1:9092", "methods": "*"}));
        assert!(
            literal
                .unwrap_err()
                .to_string()
                .contains("${DEBUG_BASE_URL}")
        );
        // The debug server alone is not an entry.
        assert!(
            settings(
                json!({"type": "browser"}),
                json!({"public_http_servers": ["debug"]})
            )
            .is_err()
        );
    }
}
