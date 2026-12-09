//! The browser integration with a sandbox and per-session egress proxy: rootless Bubblewrap on
//! Linux, Seatbelt on macOS, or no sandbox with `--unsandboxed`.
mod egress;
mod process;
#[cfg(target_os = "linux")]
pub mod sandbox;
#[cfg(target_os = "macos")]
mod seatbelt;
mod unsandboxed;
#[cfg(target_os = "macos")]
use seatbelt as sandbox;

use crate::{Files, Shutdown, stopped};
use process::CDP_SOCKET;

use anyhow::{Context as _, Result, ensure};
use obelisknet_lightpanda::{
    Config, EndReason, Launcher, Process, Service, Settings, Spawn, Spawner,
};
use obelisknet_lightpanda_app_toml::{self as app_toml, DEBUG_SERVER};
use std::{
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tempfile::TempDir;
use tokio::{process::Child, task::JoinSet};

/// How often app.toml is checked for changes.
const RELOAD: Duration = Duration::from_secs(1);
#[derive(clap::Args, Clone)]
#[group(id = "browser")]
pub struct Args {
    /// Where the browser listens, the cloud's `BROWSER_URL`.
    #[arg(
        long,
        env = "OBELISKNET_LOCAL_BROWSER_LISTEN",
        default_value = "127.0.0.1:9195"
    )]
    browser_listen: SocketAddr,
    #[arg(long, env = "LIGHTPANDA")]
    lightpanda: Option<PathBuf>,
    /// Rootless Bubblewrap executable.
    #[cfg(target_os = "linux")]
    #[arg(long, env = "OBELISKNET_LOCAL_BWRAP", default_value = "bwrap")]
    bwrap: PathBuf,
    /// Nix runtime dependencies, as listed in a closureInfo store-paths file.
    #[cfg(target_os = "linux")]
    #[arg(long, env = "OBELISKNET_LOCAL_BROWSER_CLOSURE")]
    runtime_closure: Option<PathBuf>,
    /// CA bundle the browser trusts for HTTPS; defaults to `SSL_CERT_FILE`.
    #[arg(long, env = "LIGHTPANDA_CA_CERT")]
    ca_cert: Option<PathBuf>,
    /// Obelisk API, where denied requests are reported as system events.
    #[arg(long, env = "OBELISK_API_URL", default_value = "http://127.0.0.1:5005")]
    obelisk_api: String,
    #[arg(
        long,
        env = "OBELISK_API_TOKEN",
        hide_env_values = true,
        default_value = ""
    )]
    obelisk_api_token: String,
    /// Passes Lightpanda's own output through.
    #[arg(long)]
    browser_logs: bool,
    /// Runs Lightpanda without a sandbox, where Bubblewrap or Seatbelt cannot run. A compromised
    /// browser could then bypass its proxy and the allowed_host rules, and read your files.
    #[arg(
        long,
        env = "OBELISKNET_LOCAL_BROWSER_UNSANDBOXED",
        value_parser = clap::builder::BoolishValueParser::new(),
        default_value_t = false,
        num_args = 0..=1,
        default_missing_value = "true"
    )]
    unsandboxed: bool,
}

