//! The browser integration: the shared service with Lightpanda started directly, without the
//! cloud's sandbox, egress proxy and cgroup. Request interception still enforces `allowed_host`.
use anyhow::{Context as _, Result};
use obelisknet_lightpanda::{
    Config, EndReason, LIGHTPANDA_ENV, Launcher, Process, Service, Settings, Spawn, Spawner,
    lightpanda_args,
};
use obelisknet_lightpanda_app_toml::{self as app_toml, DEBUG_SERVER};
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::process::{Child, Command};

/// How often app.toml is checked for changes.
const RELOAD: Duration = Duration::from_secs(1);
/// How often a browser's memory is checked against its session limit.
const MEMORY_CHECK: Duration = Duration::from_millis(250);

#[derive(clap::Args)]
pub struct Args {
    /// The app.toml with a `[cloud.integrations.<name>]` table of `type = "browser"`; re-read
    /// when it changes, which ends open sessions as a cloud restart would.
    #[arg(long, default_value = "app.toml")]
    app: PathBuf,
    /// Where the service listens, the cloud's `BROWSER_URL`.
    #[arg(long, default_value = "127.0.0.1:9195")]
    listen: SocketAddr,
    /// The local Obelisk's server.toml, whose `debug` http_server debug sessions reach, as the
    /// cloud's does. Re-read with app.toml; a missing file has no debug server.
    #[arg(long, default_value = "server.toml")]
    server_config: PathBuf,
    #[arg(long, env = "LIGHTPANDA")]
    lightpanda: PathBuf,
    /// CA bundle the browser trusts for HTTPS; defaults to `SSL_CERT_FILE`.
    #[arg(long, env = "LIGHTPANDA_CA_CERT")]
    ca_cert: Option<PathBuf>,
    /// Obelisk API, where denied requests are reported as system events.
    #[arg(long, default_value = "http://127.0.0.1:5005")]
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
}

pub async fn run(args: Args) -> Result<()> {
    let ca_cert = args
        .ca_cert
        .clone()
        .or_else(|| std::env::var_os("SSL_CERT_FILE").map(PathBuf::from))
        .context(
            "Pass the CA bundle for HTTPS in --ca-cert, LIGHTPANDA_CA_CERT or SSL_CERT_FILE",
        )?;
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map_or_else(|| "/tmp".into(), PathBuf::from);
    // Short, since unix socket paths are limited to 108 bytes.
    let root = runtime.join(format!("obelisknet-local-{}", std::process::id()));
    let service = Service::new(
        Local {
            lightpanda: args.lightpanda.clone(),
            ca_cert,
            root: root.clone(),
            browser_logs: args.browser_logs,
            sessions: Arc::default(),
        },
        Config {
            listen: args.listen,
        },
    );
    service.set_denial_hint(app_toml::denial_hint);
    service.set_obelisk_api(args.obelisk_api.clone(), args.obelisk_api_token.clone());
    let served = watch(&args, &service).await;
    let _ = service.configure(None).await;
    let _ = std::fs::remove_dir_all(&root);
    served
}

/// Applies app.toml and server.toml until interrupted; a broken edit keeps the previous
/// settings.
async fn watch(args: &Args, service: &Service) -> Result<()> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut applied: Option<(String, Option<String>)> = None;
    loop {
        let text = std::fs::read_to_string(&args.app)
            .with_context(|| format!("Cannot read {}", args.app.display()))
            .and_then(|app| Ok((app, read_optional(&args.server_config)?)));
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
                        args.listen,
                        settings.allowed_host.len(),
                        settings
                            .debug
                            .as_ref()
                            .map(|debug| format!(", debug sessions on port {}", debug.port))
                            .unwrap_or_default()
                    ),
                    Ok(None) => tracing::warn!("No browser integration in {}", args.app.display()),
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
            _ = tokio::signal::ctrl_c() => return Ok(()),
            _ = terminate.recv() => return Ok(()),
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
    Ok(Some(addr.port()))
}

#[derive(Clone)]
struct Local {
    lightpanda: PathBuf,
    ca_cert: PathBuf,
    root: PathBuf,
    browser_logs: bool,
    /// Names session directories, as session IDs are too long for unix socket paths.
    sessions: Arc<AtomicU64>,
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
        let dir = self
            .root
            .join(self.sessions.fetch_add(1, Ordering::Relaxed).to_string());
        tracing::debug!(session = spawn.session_id, "Browser in {}", dir.display());
        std::fs::create_dir_all(&dir)?;
        let socket = dir.join("cdp.sock");
        let output = || {
            if self.browser_logs {
                Stdio::inherit()
            } else {
                Stdio::null()
            }
        };
        let child = Command::new(&self.lightpanda)
            .args(lightpanda_args(&socket, spawn.user_agent, spawn.memory_mb))
            .arg("--ca-cert")
            .arg(&self.ca_cert)
            .envs(LIGHTPANDA_ENV)
            .env("HOME", &dir)
            .current_dir(&dir)
            .stdin(Stdio::null())
            .stdout(output())
            .stderr(output())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("Cannot start {}", self.lightpanda.display()))?;
        Ok(LocalProcess {
            child,
            dir,
            socket,
            memory_kb: u64::from(spawn.memory_mb) * 1024,
        })
    }
}

struct LocalProcess {
    child: Child,
    dir: PathBuf,
    socket: PathBuf,
    memory_kb: u64,
}

impl LocalProcess {
    fn rss_kb(&self) -> Option<u64> {
        let status = std::fs::read_to_string(format!("/proc/{}/status", self.child.id()?)).ok()?;
        let line = status
            .lines()
            .find_map(|line| line.strip_prefix("VmRSS:"))?;
        line.trim().strip_suffix("kB")?.trim().parse().ok()
    }
}

impl Process for LocalProcess {
    fn cdp_socket(&self) -> &Path {
        &self.socket
    }

    // The cloud's cgroup limit, approximated by resident memory.
    async fn ended(&mut self) -> EndReason {
        let mut check = tokio::time::interval(MEMORY_CHECK);
        loop {
            tokio::select! {
                _ = self.child.wait() => return EndReason::Crashed,
                _ = check.tick() => {
                    if self.rss_kb().is_some_and(|rss| rss > self.memory_kb) {
                        let _ = self.child.kill().await;
                        return EndReason::Oom;
                    }
                }
            }
        }
    }

    async fn kill(mut self) {
        let _ = self.child.kill().await;
        let _ = std::fs::remove_dir_all(&self.dir);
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
