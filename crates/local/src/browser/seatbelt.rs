//! Lightpanda under macOS Seatbelt (`sandbox-exec`): its only network is the session's egress
//! port on loopback and its CDP socket; it writes only to the session directory and cannot read
//! the user's home directory. Its memory limit is polled from outside, like the unsandboxed
//! browser's.
use super::process::{executable, relay, started};
use anyhow::{Context as _, Result};
use obelisknet_lightpanda::{LIGHTPANDA_ENV, Spawn, lightpanda_args};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::process::{Child, Command};

const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

#[derive(Clone)]
pub struct Sandbox {
    browser: PathBuf,
    ca_cert: PathBuf,
    home: Option<PathBuf>,
    browser_logs: bool,
}

impl Sandbox {
    pub fn new(browser: &Path, ca_cert: &Path, browser_logs: bool) -> Result<Self> {
        Ok(Self {
            browser: executable(browser)?,
            ca_cert: ca_cert
                .canonicalize()
                .context("Cannot find the CA bundle")?,
            home: std::env::var_os("HOME").and_then(|home| Path::new(&home).canonicalize().ok()),
            browser_logs,
        })
    }

    /// Starts Lightpanda with its CDP socket in `dir`, a canonical path, and its HTTP proxy on
    /// `proxy_port`.
    pub async fn spawn(
        &self,
        dir: &Path,
        cdp_socket: &Path,
        proxy_port: u16,
        spawn: &Spawn<'_>,
    ) -> Result<Child> {
        let mut command = Command::new(SANDBOX_EXEC);
        command
            .env_clear()
            .env("HOME", dir)
            .envs(LIGHTPANDA_ENV)
            .arg("-D")
            .arg(define("SESSION", dir))
            .arg("-D")
            .arg(define("CDP_SOCKET", cdp_socket))
            .arg("-D")
            .arg(define("BROWSER", &self.browser))
            .arg("-D")
            .arg(define("CA_CERT", &self.ca_cert));
        if let Some(home) = &self.home {
            command.arg("-D").arg(define("USER_HOME", home));
        }
        command
            .arg("-p")
            .arg(profile(proxy_port, self.home.is_some()))
            .arg(&self.browser)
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
            .kill_on_drop(true);
        let mut child = command
            .spawn()
            .with_context(|| format!("Cannot start {SANDBOX_EXEC}"))?;
        let stderr = tokio::spawn(relay(
            child.stderr.take().context("No sandbox-exec stderr")?,
            self.browser_logs,
        ));
        started(&mut child, stderr, cdp_socket, "sandbox-exec").await?;
        Ok(child)
    }
}

fn define(name: &str, path: &Path) -> std::ffi::OsString {
    let mut define = std::ffi::OsString::from(format!("{name}="));
    define.push(path);
    define
}

/// The Seatbelt profile; paths come in as `-D` parameters, so they need no quoting.
fn profile(proxy_port: u16, deny_home: bool) -> String {
    let home = if deny_home {
        "(deny file-read* (subpath (param \"USER_HOME\")))\n"
    } else {
        ""
    };
    format!(
        r#"(version 1)
(allow default)
(deny network*)
(allow network-outbound (remote ip "localhost:{proxy_port}"))
(allow network-bind network-inbound (local unix-socket (path-literal (param "CDP_SOCKET"))))
(deny mach-lookup (global-name "com.apple.dnssd.service"))
(deny file-write*)
(allow file-write* (subpath (param "SESSION")) (literal "/dev/null"))
{home}(allow file-read* (subpath (param "SESSION")) (literal (param "BROWSER")) (literal (param "CA_CERT")))
(deny process-exec)
(allow process-exec (literal (param "BROWSER")))
"#
    )
}

/// The browser is killed from outside when over its memory limit.
pub fn exited_over_memory(_status: std::process::ExitStatus) -> bool {
    false
}
