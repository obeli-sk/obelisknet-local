//! Starting a sandboxed browser, shared by the platform sandboxes.
use anyhow::{Context as _, Result, bail};
use std::{
    collections::VecDeque,
    io::Write as _,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt as _, BufReader},
    process::{Child, ChildStderr},
    task::JoinHandle,
    time::Instant,
};

pub const CDP_SOCKET: &str = "cdp.sock";
// Matches the service's own wait for the CDP socket.
const STARTUP: Duration = Duration::from_secs(15);
const STDERR_TAIL: usize = 20;

/// Fails with the sandbox's stderr if it exits before the browser creates its CDP socket.
pub async fn started(
    child: &mut Child,
    stderr: JoinHandle<Vec<String>>,
    socket: &Path,
    sandbox: &str,
) -> Result<()> {
    let deadline = Instant::now() + STARTUP;
    while !socket.exists() && Instant::now() < deadline {
        if let Some(status) = child.try_wait()? {
            let tail = tokio::time::timeout(Duration::from_secs(1), stderr)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
            if tail.is_empty() {
                bail!("{sandbox} ended before the browser started ({status})");
            }
            bail!(
                "{sandbox} ended before the browser started ({status}):\n{}",
                tail.join("\n")
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

/// Copies the sandbox's stderr to ours when `echo` is set, returning its last lines at EOF.
pub async fn relay(stderr: ChildStderr, echo: bool) -> Vec<String> {
    let mut reader = BufReader::new(stderr);
    let mut tail = VecDeque::with_capacity(STDERR_TAIL);
    let mut line = Vec::new();
    while reader
        .read_until(b'\n', &mut line)
        .await
        .is_ok_and(|read| read > 0)
    {
        if echo {
            let _ = std::io::stderr().write_all(&line);
        }
        if tail.len() == STDERR_TAIL {
            tail.pop_front();
        }
        tail.push_back(String::from_utf8_lossy(&line).trim_end().to_owned());
        line.clear();
    }
    tail.into()
}

pub fn executable(path: &Path) -> Result<PathBuf> {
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
