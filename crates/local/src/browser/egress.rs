//! Proxies browser requests from a session's socket: a Unix socket into the Bubblewrap sandbox,
//! or a loopback port that only the session's Seatbelt sandbox may reach.
use anyhow::{Context as _, Result, bail, ensure};
use bytes::Bytes;
use http_body_util::{BodyExt as _, Empty, combinators::BoxBody};
use hyper::{Method, Request, Response, StatusCode, body::Incoming, header, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use obelisknet_lightpanda::{DeniedBy, Log, Rules, policy::Scheme, strip_hop_headers};
use std::{
    convert::Infallible,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream, UnixListener},
    sync::mpsc,
    task::JoinSet,
    time::timeout,
};
use url::{Position, Url};

pub const MAX_CONNECTIONS: usize = 64;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

struct Proxy {
    rules: Arc<Rules>,
    log: Arc<Log>,
}

/// A session's listening socket.
pub trait Listener {
    type Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static;
    fn accept(&self) -> impl Future<Output = std::io::Result<Self::Stream>> + Send;
}

impl Listener for UnixListener {
    type Stream = tokio::net::UnixStream;
    async fn accept(&self) -> std::io::Result<Self::Stream> {
        Ok(UnixListener::accept(self).await?.0)
    }
}

impl Listener for TcpListener {
    type Stream = TcpStream;
    async fn accept(&self) -> std::io::Result<Self::Stream> {
        Ok(TcpListener::accept(self).await?.0)
    }
}

pub async fn serve(listener: impl Listener, rules: Arc<Rules>, log: Arc<Log>) -> Result<()> {
    let proxy = Arc::new(Proxy { rules, log });
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept(), if connections.len() < MAX_CONNECTIONS => {
                let stream = accepted?;
                connections.spawn(Arc::clone(&proxy).connection(stream));
            }
            _ = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

type Tunnel = (hyper::upgrade::OnUpgrade, TcpStream);
type Reply = Response<BoxBody<Bytes, hyper::Error>>;

impl Proxy {
    async fn connection(
        self: Arc<Self>,
        stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    ) {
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
        if self.rules.is_debug() {
            return self.rules.proxy_debug_http(request, &self.log).await;
        }
        if request.method() == Method::CONNECT {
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
            let upstream = self.connect_public(Scheme::Https, host, port).await?;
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
        if let Err(denied) = self.rules.request_allowed(parts.method.as_str(), &url) {
            self.log.request(
                parts.method.as_str(),
                &url[..Position::AfterPath],
                None,
                Some(denied),
            );
            bail!("Request denied");
        }
        let upstream = self.connect_public(Scheme::Http, host, port).await?;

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

    async fn connect_public(&self, scheme: Scheme, host: &str, port: u16) -> Result<TcpStream> {
        if !self.rules.host_allowed(scheme, host, port) {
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
