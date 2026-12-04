//! Host-side HTTP forwarding for debug sessions.
use crate::{DeniedBy, Log, Rules};
use anyhow::{Context as _, Result, bail, ensure};
use bytes::Bytes;
use http_body_util::{BodyExt as _, combinators::BoxBody};
use hyper::{Method, Request, Response, StatusCode, body::Incoming, header};
use hyper_util::rt::TokioIo;
use std::{net::Ipv4Addr, time::Duration};
use tokio::{net::TcpStream, task::JoinSet, time::timeout};
use url::{Position, Url};

impl Rules {
    /// Validates and forwards a plaintext HTTP request to the session's configured debug listener.
    pub async fn proxy_debug_http(
        &self,
        request: Request<Incoming>,
        log: &Log,
    ) -> Result<Response<BoxBody<Bytes, hyper::Error>>> {
        let (mut parts, body) = request.into_parts();
        ensure!(
            self.is_debug()
                && parts.method != Method::CONNECT
                && parts.uri.scheme_str() == Some("http")
                && !parts.headers.contains_key(header::UPGRADE),
            "Debug sessions accept only absolute HTTP requests without upgrades"
        );
        let url = Url::parse(&parts.uri.to_string())?;
        ensure!(
            url.username().is_empty() && url.password().is_none() && url.fragment().is_none(),
            "Invalid debug request URL"
        );
        let method = parts.method.as_str();
        let verdict = self.check_request(method, &url, false).and_then(|()| {
            // Some handlers decode escapes after a path has matched the policy.
            if url.path().as_bytes().windows(3).any(|escape| {
                escape[0] == b'%'
                    && [b"2f", b"5c", b"25"]
                        .iter()
                        .any(|encoded| escape[1..].eq_ignore_ascii_case(*encoded))
            }) {
                Err(DeniedBy::Request)
            } else {
                Ok(())
            }
        });
        if let Err(denied) = verdict {
            log.request(method, &url[..Position::AfterPath], None, Some(denied));
            bail!("Debug request denied");
        }

        // Forward the same normalized path that was authorized, preserving its query.
        parts.uri = url[Position::BeforePath..Position::AfterQuery].parse()?;
        strip_hop_headers(&mut parts.headers);
        parts.headers.insert(
            header::HOST,
            url[Position::BeforeHost..Position::AfterPort].parse()?,
        );
        let port = url.port_or_known_default().context("Missing debug port")?;
        let upstream = timeout(
            Duration::from_secs(10),
            TcpStream::connect((Ipv4Addr::LOCALHOST, port)),
        )
        .await??;
        let (mut sender, connection) =
            hyper::client::conn::http1::handshake(TokioIo::new(upstream)).await?;
        let mut driver = JoinSet::new();
        driver.spawn(connection);
        let response = sender
            .send_request(Request::from_parts(parts, body))
            .await?;
        ensure!(
            response.status() != StatusCode::SWITCHING_PROTOCOLS,
            "Debug listener attempted a protocol upgrade"
        );
        let (mut parts, body) = response.into_parts();
        strip_hop_headers(&mut parts.headers);
        // Dropping the response body also stops the upstream connection.
        let body = body.map_frame(move |frame| {
            let _ = &driver;
            frame
        });
        Ok(Response::from_parts(parts, body.boxed()))
    }
}

pub fn strip_hop_headers(headers: &mut header::HeaderMap) {
    let nominated: Vec<_> = headers
        .get_all(header::CONNECTION)
        .iter()
        .flat_map(|value| value.as_bytes().split(|byte| *byte == b','))
        .filter_map(|name| header::HeaderName::from_bytes(name.trim_ascii()).ok())
        .collect();
    for name in nominated {
        headers.remove(name);
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-connection",
        "proxy-authorization",
        "proxy-authenticate",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::AllowedHost;
    use http_body_util::{Empty, Full};
    use hyper::service::service_fn;
    use std::{convert::Infallible, sync::Arc};
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::{TcpListener, UnixStream},
    };

    #[tokio::test]
    async fn debug_proxy_checks_http_before_connecting() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let origin = format!("http://127.0.0.1:{port}");
        let entry = AllowedHost::compile(
            &origin,
            &["GET".to_owned()],
            Some(&format!(r"^GET {}/ui/", origin.replace('.', r"\."))),
        )
        .unwrap();
        let rules = Arc::new(Rules::new(Arc::new(vec![entry]), true, Some(port)));
        let upstream = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let service = service_fn(|request: Request<Incoming>| async move {
                assert_eq!(request.method(), Method::GET);
                assert_eq!(request.uri(), "/ui/index?theme=dark");
                let mut response = Response::new(Full::new(Bytes::from_static(b"debug page")));
                response
                    .headers_mut()
                    .insert(header::CONNECTION, "close".parse().unwrap());
                Ok::<_, Infallible>(response)
            });
            hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await
                .unwrap();
        });

        for (request_line, headers) in [
            (format!("POST {origin}/ui/index"), ""),
            (format!("OPTIONS {origin}/ui/index"), ""),
            (format!("GET {origin}/other"), ""),
            (format!("GET {origin}/ui/%2Findex"), ""),
            (format!("GET http://example.invalid:{port}/ui/index"), ""),
            (format!("CONNECT 127.0.0.1:{port}"), ""),
            (
                format!("GET {origin}/ui/index"),
                "Connection: Upgrade\r\nUpgrade: websocket\r\n",
            ),
        ] {
            let response = send(Arc::clone(&rules), &request_line, headers).await;
            assert!(
                response.starts_with("HTTP/1.1 403"),
                "{request_line}: {response}"
            );
        }
        let response = send(rules, &format!("GET {origin}/ui/index?theme=dark"), "").await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.ends_with("debug page"));
        upstream.await.unwrap();
    }

    async fn send(rules: Arc<Rules>, request_line: &str, headers: &str) -> String {
        let (server, mut client) = UnixStream::pair().unwrap();
        let server = tokio::spawn(async move {
            let service = service_fn(|request| async {
                let log = Log::default();
                let response = rules
                    .proxy_debug_http(request, &log)
                    .await
                    .unwrap_or_else(|_| {
                        Response::builder()
                            .status(StatusCode::FORBIDDEN)
                            .body(Empty::new().map_err(|never| match never {}).boxed())
                            .unwrap()
                    });
                Ok::<_, Infallible>(response)
            });
            hyper::server::conn::http1::Builder::new()
                .keep_alive(false)
                .serve_connection(TokioIo::new(server), service)
                .await
                .unwrap();
        });
        client
            .write_all(
                format!("{request_line} HTTP/1.1\r\nHost: 127.0.0.1\r\n{headers}\r\n").as_bytes(),
            )
            .await
            .unwrap();
        let mut response = String::new();
        timeout(Duration::from_secs(2), client.read_to_string(&mut response))
            .await
            .unwrap()
            .unwrap();
        server.await.unwrap();
        response
    }
}
