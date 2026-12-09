//! Lightpanda without a sandbox, for hosts where Bubblewrap or Seatbelt cannot run. It still
//! gets a clean environment and its session's proxy, but nothing stops a compromised browser from
//! bypassing the proxy or reading the user's files.
use super::process::{executable, relay, started};
use anyhow::{Context as _, Result};
use obelisknet_lightpanda::{LIGHTPANDA_ENV, Spawn, lightpanda_args};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::process::{Child, Command};

#[derive(Clone)]
pub struct Unsandboxed {
    browser: PathBuf,
    ca_cert: PathBuf,
    browser_logs: bool,
}

impl Unsandboxed {
    pub fn new(browser: &Path, ca_cert: &Path, browser_logs: bool) -> Result<Self> {
        Ok(Self {
            browser: executable(browser)?,
            ca_cert: ca_cert
                .canonicalize()
                .context("Cannot find the CA bundle")?,
            browser_logs,
        })
    }

    /// Starts Lightpanda in `dir` with its CDP socket at `cdp_socket` and its HTTP proxy on
    /// `proxy_port`.
    pub async fn spawn(
        &self,
        dir: &Path,
        cdp_socket: &Path,
        proxy_port: u16,
        spawn: &Spawn<'_>,
    ) -> Result<Child> {
        let mut child = Command::new(&self.browser)
            .env_clear()
            .env("HOME", dir)
            .envs(LIGHTPANDA_ENV)
            .args(lightpanda_args(
                cdp_socket,
                spawn.user_agent,
                spawn.memory_mb,
            ))
            .arg("--http-proxy")
            .arg(format!("http://127.0.0.1:{proxy_port}"))
            .arg("--ca-cert")
            .arg(&self.ca_cert)
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(if self.browser_logs {
                Stdio::inherit()
            } else {
                Stdio::null()
            })
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("Cannot start {}", self.browser.display()))?;
        let stderr = tokio::spawn(relay(
            child.stderr.take().context("No Lightpanda stderr")?,
            self.browser_logs,
        ));
        started(&mut child, stderr, cdp_socket, "Lightpanda").await?;
        Ok(child)
    }
}
