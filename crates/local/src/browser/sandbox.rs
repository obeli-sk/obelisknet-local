use anyhow::{Context as _, Result, bail, ensure};
use obelisknet_lightpanda::{LIGHTPANDA_ENV, Spawn, lightpanda_args};
use std::{
    collections::VecDeque,
    ffi::OsString,
    io::Write as _,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt as _, BufReader},
    net::{TcpListener, UnixStream},
    process::{Child, ChildStderr, Command},
    task::{JoinHandle, JoinSet},
    time::Instant,
};

const HELPER: &str = "/bin/browser-sandbox";
const BROWSER: &str = "/bin/lightpanda";
const CA_CERT: &str = "/run/ca-bundle.crt";
const EGRESS_SOCKET: &str = "/run/egress.sock";
const CDP_DIR: &str = "/run/cdp";
pub const CDP_SOCKET: &str = "cdp.sock";
const PROXY_PORT: u16 = 3128;
const MEMORY_CHECK: Duration = Duration::from_millis(250);
pub const MEMORY_EXCEEDED: i32 = 125;
// Matches the service's own wait for the CDP socket.
const STARTUP: Duration = Duration::from_secs(15);
const STDERR_TAIL: usize = 20;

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
        let stderr = tokio::spawn(relay(child.stderr.take().context("No Bubblewrap stderr")?));
        started(&mut child, stderr, cdp_socket).await?;
        Ok(child)
    }
}

/// Fails with the sandbox's stderr if it exits before the browser creates its CDP socket.
async fn started(child: &mut Child, stderr: JoinHandle<Vec<String>>, socket: &Path) -> Result<()> {
    let deadline = Instant::now() + STARTUP;
    while !socket.exists() && Instant::now() < deadline {
        if let Some(status) = child.try_wait()? {
            let tail = tokio::time::timeout(Duration::from_secs(1), stderr)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
            if tail.is_empty() {
                bail!("Bubblewrap ended before the browser started ({status})");
            }
            bail!(
                "Bubblewrap ended before the browser started ({status}):\n{}",
                tail.join("\n")
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

/// Copies the sandbox's stderr to ours, returning its last lines at EOF.
async fn relay(stderr: ChildStderr) -> Vec<String> {
    let mut reader = BufReader::new(stderr);
    let mut tail = VecDeque::with_capacity(STDERR_TAIL);
    let mut line = Vec::new();
    while reader
        .read_until(b'\n', &mut line)
        .await
        .is_ok_and(|read| read > 0)
    {
        let _ = std::io::stderr().write_all(&line);
        if tail.len() == STDERR_TAIL {
            tail.pop_front();
        }
        tail.push_back(String::from_utf8_lossy(&line).trim_end().to_owned());
        line.clear();
    }
    tail.into()
}

fn executable(path: &Path) -> Result<PathBuf> {
    // Resolve bare names before clearing the environment used for exec.
    let search = std::env::var_os("PATH").unwrap_or_default();
    let resolved = if path.components().count() == 1 {
        std::env::split_paths(&search)
            .map(|dir| dir.join(path))
            .find(|candidate| candidate.is_file())
            .with_context(|| format!("Cannot find {} on PATH", path.display()))?
    } else {
        path.to_owned()
    };
    resolved
        .canonicalize()
        .with_context(|| format!("Cannot find {}", resolved.display()))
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
