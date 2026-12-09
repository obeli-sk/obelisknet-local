//! `allowed_host` entries, checked against each request the browser makes.

/// Host names of the debug listener, which binds IPv4 loopback.
pub const DEBUG_HOSTS: [&str; 2] = ["127.0.0.1", "localhost"];

/// Largest compiled `request_url_regex`.
const REGEX_SIZE_LIMIT: usize = 1 << 20;

/// An `allowed_host` entry checked against each request the browser makes.
#[derive(Debug, Clone)]
pub struct AllowedHost {
    pub host: HostPattern,
    /// `None` allows every method.
    methods: Option<Vec<String>>,
    request_url: Option<regex::Regex>,
}

impl AllowedHost {
    pub fn compile(
        pattern: &str,
        methods: &[String],
        request_url_regex: Option<&str>,
    ) -> Result<Self, String> {
        let host =
            HostPattern::parse(pattern).ok_or_else(|| format!("invalid pattern `{pattern}`"))?;
        let methods = match methods {
            [] => return Err(format!("`{pattern}` needs methods")),
            [all] if all == "*" => None,
            methods => {
                if let Some(method) = methods.iter().find(|method| {
                    method.is_empty() || !method.bytes().all(|c| c.is_ascii_uppercase())
                }) {
                    return Err(format!(
                        "`{pattern}` has invalid method `{method}`; use uppercase names or \"*\""
                    ));
                }
                Some(methods.to_vec())
            }
        };
        let request_url = request_url_regex
            .map(|regex| {
                regex::RegexBuilder::new(regex)
                    .size_limit(REGEX_SIZE_LIMIT)
                    .build()
                    .map_err(|err| format!("invalid request_url_regex `{regex}`: {err}"))
            })
            .transpose()?;
        Ok(Self {
            host,
            methods,
            request_url,
        })
    }

    /// Whether the entry matches the loopback debug server on `port`.
    pub fn targets_debug(&self, port: u16) -> bool {
        DEBUG_HOSTS
            .iter()
            .any(|host| self.host.matches(Scheme::Http, host, port))
    }

    /// Whether the entry allows `method` to `url`, given as `scheme://host[:port]/path` without
    /// query or fragment, of the destination `scheme`, `host` and `port`.
    pub fn allows(&self, method: &str, scheme: Scheme, host: &str, port: u16, url: &str) -> bool {
        self.host.matches(scheme, host, port)
            && self
                .methods
                .as_ref()
                .is_none_or(|methods| methods.iter().any(|allowed| allowed == method))
            && self
                .request_url
                .as_ref()
                .is_none_or(|regex| regex.is_match(&format!("{method} {url}")))
    }
}

/// One `allowed_host` pattern: `[scheme://]host[:port]`, where host may start with `*.` to match
/// any subdomain (not the domain itself).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostPattern {
    scheme: Option<Scheme>,
    host: String,
    wildcard: bool,
    port: Option<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scheme {
    Http,
    Https,
}

impl Scheme {
    pub fn default_port(self) -> u16 {
        match self {
            Self::Http => 80,
            Self::Https => 443,
        }
    }
}

impl HostPattern {
    pub fn parse(value: &str) -> Option<Self> {
        let (scheme, rest) = match value.split_once("://") {
            Some(("http", rest)) => (Some(Scheme::Http), rest),
            Some(("https", rest)) => (Some(Scheme::Https), rest),
            Some(_) => return None,
            None => (None, value),
        };
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        let (host, port) = match rest.rsplit_once(':') {
            Some((host, port)) => (host, Some(port.parse::<u16>().ok().filter(|p| *p != 0)?)),
            None => (rest, None),
        };
        let (wildcard, host) = match host.strip_prefix("*.") {
            Some(host) => (true, host),
            None => (false, host),
        };
        let host = host.to_ascii_lowercase();
        let label = |label: &str| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        };
        (host.len() <= 253 && host.split('.').all(label)).then_some(Self {
            scheme,
            host,
            wildcard,
            port,
        })
    }

    /// Whether a request to `host:port` over `scheme` is allowed; `host` is matched
    /// case-insensitively and without a trailing dot.
    pub fn matches(&self, scheme: Scheme, host: &str, port: u16) -> bool {
        let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
        let host_ok = if self.wildcard {
            host.strip_suffix(&self.host)
                .is_some_and(|prefix| prefix.len() > 1 && prefix.ends_with('.'))
        } else {
            host == self.host
        };
        let port_ok = match (self.port, self.scheme) {
            (Some(expected), _) => port == expected,
            (None, Some(expected)) => port == expected.default_port(),
            (None, None) => port == scheme.default_port(),
        };
        host_ok && port_ok && self.scheme.is_none_or(|expected| expected == scheme)
    }

    /// Whether the pattern matches nothing but `hosts` on `port` over `scheme`.
    pub fn only(&self, scheme: Scheme, hosts: &[&str], port: u16) -> bool {
        !self.wildcard
            && hosts.contains(&self.host.as_str())
            && self.matches(scheme, &self.host, port)
    }
}

