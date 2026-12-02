//! What one session did: requests the browser made, connections a launcher refused, and
//! step batches. Timestamped so the app can match entries to its own executions. Denials are
//! also reported as system events.
use super::sysevent::{self, Reporter};
use serde::Serialize;
use serde_json::json;
use std::{
    collections::{BTreeSet, VecDeque},
    sync::{Arc, Mutex},
    time::SystemTime,
};

/// Entries kept per session; older ones are dropped and counted.
const MAX_ENTRIES: usize = 500;
/// Distinct denials kept for the next batch's response.
const MAX_DENIED: usize = 100;
/// Longest URL kept; `data:` URLs can be megabytes.
const MAX_URL: usize = 1024;

/// Why a request or connection was refused.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeniedBy {
    /// Not http(s), or a URL without a host.
    Scheme,
    /// No `allowed_host` entry for the host and port, or one outside the session's target.
    Host,
    /// The host is allowed, but no entry allows the method and URL.
    Request,
    /// The host resolves only to private addresses.
    PrivateAddress,
}

impl DeniedBy {
    fn as_str(self) -> &'static str {
        match self {
            Self::Scheme => "scheme",
            Self::Host => "host",
            Self::Request => "request",
            Self::PrivateAddress => "private_address",
        }
    }
}

#[derive(Serialize, Clone, Debug)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    /// A request the browser made, allowed or not.
    Request {
        method: String,
        /// Without query and fragment.
        url: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        resource_type: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        denied_by: Option<DeniedBy>,
    },
    /// A connection the launcher refused, made outside request interception.
    ConnectionDenied {
        host: String,
        port: u16,
        denied_by: DeniedBy,
    },
    Batch {
        #[serde(serialize_with = "rfc3339")]
        started_at: SystemTime,
        ops: Vec<&'static str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        url: String,
        title: String,
    },
    Ended {
        reason: super::EndReason,
    },
}

#[derive(Serialize, Clone, Debug)]
pub struct Entry {
    pub seq: u64,
    #[serde(serialize_with = "rfc3339")]
    pub at: SystemTime,
    #[serde(flatten)]
    pub event: Event,
}

#[derive(Default)]
struct Inner {
    entries: VecDeque<Entry>,
    next: u64,
    denied_requests: BTreeSet<String>,
    denied_hosts: BTreeSet<String>,
}

/// Where a session's denials are reported.
pub struct Reporting {
    pub reporter: Arc<Reporter>,
    pub session_id: String,
    /// Digest of the `allowed_host` entries: a changed policy reports its denials again.
    pub policy: String,
    /// The host's hint, and whether the session is a debug one.
    pub denial_hint: Option<(super::DenialHint, bool)>,
    pub debug_port: Option<u16>,
}

#[derive(Default)]
pub struct Log {
    inner: Mutex<Inner>,
    /// Every form of the session's sensitive fills, longest first; scrubbed from what leaves.
    secrets: Mutex<Vec<String>>,
    reporting: Option<Reporting>,
}

impl Log {
    pub fn new(reporting: Reporting) -> Self {
        Self {
            reporting: Some(reporting),
            ..Self::default()
        }
    }

    pub fn add_secret(&self, secret: &str) {
        let mut secrets = self.secrets.lock().expect("secrets");
        for form in super::steps::secret_forms(secret) {
            if !secrets.contains(&form) {
                secrets.push(form);
            }
        }
        secrets.sort_by_key(|form| std::cmp::Reverse(form.len()));
    }

    pub fn secrets(&self) -> Vec<String> {
        self.secrets.lock().expect("secrets").clone()
    }

    pub fn push(&self, event: Event) {
        let mut inner = self.inner.lock().expect("log");
        if inner.entries.len() >= MAX_ENTRIES {
            inner.entries.pop_front();
        }
        let seq = inner.next;
        inner.next += 1;
        inner.entries.push_back(Entry {
            seq,
            at: SystemTime::now(),
            event,
        });
    }

    pub fn request(
        &self,
        method: &str,
        url: &str,
        resource_type: Option<&str>,
        denied_by: Option<DeniedBy>,
    ) {
        let url = truncate(url);
        if let Some(denied_by) = denied_by {
            let mut inner = self.inner.lock().expect("log");
            if inner.denied_requests.len() < MAX_DENIED {
                inner.denied_requests.insert(format!("{method} {url}"));
            }
            drop(inner);
            self.report_request(method, &url, resource_type, denied_by);
        }
        self.push(Event::Request {
            method: method.to_owned(),
            url,
            resource_type: resource_type.map(str::to_owned),
            denied_by,
        });
    }

    pub fn connection_denied(&self, host: &str, port: u16, denied_by: DeniedBy) {
        {
            let mut inner = self.inner.lock().expect("log");
            if inner.denied_hosts.len() < MAX_DENIED {
                inner.denied_hosts.insert(format!("{host}:{port}"));
            }
        }
        if let Some(reporting) = &self.reporting {
            reporting.reporter.warn(
                sysevent::CONNECTION_DENIED,
                format!("{}|{host}|{port}|{}", reporting.policy, denied_by.as_str()),
                json!({
                    "session_id": reporting.session_id,
                    "host": host,
                    "port": port,
                    "denied_by": denied_by,
                }),
            );
        }
        self.push(Event::ConnectionDenied {
            host: host.to_owned(),
            port,
            denied_by,
        });
    }

