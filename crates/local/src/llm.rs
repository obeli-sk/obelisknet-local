//! The LLM integration: what the cloud's gateway does for a custom LLM connection, forwarding to
//! any OpenAI- or Anthropic-compatible endpoint. The request field allowlists, the API rules and the
//! `default` model come from `obelisknet-llm-policy`, which the gateway uses too.
use crate::{Shutdown, stopped};
use anyhow::{Context as _, Result, ensure};
use bytes::Bytes;
use http_body_util::{BodyExt as _, Full, Limited, combinators::UnsyncBoxBody};
use hyper::{
    Method, Request, Response, StatusCode,
    body::Incoming,
    header::{self, HeaderMap, HeaderValue},
};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::{TokioExecutor, TokioIo},
};
use obelisknet_llm_policy::{self as policy, Api, Rule, Rules};
use serde::Deserialize;
use serde_json::Value;
use std::{collections::HashMap, convert::Infallible, net::SocketAddr, sync::Arc, time::Duration};
use tokio::task::JoinSet;

/// The cloud's limits.
const MAX_REQUEST_BYTES: usize = 8 * 1024 * 1024;
const MAX_MODEL_LIST_BYTES: usize = 16 * 1024 * 1024;
/// The cloud's wait for a model list.
const MODELS_TIMEOUT: Duration = Duration::from_secs(30);
/// Wait for a provider's response headers. The cloud waits 300 s between reads; local endpoints
/// such as agent-backed-llm-server may answer a whole agent turn at once.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(clap::Args, Clone)]
#[group(id = "llm")]
pub struct Args {
    /// Where the LLM integration listens; the app's variable is this URL with `/v1`, as the
    /// cloud's `http://127.0.0.1:9190/v1`.
    #[arg(
        long,
        env = "OBELISKNET_LOCAL_LLM_LISTEN",
        default_value = "127.0.0.1:9190"
    )]
    llm_listen: SocketAddr,
    /// The endpoint requests go to, including its version path, as a custom LLM connection's
    /// base URL: e.g. https://openrouter.ai/api/v1 or http://127.0.0.1:11434/v1.
    #[arg(long, env = "OBELISKNET_LOCAL_LLM_BASE_URL")]
    llm_base_url: Option<String>,
    /// Bearer token for the endpoint, as a custom LLM connection's key.
    #[arg(
        long,
        env = "OBELISKNET_LOCAL_LLM_API_KEY",
        hide_env_values = true,
        default_value = ""
    )]
    llm_api_key: String,
    /// Model used for requests naming the model `default`, listed first in /v1/models, as an
    /// account's default model.
    #[arg(long, env = "OBELISKNET_LOCAL_LLM_DEFAULT_MODEL")]
    llm_default_model: Option<String>,
    /// Rules adding `obelisk_apis` to each listed model, replacing the cloud's defaults as a custom
    /// LLM connection's API rules do: a JSON list of `{"api", "pattern"}`, the first match preferred,
    /// e.g. `[{"api":"openai_chat","pattern":".*"}]`.
    #[arg(long, env = "OBELISKNET_LOCAL_LLM_API_RULES")]
    llm_api_rules: Option<String>,
}

type Body = UnsyncBoxBody<Bytes, Box<dyn std::error::Error + Send + Sync>>;
type HttpClient = Client<hyper_rustls::HttpsConnector<HttpConnector>, Full<Bytes>>;

struct Gateway {
    http: HttpClient,
    /// None answers every request with 503, so apps that do not call the LLM still run.
    base_url: Option<String>,
    key: String,
    default_model: Option<String>,
    rules: Rules,
}

/// Serves the LLM integration until `shutdown`.
pub async fn run(args: Args, shutdown: Shutdown) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(args.llm_listen)
        .await
        .with_context(|| format!("Cannot listen on {}", args.llm_listen))?;
    serve(args, listener, shutdown).await
}

