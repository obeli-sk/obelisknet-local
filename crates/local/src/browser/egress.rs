//! Proxies browser requests from a session's Unix socket in the host network namespace.
use anyhow::{Context as _, Result, bail, ensure};
use bytes::Bytes;
use http_body_util::{BodyExt as _, Empty, combinators::BoxBody};
use hyper::{Method, Request, Response, StatusCode, body::Incoming, header, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use obelisknet_lightpanda::{
    DebugSettings, DeniedBy, Log, Rules,
    policy::{AllowedHost, DEBUG_HOSTS, Scheme},
};
use std::{
    convert::Infallible,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::{TcpStream, UnixListener, UnixStream},
    sync::mpsc,
    task::JoinSet,
    time::timeout,
};
use url::{Position, Url};

pub const MAX_CONNECTIONS: usize = 64;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub enum Policy {
    Normal(Arc<Rules>),
    Debug(Arc<DebugTarget>),
}

pub struct DebugTarget {
    port: u16,
    allowed: Vec<AllowedHost>,
}

impl DebugTarget {
    pub fn new(settings: &DebugSettings) -> Result<Self> {
        Ok(Self {
            port: settings.port,
            allowed: settings
                .allowed_host
                .iter()
                .map(|entry| entry.compile())
                .collect::<Result<_>>()?,
        })
    }

    fn allows(&self, method: &Method, url: &Url) -> bool {
        // A debug route may decode escapes after the proxy checks its prefix.
        let ambiguous = url.path().as_bytes().windows(3).any(|escape| {
            escape[0] == b'%'
                && [b"2f", b"5c", b"25"]
                    .iter()
                    .any(|encoded| escape[1..].eq_ignore_ascii_case(*encoded))
        });
        !ambiguous
            && url.host_str().is_some_and(|host| {
                DEBUG_HOSTS.contains(&host)
                    && url.port_or_known_default() == Some(self.port)
                    && self.allowed.iter().any(|entry| {
                        entry.allows(
                            method.as_str(),
                            Scheme::Http,
                            host,
                            self.port,
                            &url[..Position::AfterPath],
                        )
                    })
            })
    }
}

struct Proxy {
    policy: Policy,
    log: Arc<Log>,
}

pub async fn serve(listener: UnixListener, policy: Policy, log: Arc<Log>) -> Result<()> {
    let proxy = Arc::new(Proxy { policy, log });
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept(), if connections.len() < MAX_CONNECTIONS => {
                let (stream, _) = accepted?;
                connections.spawn(Arc::clone(&proxy).connection(stream));
            }
            _ = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

type Tunnel = (hyper::upgrade::OnUpgrade, TcpStream);
type Reply = Response<BoxBody<Bytes, hyper::Error>>;

impl Proxy {
    async fn connection(self: Arc<Self>, stream: UnixStream) {
        let (tunnel, mut upgraded) = mpsc::channel::<Tunnel>(1);
        let service = service_fn(|request| async {
            let reply = self.handle(request, &tunnel).await;
            Ok::<_, Infallible>(reply.unwrap_or_else(|_| status(StatusCode::FORBIDDEN)))
        });
        let _ = hyper::server::conn::http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(CONNECT_TIMEOUT)
            .keep_alive(false)
            .serve_connection(TokioIo::new(stream), service)
            .with_upgrades()
            .await;
        if let Ok((upgrade, mut upstream)) = upgraded.try_recv()
            && let Ok(stream) = upgrade.await
        {
            let _ = tokio::io::copy_bidirectional(&mut TokioIo::new(stream), &mut upstream).await;
        }
    }

    async fn handle(
        &self,
        request: Request<Incoming>,
        tunnel: &mpsc::Sender<Tunnel>,
    ) -> Result<Reply> {
        if request.method() == Method::CONNECT {
            let Policy::Normal(rules) = &self.policy else {
                bail!("Debug sessions accept only HTTP requests");
            };
            let authority = request
                .uri()
                .authority()
                .context("Missing CONNECT authority")?;
            let port = authority.port_u16().context("Missing CONNECT port")?;
            let host = authority.host();
            ensure!(
                request.uri().scheme().is_none() && request.uri().path().is_empty(),
                "Invalid CONNECT target"
            );
            let upstream = self
                .connect_public(rules, Scheme::Https, host, port)
                .await?;
            tunnel.try_send((hyper::upgrade::on(request), upstream))?;
            return Ok(status(StatusCode::OK));
        }

        let (mut parts, body) = request.into_parts();
        ensure!(
            parts.uri.scheme_str() == Some("http") && !parts.headers.contains_key(header::UPGRADE),
            "Expected an HTTP request without an upgrade"
        );
        let url = Url::parse(&parts.uri.to_string())?;
        ensure!(
            url.username().is_empty() && url.password().is_none() && url.fragment().is_none(),
            "Invalid HTTP target"
        );
        let host = url.host_str().context("Missing HTTP host")?;
        let port = url.port_or_known_default().context("Missing HTTP port")?;
        let upstream = match &self.policy {
            Policy::Normal(rules) => {
                if let Err(denied) = rules.request_allowed(parts.method.as_str(), &url) {
                    self.log.request(
                        parts.method.as_str(),
                        &url[..Position::AfterPath],
                        None,
                        Some(denied),
                    );
                    bail!("Request denied");
                }
                self.connect_public(rules, Scheme::Http, host, port).await?
            }
            Policy::Debug(target) => {
                if !target.allows(&parts.method, &url) {
                    self.log.request(
                        parts.method.as_str(),
                        &url[..Position::AfterPath],
                        None,
                        Some(DeniedBy::Request),
                    );
                    bail!("Debug request denied");
                }
                timeout(
                    CONNECT_TIMEOUT,
                    TcpStream::connect((Ipv4Addr::LOCALHOST, target.port)),
                )
                .await??
            }
        };

        let (mut sender, connection) =
            hyper::client::conn::http1::handshake(TokioIo::new(upstream)).await?;
        let mut driver = JoinSet::new();
        driver.spawn(connection);
        parts.uri = url[Position::BeforePath..Position::AfterQuery].parse()?;
        strip_hop_headers(&mut parts.headers);
        parts.headers.insert(
            header::HOST,
            url[Position::BeforeHost..Position::AfterPort].parse()?,
        );
        let response = sender
            .send_request(Request::from_parts(parts, body))
            .await?;
        let (mut parts, body) = response.into_parts();
        strip_hop_headers(&mut parts.headers);
        // Keep the upstream connection alive while its response body is being streamed.
        let body = body.map_frame(move |frame| {
            let _ = &driver;
            frame
        });
        Ok(Response::from_parts(parts, body.boxed()))
    }

    async fn connect_public(
        &self,
        rules: &Rules,
        scheme: Scheme,
        host: &str,
        port: u16,
    ) -> Result<TcpStream> {
        if !rules.host_allowed(scheme, host, port) {
            self.log.connection_denied(host, port, DeniedBy::Host);
            bail!("Host not allowed");
        }
        timeout(CONNECT_TIMEOUT, async {
            let addresses: Vec<_> = tokio::net::lookup_host((host, port))
                .await?
                .filter(|address| is_public(address.ip()))
                .collect();
            if addresses.is_empty() {
                self.log
                    .connection_denied(host, port, DeniedBy::PrivateAddress);
                bail!("Host has no public address");
            }
            Ok(TcpStream::connect(addresses.as_slice()).await?)
        })
        .await?
    }
}

fn status(code: StatusCode) -> Reply {
    let mut response = Response::new(Empty::new().map_err(|never| match never {}).boxed());
    *response.status_mut() = code;
    response
}

fn strip_hop_headers(headers: &mut header::HeaderMap) {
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

fn is_public(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => public_v4(ip),
        IpAddr::V6(ip) => public_v6(ip),
    }
}

fn public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_documentation()
        || ip.is_multicast()
        || a == 0
        || (a == 100 && (64..128).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (b == 18 || b == 19))
        || a >= 240)
}

