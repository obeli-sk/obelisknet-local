//! What one session may load, checked by CDP `Fetch` interception inside the browser. A launcher
//! may also enforce `Rules::host_allowed` on the browser's connections.
use super::{
    cdp,
    log::{DeniedBy, Log},
};
use obelisknet_lightpanda_policy::{AllowedHost, DEBUG_HOSTS, Scheme};
use serde_json::json;
use std::sync::Arc;
use tokio::sync::mpsc;

/// The entries of one session target.
pub struct Rules {
    entries: Arc<Vec<AllowedHost>>,
    /// A debug session: the loopback debug server and nothing else, further restricted by its
    /// entries. Otherwise never the debug server.
    debug: bool,
    /// `None` when debug sessions are off.
    debug_port: Option<u16>,
}

impl Rules {
    pub(crate) fn new(
        entries: Arc<Vec<AllowedHost>>,
        debug: bool,
        debug_port: Option<u16>,
    ) -> Self {
        Self {
            entries,
            debug,
            debug_port,
        }
    }

    pub fn is_debug(&self) -> bool {
        self.debug
    }

    /// Whether the browser may connect to `host:port`.
    pub fn host_allowed(&self, scheme: Scheme, host: &str, port: u16) -> bool {
        // Fixed by the service, whatever the entries say.
        self.debug == (scheme == Scheme::Http && self.debug_destination(host, port))
            && self
                .entries
                .iter()
                .any(|entry| entry.host.matches(scheme, host, port))
    }

    /// Whether this session target has any entry to use.
    pub fn usable(&self) -> bool {
        !self.entries.is_empty()
    }

    /// Whether the browser may send `method` to `url`, or what refuses it.
    pub fn request_allowed(&self, method: &str, url: &url::Url) -> Result<(), DeniedBy> {
        self.check_request(method, url, true)
    }

    pub(crate) fn check_request(
        &self,
        method: &str,
        url: &url::Url,
        allow_implicit_preflight: bool,
    ) -> Result<(), DeniedBy> {
        let scheme = match url.scheme() {
            "http" => Scheme::Http,
            "https" => Scheme::Https,
            // Never leave the browser.
            "data" | "blob" | "about" => return Ok(()),
            _ => return Err(DeniedBy::Scheme),
        };
        let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default()) else {
            return Err(DeniedBy::Scheme);
        };
        if !self.host_allowed(scheme, host, port) {
            return Err(DeniedBy::Host);
        }
        // CDP checks the request a CORS preflight guards before it checks the preflight.
        if method == "OPTIONS" && allow_implicit_preflight {
            return Ok(());
        }
        let url = without_query(url);
        if self
            .entries
            .iter()
            .any(|entry| entry.allows(method, scheme, host, port, &url))
        {
            Ok(())
        } else {
            Err(DeniedBy::Request)
        }
    }

    fn debug_destination(&self, host: &str, port: u16) -> bool {
        Some(port) == self.debug_port && DEBUG_HOSTS.contains(&host)
    }
}

/// `request_url_regex` sees the URL without query and fragment, like Obelisk's outbound HTTP.
fn without_query(url: &url::Url) -> String {
    let mut url = url.clone();
    url.set_query(None);
    url.set_fragment(None);
    url.into()
}