async fn serve(
    args: Args,
    listener: tokio::net::TcpListener,
    mut shutdown: Shutdown,
) -> Result<()> {
    let base_url = args.llm_base_url.as_deref().map(base_url).transpose()?;
    let rules = match &args.llm_api_rules {
        Some(json) => serde_json::from_str::<Vec<Rule>>(json).context(
            "OBELISKNET_LOCAL_LLM_API_RULES must be a JSON list of {\"api\", \"pattern\"}",
        )?,
        None => policy::default_rules(),
    };
    let rules = Rules::compile(&rules).map_err(|reason| anyhow::anyhow!("API rules: {reason}"))?;
    let gateway = Arc::new(Gateway {
        http: http_client()?,
        base_url,
        key: args.llm_api_key,
        default_model: args.llm_default_model,
        rules,
    });
    match &gateway.base_url {
        Some(base_url) => tracing::info!(
            "Serving the LLM integration on http://{}/v1 for {base_url}",
            args.llm_listen
        ),
        None => tracing::warn!(
            "Serving the LLM integration on http://{}/v1 without an endpoint: set \
             OBELISKNET_LOCAL_LLM_BASE_URL or --llm-base-url, or LLM requests fail",
            args.llm_listen
        ),
    }
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            () = stopped(&mut shutdown) => return Ok(()),
            Some(_) = connections.join_next() => {}
            accepted = listener.accept() => {
                let stream = match accepted {
                    Ok((stream, _)) => stream,
                    Err(err) => {
                        tracing::warn!("LLM integration: {err}");
                        continue;
                    }
                };
                let gateway = Arc::clone(&gateway);
                connections.spawn(async move {
                    let service = hyper::service::service_fn(move |request| {
                        let gateway = Arc::clone(&gateway);
                        async move { Ok::<_, Infallible>(gateway.dispatch(request).await) }
                    });
                    if let Err(err) = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await
                    {
                        tracing::debug!("LLM integration connection: {err}");
                    }
                });
            }
        }
    }
}

/// `input` without a trailing slash; plain HTTP is allowed, unlike in the cloud, for endpoints on
/// this machine.
fn base_url(input: &str) -> Result<String> {
    let trimmed = input.trim().trim_end_matches('/');
    let url =
        url::Url::parse(trimmed).with_context(|| format!("Invalid LLM base URL `{input}`"))?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "The LLM base URL must be http(s) without credentials, query or fragment, e.g. https://openrouter.ai/api/v1"
    );
    Ok(trimmed.to_owned())
}

fn http_client() -> Result<HttpClient> {
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    // The cloud gateway's provider; deprecated since rustls 0.23.48 for lacking post-quantum
    // key exchange.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let mut http = HttpConnector::new();
    http.enforce_http(false);
    http.set_connect_timeout(Some(Duration::from_secs(10)));
    let https = hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config(tls)
        .https_or_http()
        .enable_http1()
        .wrap_connector(http);
    Ok(Client::builder(TokioExecutor::new())
        .pool_idle_timeout(Duration::from_secs(30))
        .build(https))
}