/// Serves the browser until `shutdown`. app.toml and server.toml are re-read when they change,
/// which ends open sessions as a cloud restart would; server.toml's `debug` http_server is what
/// debug sessions reach, as the cloud's is.
pub async fn run(args: Args, files: Files, shutdown: Shutdown) -> Result<()> {
    let lightpanda = args
        .lightpanda
        .as_deref()
        .context("Pass the Lightpanda executable in --lightpanda or LIGHTPANDA")?;
    let ca_cert = args
        .ca_cert
        .clone()
        .or_else(|| std::env::var_os("SSL_CERT_FILE").map(PathBuf::from))
        .context(
            "Pass the CA bundle for HTTPS in --ca-cert, LIGHTPANDA_CA_CERT or SSL_CERT_FILE",
        )?;
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map_or_else(|| "/tmp".into(), PathBuf::from);
    let root = tempfile::Builder::new()
        .prefix("obk-")
        .tempdir_in(runtime)
        .context("Cannot create a private browser runtime directory")?;
    let launch = if args.unsandboxed {
        tracing::warn!(
            "Lightpanda runs without a sandbox: a compromised browser could bypass the \
             allowed_host rules and read your files"
        );
        Launch::Unsandboxed(unsandboxed::Unsandboxed::new(
            lightpanda,
            &ca_cert,
            args.browser_logs,
        )?)
    } else {
        Launch::Sandboxed(sandbox(&args, lightpanda, &ca_cert).context(UNSANDBOXED_HINT)?)
    };
    let service = Service::new(
        Local {
            launch,
            // Seatbelt matches resolved paths, such as /private/tmp for /tmp on macOS.
            root: root.path().canonicalize()?,
        },
        Config {
            listen: args.browser_listen,
        },
    );
    service.set_denial_hint(app_toml::denial_hint);
    service.set_obelisk_api(args.obelisk_api.clone(), args.obelisk_api_token.clone());
    let served = watch(&args, &files, &service, shutdown).await;
    let _ = service.configure(None).await;
    served
}

const UNSANDBOXED_HINT: &str = "Cannot sandbox the browser; see the Browser section of \
    obelisknet-local's README, or pass --unsandboxed to run it without one";

#[cfg(target_os = "linux")]
fn sandbox(args: &Args, lightpanda: &Path, ca_cert: &Path) -> Result<sandbox::Sandbox> {
    sandbox::Sandbox::new(
        &args.bwrap,
        lightpanda,
        ca_cert,
        args.runtime_closure.as_deref(),
        args.browser_logs,
    )
}

#[cfg(target_os = "macos")]
fn sandbox(args: &Args, lightpanda: &Path, ca_cert: &Path) -> Result<sandbox::Sandbox> {
    sandbox::Sandbox::new(lightpanda, ca_cert, args.browser_logs)
}

/// Applies app.toml and server.toml until interrupted; a broken edit keeps the previous
/// settings.
async fn watch(
    args: &Args,
    files: &Files,
    service: &Service,
    mut shutdown: Shutdown,
) -> Result<()> {
    let mut applied: Option<(String, Option<String>)> = None;
    loop {
        let text = std::fs::read_to_string(&files.app)
            .with_context(|| format!("Cannot read {}", files.app.display()))
            .and_then(|app| Ok((app, read_optional(&files.server_config)?)));
        match text {
            Ok(text) if applied.as_ref() != Some(&text) => {
                let configured = match settings(&text.0, text.1.as_deref()) {
                    Ok(settings) => service
                        .configure(settings.as_ref())
                        .await
                        .map(|()| settings),
                    Err(err) => Err(err),
                };
                match configured {
                    Ok(Some(settings)) => tracing::info!(
                        "Serving the browser on http://{} for {} allowed_host entries{}",
                        args.browser_listen,
                        settings.allowed_host.len(),
                        settings
                            .debug
                            .as_ref()
                            .map(|debug| format!(", debug sessions on port {}", debug.port))
                            .unwrap_or_default()
                    ),
                    Ok(None) => tracing::warn!("No browser integration in {}", files.app.display()),
                    Err(err) if applied.is_none() => return Err(err),
                    Err(err) => tracing::error!("Keeping the previous settings: {err:#}"),
                }
                applied = Some(text);
            }
            Ok(_) => {}
            Err(err) if applied.is_none() => return Err(err),
            Err(err) => tracing::error!("Keeping the previous settings: {err:#}"),
        }
        tokio::select! {
            () = stopped(&mut shutdown) => return Ok(()),
            () = tokio::time::sleep(RELOAD) => {}
        }
    }
}

fn read_optional(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("Cannot read {}", path.display())),
    }
}

