//! Resolved browser settings, as the service enforces them.
use crate::{AllowedHost, DEBUG_HOSTS, Scheme};
use anyhow::{Result, anyhow, ensure};
use serde::{Deserialize, Serialize};

/// Longest browser session TTL.
pub const MAX_TTL_S: u32 = 24 * 3600;

/// What sessions may load and how many may run.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Entries of normal sessions, which never reach the debug server.
    pub allowed_host: Vec<AllowedHostEntry>,
    /// `None` refuses debug sessions.
    pub debug: Option<DebugSettings>,
    pub max_sessions: u32,
    pub session_memory_mb: u32,
    pub max_ttl_s: u32,
    pub user_agent: Option<String>,
}

/// Debug sessions reach only the loopback server on `port`, within `allowed_host`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DebugSettings {
    pub port: u16,
    pub allowed_host: Vec<AllowedHostEntry>,
}

/// One resolved `allowed_host` entry.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AllowedHostEntry {
    pub pattern: String,
    pub methods: Vec<String>,
    pub request_url_regex: Option<String>,
}

impl AllowedHostEntry {
    pub fn compile(&self) -> Result<AllowedHost> {
        AllowedHost::compile(
            &self.pattern,
            &self.methods,
            self.request_url_regex.as_deref(),
        )
        .map_err(|err| anyhow!("allowed_host: {err}"))
    }
}

impl Settings {
    /// Checks what the service relies on: compilable entries, each on its own side of the debug
    /// server, and limits it can serve.
    pub fn validate(&self) -> Result<()> {
        let debug_port = self.debug.as_ref().map(|debug| debug.port);
        for entry in &self.allowed_host {
            let compiled = entry.compile()?;
            ensure!(
                debug_port.is_none_or(|port| !compiled.targets_debug(port)),
                "allowed_host `{}` is the debug server, which only debug sessions reach",
                entry.pattern
            );
        }
        if let Some(debug) = &self.debug {
            for entry in &debug.allowed_host {
                ensure!(
                    entry.compile()?.only_debug(debug.port),
                    "Debug allowed_host `{}` is not the debug server on port {}",
                    entry.pattern,
                    debug.port
                );
            }
        }
        ensure!(
            !self.allowed_host.is_empty()
                || self
                    .debug
                    .as_ref()
                    .is_some_and(|debug| !debug.allowed_host.is_empty()),
            "Browser needs an allowed_host entry"
        );
        ensure!(
            self.max_sessions >= 1,
            "Browser max_sessions must be at least 1"
        );
        ensure!(
            self.session_memory_mb >= 128,
            "Browser session_memory must be at least 128 MiB"
        );
        ensure!(
            (60..=MAX_TTL_S).contains(&self.max_ttl_s),
            "Browser max_ttl must be between 1m and 24h"
        );
        ensure!(
            self.user_agent.as_deref().is_none_or(crate::user_agent),
            "Browser user_agent must be printable ASCII without `Mozilla`"
        );
        Ok(())
    }
}

impl AllowedHost {
    /// Whether the entry reaches nothing but the loopback debug server on `port`.
    fn only_debug(&self, port: u16) -> bool {
        self.host.only(Scheme::Http, &DEBUG_HOSTS, port)
    }
}