impl Gateway {
    async fn dispatch(&self, request: Request<Incoming>) -> Response<Body> {
        let method = request.method().clone();
        let path = request.uri().path().to_owned();
        // The cloud's proxy also requires Obelisk-Int-Execution-Id, which Obelisk adds for every
        // integration origin the cloud lists in server.toml. Nothing here uses it, so a local
        // server.toml need not list this origin.
        let response = if self.base_url.is_none() {
            error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "obelisknet-local has no LLM endpoint: set OBELISKNET_LOCAL_LLM_BASE_URL",
            )
        } else {
            match (method.clone(), path.as_str()) {
                (Method::GET, "/v1/models") => self.list_models().await,
                (Method::POST, "/v1/chat/completions") => {
                    self.generate(Api::ChatCompletions, request).await
                }
                (Method::POST, "/v1/responses") => self.generate(Api::Responses, request).await,
                (Method::POST, "/v1/messages") => self.generate(Api::Messages, request).await,
                _ => error(StatusCode::NOT_FOUND, "invalid_request_error", "Not found"),
            }
        };
        tracing::info!(%method, path, status = response.status().as_u16(), "LLM request");
        response
    }

    /// Sends a request to `path` under the base URL with the configured key.
    async fn send(
        &self,
        method: Method,
        path: &str,
        headers: HeaderMap,
        body: Bytes,
        timeout: Duration,
    ) -> Result<Response<Incoming>> {
        let mut request = Request::builder()
            .method(method)
            .uri(format!(
                "{}{path}",
                self.base_url.as_deref().unwrap_or_default()
            ))
            .header(header::USER_AGENT, "obelisknet-local");
        if let Some(target) = request.headers_mut() {
            target.extend(headers);
            if !self.key.is_empty() {
                target.insert(
                    header::AUTHORIZATION,
                    HeaderValue::try_from(format!("Bearer {}", self.key))?,
                );
            }
        }
        let request = request.body(Full::new(body))?;
        Ok(tokio::time::timeout(timeout, self.http.request(request))
            .await
            .context("Timed out")??)
    }

    async fn list_models(&self) -> Response<Body> {
        let started = tokio::time::Instant::now();
        let response = match self
            .send(
                Method::GET,
                "/models",
                HeaderMap::new(),
                Bytes::new(),
                MODELS_TIMEOUT,
            )
            .await
        {
            Ok(response) => response,
            Err(e) => {
                tracing::error!("LLM provider model list failed: {e:#}");
                return unreachable();
            }
        };
        let status = response.status();
        let mut forwarded = Response::builder().status(status.as_u16());
        if let Some(content_type) = response.headers().get(header::CONTENT_TYPE) {
            forwarded = forwarded.header(header::CONTENT_TYPE, content_type);
        }
        // As the cloud: a successful list gets `obelisk_apis` and the `default` entry; an
        // unexpected shape is forwarded unchanged.
        let body = if status.is_success() {
            let read = Limited::new(response.into_body(), MAX_MODEL_LIST_BYTES).collect();
            let body = match tokio::time::timeout_at(started + MODELS_TIMEOUT, read).await {
                Ok(Ok(body)) => body.to_bytes(),
                Ok(Err(e)) => {
                    tracing::error!("LLM provider model list unreadable: {e:#}");
                    return bad_gateway("LLM provider model list unreadable");
                }
                Err(_) => return bad_gateway("LLM provider model list timed out"),
            };
            let body = self.rules.annotate(&body).unwrap_or_else(|| body.to_vec());
            let body = match &self.default_model {
                Some(model) => {
                    policy::insert_default(&body, model, Some(&self.rules)).unwrap_or(body)
                }
                None => body,
            };
            full(Bytes::from(body))
        } else {
            stream(response)
        };
        forwarded
            .body(body)
            .unwrap_or_else(|_| status_only(StatusCode::BAD_GATEWAY))
    }

    /// Forwards a chat-completions, responses or messages request after checking its fields.
    async fn generate(&self, api: Api, request: Request<Incoming>) -> Response<Body> {
        let accept = request.headers().get(header::ACCEPT).cloned();
        let anthropic: Vec<_> = ["anthropic-version", "anthropic-beta"]
            .into_iter()
            .filter_map(|name| Some((name, request.headers().get(name)?.clone())))
            .collect();
        let Ok(body) = Limited::new(request.into_body(), MAX_REQUEST_BYTES)
            .collect()
            .await
            .map(|body| body.to_bytes())
        else {
            return error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "invalid_request_error",
                "Request body too large",
            );
        };
        #[derive(Deserialize)]
        struct ModelField {
            model: String,
            #[serde(flatten)]
            parameters: HashMap<String, Value>,
        }
        let Ok(ModelField { model, parameters }) = serde_json::from_slice(&body) else {
            return error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "Request body must be a JSON object with a `model`",
            );
        };
        if let Some(field) = parameters.keys().find(|field| !api.allows(field)) {
            return error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                &format!("Unsupported request field: `{field}`"),
            );
        }
        let body = match &self.default_model {
            Some(default) if model == policy::DEFAULT => match policy::with_model(&body, default) {
                Some(replaced) => Bytes::from(replaced),
                None => {
                    return error(
                        StatusCode::BAD_REQUEST,
                        "invalid_request_error",
                        "Request body must have one `model`",
                    );
                }
            },
            _ => body,
        };
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        if let Some(accept) = accept {
            headers.insert(header::ACCEPT, accept);
        }
        for (name, value) in anthropic {
            headers.insert(name, value);
        }
        let response = match self
            .send(Method::POST, api.path(), headers, body, RESPONSE_TIMEOUT)
            .await
        {
            Ok(response) => response,
            Err(e) => {
                tracing::error!("LLM provider request failed: {e:#}");
                return unreachable();
            }
        };
        let mut forwarded = Response::builder().status(response.status().as_u16());
        for (name, value) in response.headers() {
            if name == header::CONTENT_TYPE
                || name == header::RETRY_AFTER
                || name.as_str().starts_with("x-ratelimit-")
                || name.as_str().starts_with("anthropic-ratelimit-")
            {
                forwarded = forwarded.header(name, value);
            }
        }
        forwarded
            .header(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))
            .body(stream(response))
            .unwrap_or_else(|_| status_only(StatusCode::BAD_GATEWAY))
    }
}