/// Sent when neither the app nor the session sets `user_agent`: a Chrome-like value, since sites
/// that sniff for supported browsers reject Lightpanda's own. Lightpanda refuses `Mozilla`.
pub const DEFAULT_USER_AGENT: &str =
    "AppleWebKit/537.36 (KHTML, like Gecko) Chrome/157.0.0.0 Safari/537.36";

/// A `user_agent` Lightpanda accepts: printable ASCII without `Mozilla`.
pub fn user_agent(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value.bytes().all(|c| (0x20..0x7f).contains(&c))
        && !value.contains("Mozilla")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_user_agent_is_accepted() {
        assert!(user_agent(DEFAULT_USER_AGENT));
        assert!(!user_agent("Mozilla/5.0 (X11; Linux x86_64)"));
    }

    #[test]
    fn host_patterns_match_scheme_host_and_port() {
        let pattern = |value| HostPattern::parse(value).unwrap();
        assert!(pattern("https://app.example.com").matches(Scheme::Https, "APP.example.com.", 443));
        assert!(!pattern("https://app.example.com").matches(Scheme::Http, "app.example.com", 80));
        assert!(!pattern("https://app.example.com").matches(
            Scheme::Https,
            "app.example.com",
            8443
        ));
        assert!(pattern("app.example.com").matches(Scheme::Http, "app.example.com", 80));
        assert!(pattern("app.example.com:8443").matches(Scheme::Https, "app.example.com", 8443));
        let wildcard = pattern("https://*.example.com/");
        assert!(wildcard.matches(Scheme::Https, "a.b.example.com", 443));
        assert!(!wildcard.matches(Scheme::Https, "example.com", 443));
        assert!(!wildcard.matches(Scheme::Https, "badexample.com", 443));
        for invalid in [
            "",
            "ftp://x.com",
            "x.com/path",
            "x.com:0",
            "*.",
            "a..b",
            "-a.com",
            "a b.com",
        ] {
            assert!(HostPattern::parse(invalid).is_none(), "{invalid}");
        }
        assert!(user_agent(
            "AppleWebKit/537.36 (KHTML, like Gecko) Chrome/157.0.0.0"
        ));
        assert!(!user_agent("Mozilla/5.0"));
        assert!(!user_agent("bad\nagent"));
    }

    #[test]
    fn allowed_hosts_check_method_and_url() {
        let entry = |pattern: &str, methods: &[&str], regex: Option<&str>| {
            let methods: Vec<String> = methods.iter().map(|m| (*m).to_owned()).collect();
            AllowedHost::compile(pattern, &methods, regex)
        };
        let app = entry(
            "https://app.example.com",
            &["GET", "POST"],
            Some(r"^(GET|POST) https://app\.example\.com/(login|invoices)(/|$)"),
        )
        .unwrap();
        let https = |path: &str| format!("https://app.example.com{path}");
        assert!(app.allows(
            "GET",
            Scheme::Https,
            "app.example.com",
            443,
            &https("/login")
        ));
        assert!(app.allows(
            "POST",
            Scheme::Https,
            "app.example.com",
            443,
            &https("/invoices/7")
        ));
        assert!(!app.allows(
            "PUT",
            Scheme::Https,
            "app.example.com",
            443,
            &https("/login")
        ));
        assert!(!app.allows(
            "GET",
            Scheme::Https,
            "app.example.com",
            443,
            &https("/admin")
        ));
        assert!(!app.allows(
            "GET",
            Scheme::Https,
            "cdn.example.com",
            443,
            &https("/login")
        ));
        let any = entry("*.examplecdn.com", &["*"], None).unwrap();
        assert!(any.allows(
            "DELETE",
            Scheme::Https,
            "a.examplecdn.com",
            443,
            "https://a.examplecdn.com/x"
        ));
        assert!(entry("app.example.com", &[], None).is_err());
        assert!(entry("app.example.com", &["get"], None).is_err());
        assert!(entry("app.example.com", &["GET", "*"], None).is_err());
        assert!(entry("app.example.com/x", &["GET"], None).is_err());
        assert!(entry("app.example.com", &["GET"], Some("(")).is_err());
    }
}