fn public_v6(ip: Ipv6Addr) -> bool {
    let [a, b, ..] = ip.segments();
    (a & 0xe000) == 0x2000
        && !(a == 0x2001 && (b < 0x0200 || b == 0x0db8))
        && a != 0x2002
        && !(a == 0x3fff && b < 0x1000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::Full;
    use obelisknet_lightpanda::AllowedHostEntry;
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::TcpListener,
    };

    #[tokio::test]
    async fn debug_proxy_enforces_http_policy_before_forwarding() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let origin = format!("http://127.0.0.1:{port}");
        let policy = Policy::Debug(Arc::new(
            DebugTarget::new(&DebugSettings {
                port,
                allowed_host: vec![AllowedHostEntry {
                    pattern: origin.clone(),
                    methods: vec!["GET".to_owned()],
                    request_url_regex: Some(format!(r"^GET {}/ui/", origin.replace('.', r"\."))),
                }],
            })
            .unwrap(),
        ));
        let proxy = Arc::new(Proxy {
            policy,
            log: Arc::default(),
        });
        let upstream = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let service = service_fn(|request: Request<Incoming>| async move {
                assert_eq!(request.uri(), "/ui/index?theme=dark");
                Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"debug page"))))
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
            (format!("CONNECT 127.0.0.1:{port}"), ""),
            (
                format!("GET {origin}/ui/index"),
                "Connection: Upgrade\r\nUpgrade: websocket\r\n",
            ),
        ] {
            let response = send(Arc::clone(&proxy), &request_line, headers).await;
            assert!(
                response.starts_with("HTTP/1.1 403"),
                "{request_line}: {response}"
            );
        }
        let response = send(proxy, &format!("GET {origin}/ui/index?theme=dark"), "").await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.ends_with("debug page"));
        upstream.await.unwrap();
    }

    async fn send(proxy: Arc<Proxy>, request_line: &str, headers: &str) -> String {
        let (server, mut client) = UnixStream::pair().unwrap();
        let server = tokio::spawn(proxy.connection(server));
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

    #[test]
    fn normal_egress_uses_public_addresses() {
        for address in [
            "127.0.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "::1",
            "::ffff:10.0.0.1",
            "fd00::1",
            "64:ff9b::a00:1",
            "2001:db8::1",
        ] {
            assert!(!is_public(address.parse().unwrap()), "{address}");
        }
        assert!(is_public("93.184.215.14".parse().unwrap()));
        assert!(is_public("2606:2800:21f:cb07::1".parse().unwrap()));
    }
}