fn stream(response: Response<Incoming>) -> Body {
    response
        .into_body()
        .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)
        .boxed_unsync()
}

fn full(bytes: Bytes) -> Body {
    Full::new(bytes)
        .map_err(|never| match never {})
        .boxed_unsync()
}

fn status_only(status: StatusCode) -> Response<Body> {
    let mut response = Response::new(full(Bytes::new()));
    *response.status_mut() = status;
    response
}

/// OpenAI-shaped error body, as the cloud's.
fn error(status: StatusCode, kind: &str, message: &str) -> Response<Body> {
    let body =
        serde_json::json!({"error": {"message": message, "type": kind, "code": status.as_u16()}});
    let mut response = Response::new(full(Bytes::from(body.to_string())));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

fn bad_gateway(message: &str) -> Response<Body> {
    error(StatusCode::BAD_GATEWAY, "server_error", message)
}

fn unreachable() -> Response<Body> {
    bad_gateway("LLM provider unreachable")
}

#[cfg(test)]
mod tests {
    use super::*;
    use obelisknet_lightpanda_policy::EXECUTION_ID_HEADER;
    use serde_json::json;
    use std::sync::Mutex;

    const EXECUTION_ID: &str = "E_01KC0000000000000000000000";

    /// A provider that records each request and answers with its path.
    async fn provider() -> (String, Arc<Mutex<Vec<(String, HeaderMap, Bytes)>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let seen = Arc::clone(&recorded);
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(move |request: Request<Incoming>| {
                        let seen = Arc::clone(&seen);
                        async move {
                            let path = request.uri().path().to_owned();
                            let headers = request.headers().clone();
                            let body = request.into_body().collect().await.unwrap().to_bytes();
                            seen.lock().unwrap().push((path.clone(), headers, body));
                            let body = if path.ends_with("/models") {
                                r#"{"object":"list","data":[{"id":"m1","name":"M1"}]}"#.to_owned()
                            } else {
                                format!(r#"{{"path":"{path}"}}"#)
                            };
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .header(header::CONTENT_TYPE, "application/json")
                                    .header("x-ratelimit-remaining", "9")
                                    .header("set-cookie", "a=b")
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        (format!("http://{addr}/v1"), seen)
    }

    async fn gateway(
        default_model: Option<&str>,
    ) -> (String, Arc<Mutex<Vec<(String, HeaderMap, Bytes)>>>) {
        let (upstream, seen) = provider().await;
        (serve(Some(upstream), default_model).await, seen)
    }

    async fn serve(upstream: Option<String>, default_model: Option<&str>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let args = Args {
            llm_listen: addr,
            llm_base_url: upstream,
            llm_api_key: "sk-local".into(),
            llm_default_model: default_model.map(str::to_owned),
            llm_api_rules: None,
        };
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            let _stop = stop;
            super::serve(args, listener, shutdown).await.unwrap();
        });
        for _ in 0..100 {
            if tokio::net::TcpStream::connect(addr).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn without_an_endpoint_requests_fail_but_the_integration_runs() {
        let url = serve(None, None).await;
        let response = reqwest::get(format!("{url}/v1/models")).await.unwrap();
        assert_eq!(response.status(), 503);
    }

    #[tokio::test]
    async fn forwards_allowed_requests_with_the_configured_key() {
        let (url, seen) = gateway(None).await;
        let client = reqwest::Client::new();
        let response = client
            .post(format!("{url}/v1/chat/completions"))
            .header(EXECUTION_ID_HEADER, EXECUTION_ID)
            .header(header::AUTHORIZATION, "Bearer from-the-app")
            .body(r#"{"model":"m1","messages":[]}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["x-ratelimit-remaining"], "9");
        assert!(response.headers().get("set-cookie").is_none());
        assert_eq!(
            response.text().await.unwrap(),
            r#"{"path":"/v1/chat/completions"}"#
        );
        let (path, headers, body) = seen.lock().unwrap().pop().unwrap();
        assert_eq!(path, "/v1/chat/completions");
        assert_eq!(headers[header::AUTHORIZATION], "Bearer sk-local");
        assert!(headers.get(EXECUTION_ID_HEADER).is_none());
        assert_eq!(body, r#"{"model":"m1","messages":[]}"#);
    }

    #[tokio::test]
    async fn refuses_what_the_cloud_refuses() {
        let (url, seen) = gateway(None).await;
        let client = reqwest::Client::new();
        let post = |path: &str, body: &'static str| {
            client
                .post(format!("{url}{path}"))
                .header(EXECUTION_ID_HEADER, EXECUTION_ID)
                .body(body)
        };
        let field = post("/v1/messages", r#"{"model":"m1","mcp_servers":[]}"#);
        assert_eq!(field.send().await.unwrap().status(), 400);
        let unknown = post("/v1/embeddings", r#"{"model":"m1"}"#);
        assert_eq!(unknown.send().await.unwrap().status(), 404);
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn default_model_is_listed_and_replaced() {
        let (url, seen) = gateway(Some("m1")).await;
        let client = reqwest::Client::new();
        let models: Value = client
            .get(format!("{url}/v1/models"))
            .header(EXECUTION_ID_HEADER, EXECUTION_ID)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(models["data"][0]["id"], "default");
        assert_eq!(models["data"][0]["name"], "M1 (default)");
        assert_eq!(models["data"][0]["obelisk_model"], "m1");
        assert_eq!(models["data"][1]["id"], "m1");
        // The cloud's default API rules.
        assert_eq!(models["data"][0]["obelisk_apis"], json!(["openai_chat"]));
        assert_eq!(models["data"][1]["obelisk_apis"], json!(["openai_chat"]));
        let response = client
            .post(format!("{url}/v1/responses"))
            .header(EXECUTION_ID_HEADER, EXECUTION_ID)
            .body(r#"{"model": "default", "input":"hi"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let (_, _, body) = seen.lock().unwrap().pop().unwrap();
        assert_eq!(body, r#"{"model": "m1", "input":"hi"}"#);
    }

    #[test]
    fn base_url_keeps_the_version_path() {
        assert_eq!(
            base_url("https://openrouter.ai/api/v1/").unwrap(),
            "https://openrouter.ai/api/v1"
        );
        assert!(base_url("http://user:pw@127.0.0.1/v1").is_err());
        assert!(base_url("ftp://x/v1").is_err());
    }
}
