//! What the browser service enforces, without its runtime: resolved settings, `allowed_host`
//! entries, user agents and the caller's execution ID. Builds for WASM, so configuration checks
//! can reuse it.
mod execution_id;
mod host;
mod settings;

pub use execution_id::{EXECUTION_ID_HEADER, execution_id};
pub use host::{AllowedHost, DEBUG_HOSTS, DEFAULT_USER_AGENT, HostPattern, Scheme, user_agent};
pub use settings::{AllowedHostEntry, DebugSettings, MAX_TTL_S, Settings};