/// The browser integration of app.toml, checked like the cloud does when staging the app,
/// except that the cloud also fits the sessions into `cloud.memory`.
fn settings(app_toml: &str, server_toml: Option<&str>) -> Result<Option<Settings>> {
    let app: toml::Table = toml::from_str(app_toml).context("Invalid app.toml")?;
    let browser = app_toml::browser(&serde_json::to_value(app)?, debug_port(server_toml)?)?;
    Ok(browser.map(|(_, settings)| settings))
}

/// Port of server.toml's `debug` http_server.
fn debug_port(server_toml: Option<&str>) -> Result<Option<u16>> {
    let Some(server_toml) = server_toml else {
        return Ok(None);
    };
    let server: toml::Table = toml::from_str(server_toml).context("Invalid server.toml")?;
    let Some(addr) = server
        .get("http_server")
        .and_then(|servers| servers.get(DEBUG_SERVER))
        .and_then(|debug| debug.get("listening_addr"))
    else {
        return Ok(None);
    };
    let addr: SocketAddr = addr
        .as_str()
        .and_then(|addr| addr.parse().ok())
        .with_context(|| {
            format!(
                "server.toml http_server.{DEBUG_SERVER}.listening_addr `{addr}` is not an address"
            )
        })?;
    ensure!(
        addr.ip() == Ipv4Addr::LOCALHOST && addr.port() != 0,
        "The browser debug listener must use 127.0.0.1 and a fixed port"
    );
    Ok(Some(addr.port()))
}

#[derive(Clone)]
enum Launch {
    Sandboxed(sandbox::Sandbox),
    Unsandboxed(unsandboxed::Unsandboxed),
}

#[derive(Clone)]
struct Local {
    launch: Launch,
    root: PathBuf,
}

impl Launcher for Local {
    type Spawner = Local;
    async fn configure(&self, _: &Settings) -> Result<Local> {
        Ok(self.clone())
    }
}

impl Spawner for Local {
    type Process = LocalProcess;
    async fn spawn(&self, spawn: Spawn<'_>) -> Result<LocalProcess> {
        let dir = tempfile::Builder::new()
            .prefix("s-")
            .tempdir_in(&self.root)?;
        let cdp_dir = dir.path().join("cdp");
        std::fs::create_dir(&cdp_dir)?;
        let socket = cdp_dir.join(CDP_SOCKET);
        let mut egress = JoinSet::new();
        let sandboxed = matches!(self.launch, Launch::Sandboxed(_));
        let child = match &self.launch {
            Launch::Sandboxed(sandbox) => self
                .spawn_sandboxed(sandbox, dir.path(), &socket, &spawn, &mut egress)
                .await
                .context(UNSANDBOXED_HINT)?,
            Launch::Unsandboxed(browser) => {
                let (listener, port) = egress_port().await?;
                let child = browser.spawn(dir.path(), &socket, port, &spawn).await?;
                serve_egress(&mut egress, listener, &spawn);
                child
            }
        };
        Ok(LocalProcess {
            pid: child.id(),
            child,
            sandboxed,
            egress,
            memory_mb: spawn.memory_mb,
            _dir: dir,
            socket,
        })
    }
}

impl Local {
    #[cfg(target_os = "linux")]
    async fn spawn_sandboxed(
        &self,
        sandbox: &sandbox::Sandbox,
        dir: &Path,
        socket: &Path,
        spawn: &Spawn<'_>,
        egress: &mut JoinSet<Result<()>>,
    ) -> Result<Child> {
        let egress_socket = dir.join("egress.sock");
        let listener = tokio::net::UnixListener::bind(&egress_socket)
            .context("Cannot bind browser egress socket")?;
        let child = sandbox
            .spawn(
                socket.parent().context("No CDP directory")?,
                socket,
                &egress_socket,
                spawn,
            )
            .await?;
        serve_egress(egress, listener, spawn);
        Ok(child)
    }

