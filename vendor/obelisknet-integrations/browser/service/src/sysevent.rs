//! Denials reported as Obelisk system events, next to Obelisk's own `outbound_http.denied`, so
//! they show up without anyone reading the session log. Sent to the local API with the token
//! configured with [`crate::Service::set_obelisk_api`]; codes use the `ext.browser.` prefix Obelisk reserves for
//! events from outside it.
use bytes::Bytes;
use http_body_util::{BodyExt as _, Full};
use hyper::{Request, header};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

pub const REQUEST_DENIED: &str = "ext.browser.request.denied";
pub const CONNECTION_DENIED: &str = "ext.browser.connection.denied";

/// Obelisk keeps one event per code, deployment and dedupe key; this only spares it the
/// requests. Resent after a while in case the deployment changed underneath.
const RESEND_AFTER: Duration = Duration::from_secs(10 * 60);
/// Keys remembered; past this, new keys are not reported until old ones expire.
const MAX_KEYS: usize = 1000;
const TIMEOUT: Duration = Duration::from_secs(5);

struct Api {
    url: String,
    token: String,
}

pub struct Reporter {
    api: Mutex<Option<Api>>,
    sent: Mutex<HashMap<String, Instant>>,
    /// Plain HTTP to loopback; reqwest would need CA certificates even for that.
    client: Client<HttpConnector, Full<Bytes>>,
}

impl Reporter {
    pub fn new() -> Self {
        Self {
            api: Mutex::default(),
            sent: Mutex::default(),
            client: Client::builder(TokioExecutor::new()).build_http(),
        }
    }

    /// Where Obelisk's API listens (`http://127.0.0.1:5005`) and its token, set on every
    /// Obelisk start; a new Obelisk may run a different deployment, so everything is resent.
    pub fn set_api(&self, url: String, token: String) {
        *self.api.lock().expect("api") = Some(Api { url, token });
        self.sent.lock().expect("sent").clear();
    }

    /// Whether `key` should be sent now; remembers it if so.
    fn first(&self, key: &str) -> bool {
        let now = Instant::now();
        let mut sent = self.sent.lock().expect("sent");
        if sent
            .get(key)
            .is_some_and(|at| now.duration_since(*at) < RESEND_AFTER)
        {
            return false;
        }
        if sent.len() >= MAX_KEYS {
            sent.retain(|_, at| now.duration_since(*at) < RESEND_AFTER);
            if sent.len() >= MAX_KEYS {
                return false;
            }
        }
        sent.insert(key.to_owned(), now);
        true
    }

    /// Sends a warning in the background; failures are only logged.
    pub fn warn(&self, code: &'static str, dedupe_key: String, details: Value) {
        let Some((url, token)) = self.api.lock().expect("api").as_ref().map(|api| {
            (
                format!("{}/v1/admin/system-events", api.url),
                api.token.clone(),
            )
        }) else {
            tracing::debug!(code, "Obelisk API unknown, system event not sent");
            return;
        };
        if !self.first(&format!("{code}|{dedupe_key}")) {
            return;
        }
        let body = serde_json::json!({
            "code": code,
            "level": "warning",
            "dedupe_key": dedupe_key,
            "details": details,
        });
        let request = Request::post(url)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from(body.to_string())));
        let request = match request {
            Ok(request) => request,
            Err(err) => {
                tracing::warn!(code, "Cannot build a system event request: {err}");
                return;
            }
        };
        let client = self.client.clone();
        tokio::spawn(async move {
            match tokio::time::timeout(TIMEOUT, client.request(request)).await {
                Ok(Ok(response)) if response.status().is_success() => {}
                Ok(Ok(response)) => {
                    let status = response.status();
                    let body = tokio::time::timeout(TIMEOUT, response.into_body().collect())
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .map(|body| String::from_utf8_lossy(&body.to_bytes()).into_owned())
                        .unwrap_or_default();
                    tracing::warn!(code, %status, body, "Obelisk refused a system event");
                }
                Ok(Err(err)) => tracing::warn!(code, "Cannot send a system event: {err}"),
                Err(_) => tracing::warn!(code, "Sending a system event timed out"),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_sent_once_until_the_api_changes() {
        let reporter = Reporter::new();
        assert!(reporter.first("a"));
        assert!(!reporter.first("a"));
        assert!(reporter.first("b"));
        reporter.set_api("http://127.0.0.1:1".to_owned(), "t".to_owned());
        assert!(reporter.first("a"));
    }
}