/// Answers and logs every paused request until the browser connection closes.
pub async fn run(
    mut paused: mpsc::UnboundedReceiver<cdp::Event>,
    sender: cdp::Sender,
    rules: Arc<Rules>,
    log: Arc<Log>,
) {
    while let Some(event) = paused.recv().await {
        let Some(request_id) = event.params["requestId"].as_str() else {
            continue;
        };
        let request = &event.params["request"];
        let method = request["method"].as_str().unwrap_or_default();
        let url = request["url"].as_str().unwrap_or_default();
        let resource_type = event.params["resourceType"].as_str();
        let parsed = url::Url::parse(url).ok();
        let verdict = parsed.as_ref().map_or(Err(DeniedBy::Scheme), |parsed| {
            rules.request_allowed(method, parsed)
        });
        let shown = parsed.as_ref().map_or_else(
            || url.split(['?', '#']).next().unwrap_or_default().to_owned(),
            without_query,
        );
        log.request(method, &shown, resource_type, verdict.err());
        if verdict.is_ok() {
            sender.send(
                event.session.as_deref(),
                "Fetch.continueRequest",
                json!({"requestId": request_id}),
            );
        } else {
            sender.send(
                event.session.as_deref(),
                "Fetch.failRequest",
                json!({"requestId": request_id, "errorReason": "BlockedByClient"}),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEBUG_PORT: u16 = 9092;

    #[test]
    fn requests_need_a_matching_entry() {
        let entry = |pattern: &str, methods: &[&str], regex: Option<&str>| {
            let methods: Vec<String> = methods.iter().map(|m| (*m).to_owned()).collect();
            AllowedHost::compile(pattern, &methods, regex).unwrap()
        };
        let entries = Arc::new(vec![
            entry(
                "https://app.example.com",
                &["GET", "POST"],
                Some(r"^(GET|POST) https://app\.example\.com/(login|invoices)?$"),
            ),
            entry("https://*.examplecdn.com", &["GET"], None),
            // Settings refuse this entry for normal sessions; the service holds regardless.
            entry(&format!("http://127.0.0.1:{DEBUG_PORT}"), &["GET"], None),
        ]);
        let debug_entries = Arc::new(vec![entry(
            &format!("http://127.0.0.1:{DEBUG_PORT}"),
            &["GET", "POST"],
            Some("/ui"),
        )]);
        let rules = Rules::new(Arc::clone(&entries), false, Some(DEBUG_PORT));
        assert!(rules.usable());
        let allowed = |method: &str, url: &str| {
            rules
                .request_allowed(method, &url::Url::parse(url).unwrap())
                .is_ok()
        };
        assert!(allowed("GET", "https://app.example.com/login?next=/x#top"));
        assert!(allowed("POST", "https://app.example.com/invoices"));
        assert!(allowed("GET", "https://app.example.com/"));
        assert!(!allowed("GET", "https://app.example.com/admin"));
        assert!(!allowed("DELETE", "https://app.example.com/login"));
        assert!(allowed("OPTIONS", "https://app.example.com/admin"));
        assert!(allowed("GET", "https://a.examplecdn.com/x.js"));
        assert!(!allowed("POST", "https://a.examplecdn.com/x.js"));
        assert!(!allowed("GET", "http://app.example.com/login"));
        assert!(!allowed("GET", "https://other.com/"));
        let verdict =
            |method: &str, url: &str| rules.request_allowed(method, &url::Url::parse(url).unwrap());
        assert_eq!(verdict("GET", "https://other.com/"), Err(DeniedBy::Host));
        assert_eq!(
            verdict("GET", "https://app.example.com/admin"),
            Err(DeniedBy::Request)
        );
        assert_eq!(verdict("GET", "file:///etc/passwd"), Err(DeniedBy::Scheme));
        assert!(!allowed("OPTIONS", "https://other.com/"));
        assert!(!allowed("GET", "file:///etc/passwd"));
        assert!(!allowed("GET", &format!("http://127.0.0.1:{DEBUG_PORT}/")));
        assert!(allowed("GET", "data:text/plain,hi"));

        // A normal session never reaches the debug server, even with an entry for it.
        assert!(!rules.host_allowed(Scheme::Http, "127.0.0.1", DEBUG_PORT));
        assert!(!allowed(
            "GET",
            &format!("http://127.0.0.1:{DEBUG_PORT}/ui")
        ));

        // A debug session reaches only the debug server, within its entries.
        let debug = Rules::new(Arc::clone(&debug_entries), true, Some(DEBUG_PORT));
        assert!(debug.usable());
        let allowed = |method: &str, url: &str| {
            debug
                .request_allowed(method, &url::Url::parse(url).unwrap())
                .is_ok()
        };
        assert!(allowed(
            "POST",
            &format!("http://127.0.0.1:{DEBUG_PORT}/ui/form")
        ));
        assert!(!allowed(
            "GET",
            &format!("http://127.0.0.1:{DEBUG_PORT}/admin")
        ));
        assert!(!allowed(
            "DELETE",
            &format!("http://127.0.0.1:{DEBUG_PORT}/ui")
        ));
        assert!(allowed(
            "OPTIONS",
            &format!("http://127.0.0.1:{DEBUG_PORT}/admin")
        ));
        // No entry names `localhost`.
        assert!(!allowed(
            "GET",
            &format!("http://localhost:{DEBUG_PORT}/ui")
        ));
        assert!(!allowed(
            "GET",
            &format!("https://127.0.0.1:{DEBUG_PORT}/ui")
        ));
        assert!(!allowed("GET", "https://app.example.com/login"));
        let with_others = Rules::new(Arc::clone(&entries), true, Some(DEBUG_PORT));
        assert!(!with_others.host_allowed(Scheme::Https, "app.example.com", 443));
        assert!(debug.host_allowed(Scheme::Http, "127.0.0.1", DEBUG_PORT));
        assert!(!debug.host_allowed(Scheme::Https, "app.example.com", 443));

        // Entries for other loopback ports do not open them to debug sessions.
        let other = Rules::new(
            Arc::new(vec![entry("http://127.0.0.1:9091", &["GET"], None)]),
            true,
            Some(DEBUG_PORT),
        );
        assert!(!other.host_allowed(Scheme::Http, "127.0.0.1", 9091));
        // Without debug sessions there is no debug server to keep out.
        let off = Rules::new(Arc::clone(&debug_entries), false, None);
        assert!(off.host_allowed(Scheme::Http, "127.0.0.1", DEBUG_PORT));
        assert!(!Rules::new(Arc::new(Vec::new()), false, None).usable());
    }

    #[test]
    fn denied_requests_drop_the_query() {
        assert_eq!(
            without_query(&url::Url::parse("https://a.com/p?token=x#f").unwrap()),
            "https://a.com/p"
        );
    }
}
