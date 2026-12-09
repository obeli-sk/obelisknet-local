//! Lightpanda in rootless Bubblewrap, with no network but the session's egress socket.
use super::process::{CDP_SOCKET, executable, relay, started};
use anyhow::{Context as _, Result, ensure};
use obelisknet_lightpanda::{LIGHTPANDA_ENV, Spawn, lightpanda_args};
use std::{
    ffi::OsString,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    net::{TcpListener, UnixStream},
    process::{Child, Command},
    task::JoinSet,
};

const HELPER: &str = "/bin/browser-sandbox";
const BROWSER: &str = "/bin/lightpanda";
const CA_CERT: &str = "/run/ca-bundle.crt";
const EGRESS_SOCKET: &str = "/run/egress.sock";
const CDP_DIR: &str = "/run/cdp";
const PROXY_PORT: u16 = 3128;
const MEMORY_CHECK: Duration = Duration::from_millis(250);
const MEMORY_EXCEEDED: i32 = 125;

#[derive(Clone)]
pub struct Sandbox {
    bwrap: PathBuf,
    helper: PathBuf,
    browser: PathBuf,
    ca_cert: PathBuf,
    runtime: Vec<PathBuf>,
    browser_logs: bool,
}

impl Sandbox {
    pub fn new(
        bwrap: &Path,
        browser: &Path,
        ca_cert: &Path,
        closure: Option<&Path>,
        browser_logs: bool,
    ) -> Result<Self> {
        let runtime = match closure {
            Some(closure) => {
                let paths = std::fs::read_to_string(closure)
                    .with_context(|| format!("Cannot read {}", closure.display()))?;
                let store = Path::new("/nix/store");
                let paths: Vec<_> = paths.lines().map(PathBuf::from).collect();
                ensure!(
                    !paths.is_empty() && paths.iter().all(|path| path.parent() == Some(store)),
                    "Invalid Nix browser runtime closure in {}",
                    closure.display()
                );
                paths
            }
            None => ["/lib", "/lib64", "/usr/lib", "/usr/lib64"]
                .into_iter()
                .map(PathBuf::from)
                .filter(|path| path.is_dir())
                .collect(),
        };
        Ok(Self {
            bwrap: executable(bwrap)?,
            helper: std::env::current_exe()?,
            browser: executable(browser)?,
            ca_cert: ca_cert
                .canonicalize()
                .context("Cannot find the CA bundle")?,
            runtime,
            browser_logs,
        })
    }

    pub async fn spawn(
        &self,
        cdp_dir: &Path,
        cdp_socket: &Path,
        egress_socket: &Path,
        spawn: &Spawn<'_>,
    ) -> Result<Child> {
        let mut command = Command::new(&self.bwrap);
        command
            .env_clear()
            .args(["--unshare-all", "--unshare-user", "--disable-userns"])
            .args(["--die-with-parent", "--new-session"])
            .args(["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp"])
            .args(["--chdir", "/tmp", "--setenv", "HOME", "/tmp"]);
        for path in &self.runtime {
            command.arg("--ro-bind").arg(path).arg(path);
        }
        for (src, dest) in [
            (self.helper.as_path(), HELPER),
            (self.browser.as_path(), BROWSER),
            (self.ca_cert.as_path(), CA_CERT),
            (egress_socket, EGRESS_SOCKET),
        ] {
            command.arg("--ro-bind").arg(src).arg(dest);
        }
        command
            .arg("--bind")
            .arg(cdp_dir)
            .arg(CDP_DIR)
            .args(["--", HELPER, "browser-sandbox", "--memory-mb"])
            .arg(spawn.memory_mb.to_string());
        if self.browser_logs {
            command.arg("--browser-logs");
        }
        command
            .arg("--")
            .args(lightpanda_args(
                &Path::new(CDP_DIR).join(CDP_SOCKET),
                spawn.user_agent,
                spawn.memory_mb,
            ))
            .arg("--http-proxy")
            .arg(format!("http://127.0.0.1:{PROXY_PORT}"))
            .args(["--ca-cert", CA_CERT])
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command
            .spawn()
            .with_context(|| format!("Cannot start Bubblewrap at {}", self.bwrap.display()))?;
        let stderr = tokio::spawn(relay(
            child.stderr.take().context("No Bubblewrap stderr")?,
            true,
        ));
        started(&mut child, stderr, cdp_socket, "Bubblewrap").await?;
        Ok(child)
    }
}

/// The helper inside the sandbox enforces the memory limit, exiting with [`MEMORY_EXCEEDED`].
pub async fn memory_exceeded(_pid: Option<u32>, _memory_mb: u32) {
    std::future::pending().await
}

/// Whether the sandbox exited because the browser exceeded its memory limit.
pub fn exited_over_memory(status: std::process::ExitStatus) -> bool {
    status.code() == Some(MEMORY_EXCEEDED)
}

#[derive(clap::Args)]
pub struct Args {
    #[arg(long)]
    memory_mb: u32,
    #[arg(long)]
    browser_logs: bool,
    #[arg(last = true, required = true)]
    browser_args: Vec<OsString>,
}

pub async fn run(args: Args) -> Result<i32> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, PROXY_PORT)).await?;
    let output = || {
        if args.browser_logs {
            Stdio::inherit()
        } else {
            Stdio::null()
        }
    };
    let mut child = Command::new(BROWSER)
        .args(args.browser_args)
        .env_clear()
        .env("HOME", "/tmp")
        .envs(LIGHTPANDA_ENV)
        .stdin(Stdio::null())
        .stdout(output())
        .stderr(output())
        .kill_on_drop(true)
        .spawn()
        .context("Cannot start Lightpanda inside Bubblewrap")?;
    let pid = child.id().context("Lightpanda has no process ID")?;
    let mut connections = JoinSet::new();
    let mut check = tokio::time::interval(MEMORY_CHECK);
    loop {
        tokio::select! {
            status = child.wait() => return Ok(i32::from(!status?.success())),
            _ = check.tick() => {
                if rss_kb(pid).is_some_and(|rss| rss > u64::from(args.memory_mb) * 1024) {
                    child.kill().await?;
                    return Ok(MEMORY_EXCEEDED);
                }
            }
            accepted = listener.accept(), if connections.len() < super::egress::MAX_CONNECTIONS => {
                let (mut client, _) = accepted?;
                connections.spawn(async move {
                    let mut proxy = UnixStream::connect(EGRESS_SOCKET).await?;
                    tokio::io::copy_bidirectional(&mut client, &mut proxy).await
                });
            }
            _ = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

fn rss_kb(pid: u32) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let line = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?;
    line.trim().strip_suffix("kB")?.trim().parse().ok()
}
