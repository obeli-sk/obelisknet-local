//! Starting the browser and watching its memory, shared by the sandboxes and the unsandboxed
//! launcher.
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
const MEMORY_CHECK: Duration = Duration::from_millis(250);

/// Fails with the process's stderr if it exits before the browser creates its CDP socket.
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

/// Copies the process's stderr to ours when `echo` is set, returning its last lines at EOF.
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

/// Returns once `pid` uses more than `memory_mb` of resident memory.
pub async fn memory_exceeded(pid: u32, memory_mb: u32) {
    let mut check = tokio::time::interval(MEMORY_CHECK);
    loop {
        check.tick().await;
        if rss_kb(pid).is_some_and(|rss| rss > u64::from(memory_mb) * 1024) {
            return;
        }
    }
}

#[cfg(target_os = "linux")]
pub fn rss_kb(pid: u32) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let line = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?;
    line.trim().strip_suffix("kB")?.trim().parse().ok()
}

#[cfg(target_os = "macos")]
pub fn rss_kb(pid: u32) -> Option<u64> {
    let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::zeroed();
    let size = libc::c_int::try_from(size_of::<libc::proc_taskinfo>()).ok()?;
    // SAFETY: proc_pidinfo writes at most `size` bytes into `info`.
    let written = unsafe {
        libc::proc_pidinfo(
            libc::c_int::try_from(pid).ok()?,
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    // SAFETY: a full write initialized every field.
    (written == size).then(|| unsafe { info.assume_init() }.pti_resident_size / 1024)
}
