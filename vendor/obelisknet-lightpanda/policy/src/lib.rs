//! What the browser service enforces, without its runtime: app.toml settings, `allowed_host`
//! entries, user agents and the caller's execution ID. Builds for WASM, so configuration checks
//! can reuse it.
pub mod app_toml;
mod execution_id;
mod host;

pub use app_toml::{AllowedHostEntry, Settings};
pub use execution_id::{EXECUTION_ID_HEADER, execution_id};
pub use host::{AllowedHost, DEBUG_HOSTS, DEFAULT_USER_AGENT, HostPattern, Scheme, user_agent};