    fn report_request(
        &self,
        method: &str,
        url: &str,
        resource_type: Option<&str>,
        denied_by: DeniedBy,
    ) {
        let Some(reporting) = &self.reporting else {
            return;
        };
        let parsed = url::Url::parse(url).ok();
        let scheme = parsed.as_ref().map_or("", url::Url::scheme);
        let host = parsed
            .as_ref()
            .and_then(url::Url::host_str)
            .unwrap_or_default();
        let port = parsed
            .as_ref()
            .and_then(url::Url::port_or_known_default)
            .unwrap_or_default();
        // An entry that would allow it; with `request`, one for the host exists but does not
        // allow this method and URL. None can move a request across the debug server boundary.
        let to_debug = scheme == "http"
            && Some(port) == reporting.debug_port
            && obelisknet_lightpanda_policy::DEBUG_HOSTS.contains(&host);
        let hint = parsed
            .as_ref()
            .filter(|_| matches!(denied_by, DeniedBy::Host | DeniedBy::Request))
            .zip(reporting.denial_hint)
            .filter(|(_, (_, debug))| *debug == to_debug)
            .map(|(parsed, (hint, debug))| {
                hint(debug, &parsed.origin().ascii_serialization(), method)
            });
        reporting.reporter.warn(
            sysevent::REQUEST_DENIED,
            format!(
                "{}|{method}|{scheme}|{host}|{port}|{}",
                reporting.policy,
                denied_by.as_str()
            ),
            json!({
                "session_id": reporting.session_id,
                "method": method,
                "url": super::steps::scrub_str(url, &self.secrets()),
                "scheme": scheme,
                "host": host,
                "port": port,
                "resource_type": resource_type,
                "denied_by": denied_by,
                "app_toml": hint,
            }),
        );
    }

    /// Requests denied since the last call, as `METHOD URL`.
    pub fn take_denied_requests(&self) -> Vec<String> {
        std::mem::take(&mut self.inner.lock().expect("log").denied_requests)
            .into_iter()
            .collect()
    }

    /// Connections denied since the last call, as `host:port`.
    pub fn take_denied_hosts(&self) -> Vec<String> {
        std::mem::take(&mut self.inner.lock().expect("log").denied_hosts)
            .into_iter()
            .collect()
    }

    /// Entries after `after`, and how many older ones were dropped.
    pub fn entries(&self, after: Option<u64>) -> (Vec<Entry>, u64) {
        let inner = self.inner.lock().expect("log");
        let dropped = inner.entries.front().map_or(inner.next, |first| first.seq);
        let entries = inner
            .entries
            .iter()
            .filter(|entry| after.is_none_or(|after| entry.seq > after))
            .cloned()
            .collect();
        (entries, dropped)
    }
}

fn truncate(url: &str) -> String {
    match url.char_indices().nth(MAX_URL) {
        Some((end, _)) => format!("{}…", &url[..end]),
        None => url.to_owned(),
    }
}

fn rfc3339<S: serde::Serializer>(at: &SystemTime, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&super::timestamp(*at))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_newest_entries_and_counts_dropped_ones() {
        let log = Log::default();
        for i in 0..MAX_ENTRIES + 3 {
            log.request("GET", &format!("https://a.com/{i}"), None, None);
        }
        let (entries, dropped) = log.entries(None);
        assert_eq!(entries.len(), MAX_ENTRIES);
        assert_eq!(dropped, 3);
        assert_eq!(entries[0].seq, 3);
        let (after, _) = log.entries(Some(MAX_ENTRIES as u64));
        assert_eq!(after.len(), 2);
    }

    #[test]
    fn denials_are_logged_and_taken_once() {
        let log = Log::default();
        log.request(
            "POST",
            "https://a.com/x",
            Some("Fetch"),
            Some(DeniedBy::Request),
        );
        log.request("GET", "https://a.com/", Some("Document"), None);
        log.connection_denied("b.com", 443, DeniedBy::Host);
        assert_eq!(log.take_denied_requests(), ["POST https://a.com/x"]);
        assert!(log.take_denied_requests().is_empty());
        assert_eq!(log.take_denied_hosts(), ["b.com:443"]);
        let value = serde_json::to_value(log.entries(None).0).unwrap();
        assert_eq!(value[0]["kind"], "request");
        assert_eq!(value[0]["denied_by"], "request");
        assert_eq!(value[0]["resource_type"], "Fetch");
        assert!(value[1].get("denied_by").is_none());
        assert_eq!(value[2]["kind"], "connection_denied");
        assert!(value[2]["at"].as_str().unwrap().ends_with('Z'));
    }

    #[test]
    fn long_urls_are_cut() {
        let url = format!("data:text/plain,{}", "x".repeat(5000));
        assert_eq!(truncate(&url).chars().count(), MAX_URL + 1);
    }
}