    #[cfg(target_os = "macos")]
    async fn spawn_sandboxed(
        &self,
        sandbox: &sandbox::Sandbox,
        dir: &Path,
        socket: &Path,
        spawn: &Spawn<'_>,
        egress: &mut JoinSet<Result<()>>,
    ) -> Result<Child> {
        // The profile lets the browser reach this port only.
        let (listener, port) = egress_port().await?;
        let child = sandbox.spawn(dir, socket, port, spawn).await?;
        serve_egress(egress, listener, spawn);
        Ok(child)
    }
}

async fn egress_port() -> Result<(tokio::net::TcpListener, u16)> {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .context("Cannot bind browser egress port")?;
    let port = listener.local_addr()?.port();
    Ok((listener, port))
}

fn serve_egress(
    egress: &mut JoinSet<Result<()>>,
    listener: impl egress::Listener + Send + Sync + 'static,
    spawn: &Spawn<'_>,
) {
    egress.spawn(egress::serve(
        listener,
        Arc::clone(spawn.rules),
        Arc::clone(spawn.log),
    ));
}

struct LocalProcess {
    pid: Option<u32>,
    child: Child,
    sandboxed: bool,
    memory_mb: u32,
    egress: JoinSet<Result<()>>,
    _dir: TempDir,
    socket: PathBuf,
}

impl Process for LocalProcess {
    fn cdp_socket(&self) -> &Path {
        &self.socket
    }

    async fn ended(&mut self) -> EndReason {
        tokio::select! {
            status = self.child.wait() => {
                if self.sandboxed && status.is_ok_and(sandbox::exited_over_memory) {
                    EndReason::Oom
                } else {
                    EndReason::Crashed
                }
            }
            () = watch_memory(self.pid, self.memory_mb, self.sandboxed) => {
                let _ = self.child.kill().await;
                EndReason::Oom
            }
            result = self.egress.join_next() => {
                tracing::warn!(?result, "Browser egress stopped");
                EndReason::Crashed
            }
        }
    }

    async fn kill(mut self) {
        self.egress.shutdown().await;
        let _ = self.child.kill().await;
    }
}

/// Linux's sandbox enforces the limit inside, see [`sandbox::exited_over_memory`]; otherwise the
/// browser's resident size is polled from here.
async fn watch_memory(pid: Option<u32>, memory_mb: u32, sandboxed: bool) {
    match pid {
        Some(pid) if !(sandboxed && cfg!(target_os = "linux")) => {
            process::memory_exceeded(pid, memory_mb).await;
        }
        _ => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_toml_settings() {
        let app = r#"
            app_name = "a"
            public_http_servers = ["debug"]
            [cloud.integrations]
            llm = { type = "llm", env = "LLM_BASE_URL" }
            [cloud.integrations.browser]
            type = "browser"
            env = "BROWSER_URL"
            max_ttl.minutes = 5
            [[cloud.integrations.browser.allowed_host]]
            url_prefix = "${DEBUG_BASE_URL}/"
            methods = ["GET"]
            [public_env]
            DEBUG_BASE_URL = { type = "internal", source = "http-server-url", http_server = "debug" }
        "#;
        let server = r#"
            [http_server.debug]
            listening_addr = "127.0.0.1:9300"
        "#;
        let resolved = settings(app, Some(server)).unwrap().unwrap();
        assert_eq!(resolved.debug.unwrap().port, 9300);
        assert_eq!(resolved.max_ttl_s, 300);
        // Debug entries need the debug server in server.toml and in public_http_servers.
        assert!(settings_err(app, None).contains("http_server"));
        let refused = app.replace(r#"public_http_servers = ["debug"]"#, "");
        assert!(settings_err(&refused, Some(server)).contains("public_http_servers"));
        assert!(settings("app_name = \"a\"", None).unwrap().is_none());
    }

    fn settings_err(app: &str, server: Option<&str>) -> String {
        format!("{:#}", settings(app, server).unwrap_err())
    }
}
