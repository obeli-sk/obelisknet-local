//! The browser service: Lightpanda sessions driven by step batches over plain HTTP, for
//! components that cannot speak CDP. How each browser runs, and how it is confined, is up to the
//! [`Launcher`].
use anyhow::{Context, Result, bail};
use bytes::Bytes;
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::{
    Method, Request, Response, StatusCode,
    body::Incoming,
    header::{self, HeaderValue},
};
use hyper_util::rt::TokioIo;
use obelisknet_lightpanda_policy::{
    AllowedHost, DEFAULT_USER_AGENT, EXECUTION_ID_HEADER, execution_id,
};
pub use obelisknet_lightpanda_policy::{AllowedHostEntry, DebugSettings, Settings};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    ffi::OsString,
    future::Future,
    net::SocketAddr,
    path::Path,
    pin::Pin,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};
use tokio::{net::TcpListener, sync::Notify, task::AbortHandle};

mod cdp;
mod debug_proxy;
mod intercept;
mod log;
mod steps;
mod sysevent;

pub use debug_proxy::strip_hop_headers;
pub use intercept::Rules;
pub use log::{DeniedBy, Log};
pub use obelisknet_lightpanda_policy as policy;

/// Ended sessions remembered for their end reason.
const TOMBSTONES: usize = 100;
/// How long an ended session's log stays readable, for apps that inspect it later.
const LOG_RETENTION: Duration = Duration::from_secs(15 * 60);
/// Results kept per session for retried batches.
const IDEMPOTENCY_KEYS: usize = 16;
/// TTL of a session created without `ttl_s`, so one a failed execution left open frees its slot soon.
const DEFAULT_TTL_S: u32 = 5 * 60;
const MAX_STEPS: usize = 100;
const MAX_REQUEST: usize = 4 << 20;
/// How long a new browser may take to listen.
const STARTUP: Duration = Duration::from_secs(15);
/// Wall-clock TTL checks; a resumed machine ends expired sessions at the next one.
const EXPIRY_CHECK: Duration = Duration::from_secs(1);

/// Where the service listens.
#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub listen: SocketAddr,
}

/// The configuration entry that would allow a denied request: given whether the session is a
/// debug one, the request's origin and its method. Reported with each denial.
pub type DenialHint = fn(debug: bool, origin: &str, method: &str) -> String;

/// Why a session ended.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    Ttl,
    Deleted,
    /// Killed for exceeding its memory limit.
    Oom,
    /// Ended to relieve memory pressure.
    MemoryPressure,
    Crashed,
    Reconfigured,
}

/// Prepares browsers for one configuration.
pub trait Launcher: Send + Sync + 'static {
    type Spawner: Spawner;

    /// Called before the service listens with `settings`, and again whenever they change.
    fn configure(&self, settings: &Settings) -> impl Future<Output = Result<Self::Spawner>> + Send;
}

/// Starts one browser per session.
pub trait Spawner: Send + Sync + 'static {
    type Process: Process;

    /// Starts a browser listening for CDP on [`Process::cdp_socket`], the service connects
    /// once it does. Use [`lightpanda_args`] for the shared Lightpanda flags.
    fn spawn(&self, spawn: Spawn<'_>) -> impl Future<Output = Result<Self::Process>> + Send;
}

/// One session's running browser.
pub trait Process: Send + 'static {
    fn cdp_socket(&self) -> &Path;

    /// Resolves once the browser exited or must end, with why. Cancel-safe.
    fn ended(&mut self) -> impl Future<Output = EndReason> + Send;

    /// Stops the browser and releases what it held.
    fn kill(self) -> impl Future<Output = ()> + Send;
}

/// What to start a session's browser with.
pub struct Spawn<'a> {
    pub session_id: &'a str,
    pub user_agent: &'a str,
    pub memory_mb: u32,
    /// What the session may reach, for a launcher that also filters connections.
    pub rules: &'a Arc<Rules>,
    /// Where such a launcher logs the connections it denies.
    pub log: &'a Arc<Log>,
}

/// Environment every browser runs with.
pub const LIGHTPANDA_ENV: [(&str, &str); 1] = [("LIGHTPANDA_DISABLE_TELEMETRY", "true")];

/// `lightpanda` arguments for serving CDP on `cdp_socket`; a launcher may add its own.
pub fn lightpanda_args(cdp_socket: &Path, user_agent: &str, memory_mb: u32) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec!["serve".into(), "--unix-socket".into(), cdp_socket.into()];
    for (flag, value) in [
        ("--cdp-max-connections", "1".to_owned()),
        ("--cdp-max-message-size", (16 << 20).to_string()),
        // Visibility checks need computed styles.
        ("--load-resources", "stylesheet".to_owned()),
        // WebSockets bypass request interception.
        ("--ws-max-concurrent", "0".to_owned()),
        // Leaves room within the memory limit for everything outside the V8 heap.
        ("--v8-max-heap-mb", (memory_mb * 3 / 4).to_string()),
        ("--user-agent", user_agent.to_owned()),
    ] {
        args.push(flag.into());
        args.push(value.into());
    }
    args
}

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// [`Launcher`] behind a pointer.
trait AnyLauncher: Send + Sync {
    fn configure<'a>(
        &'a self,
        settings: &'a Settings,
    ) -> BoxFuture<'a, Result<Box<dyn AnySpawner>>>;
}

impl<L: Launcher> AnyLauncher for L {
    fn configure<'a>(
        &'a self,
        settings: &'a Settings,
    ) -> BoxFuture<'a, Result<Box<dyn AnySpawner>>> {
        Box::pin(async move {
            let spawner = Launcher::configure(self, settings).await?;
            Ok(Box::new(spawner) as Box<dyn AnySpawner>)
        })
    }
}

trait AnySpawner: Send + Sync {
    fn spawn<'a>(&'a self, spawn: Spawn<'a>) -> BoxFuture<'a, Result<Box<dyn AnyProcess>>>;
}

impl<S: Spawner> AnySpawner for S {
    fn spawn<'a>(&'a self, spawn: Spawn<'a>) -> BoxFuture<'a, Result<Box<dyn AnyProcess>>> {
        Box::pin(async move {
            let process = Spawner::spawn(self, spawn).await?;
            Ok(Box::new(process) as Box<dyn AnyProcess>)
        })
    }
}

trait AnyProcess: Send {
    fn cdp_socket(&self) -> &Path;
    fn ended(&mut self) -> BoxFuture<'_, EndReason>;
    fn kill(self: Box<Self>) -> BoxFuture<'static, ()>;
}

impl<P: Process> AnyProcess for P {
    fn cdp_socket(&self) -> &Path {
        Process::cdp_socket(self)
    }
    fn ended(&mut self) -> BoxFuture<'_, EndReason> {
        Box::pin(Process::ended(self))
    }
    fn kill(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(Process::kill(*self))
    }
}

struct Session {
    id: String,
    /// The execution that created the session, from Obelisk's header.
    execution_id: String,
    target: Target,
    created_at: SystemTime,
    expires_at: SystemTime,
    page: tokio::sync::Mutex<steps::Page>,
    log: Arc<log::Log>,
    results: Mutex<VecDeque<(String, Bytes)>>,
    /// Set before `stop` is notified.
    stop_reason: Mutex<Option<EndReason>>,
    stop: Notify,
}

impl Session {
    fn end(&self, reason: EndReason) {
        self.stop_reason
            .lock()
            .expect("reason")
            .get_or_insert(reason);
        self.stop.notify_one();
    }
}

struct State {
    settings: Settings,
    allowed: Arc<Vec<AllowedHost>>,
    debug_allowed: Arc<Vec<AllowedHost>>,
    /// Digest of the `allowed_host` entries, in dedupe keys of denial events.
    policy: String,
    denial_hint: Option<DenialHint>,
    reporter: Arc<sysevent::Reporter>,
    spawner: Box<dyn AnySpawner>,
    /// Sessions by id, including ones still starting (`None`).
    sessions: Mutex<HashMap<String, Option<Arc<Session>>>>,
    /// Ids in creation order, for shedding the newest.
    order: Mutex<Vec<String>>,
    tombstones: Mutex<VecDeque<Tombstone>>,
}

#[derive(Clone)]
struct Tombstone {
    id: String,
    root_execution_id: String,
    reason: EndReason,
    at: SystemTime,
    /// Dropped after [`LOG_RETENTION`].
    log: Option<Arc<log::Log>>,
}

/// The serving state and its listener task.
type Running = (Arc<State>, AbortHandle);

/// The service, reconfigured with each app configuration.
#[derive(Clone)]
pub struct Service {
    launcher: Arc<dyn AnyLauncher>,
    config: Config,
    running: Arc<Mutex<Option<Running>>>,
    reporter: Arc<sysevent::Reporter>,
    denial_hint: Arc<Mutex<Option<DenialHint>>>,
}

impl Service {
    pub fn new(launcher: impl Launcher, config: Config) -> Self {
        Self {
            launcher: Arc::new(launcher),
            config,
            running: Arc::default(),
            reporter: Arc::new(sysevent::Reporter::new()),
            denial_hint: Arc::default(),
        }
    }

    /// Reports `hint` with denials from sessions started after the next configuration.
    pub fn set_denial_hint(&self, hint: DenialHint) {
        *self.denial_hint.lock().expect("denial hint") = Some(hint);
    }

    /// Obelisk's API and a token for it, for reporting denials as system events.
    pub fn set_obelisk_api(&self, url: String, token: String) {
        self.reporter.set_api(url, token);
    }

    /// Starts, keeps or restarts the service; changed settings end every open session.
    pub async fn configure(&self, settings: Option<&Settings>) -> Result<()> {
        let previous = {
            let mut running = self.running.lock().expect("running");
            if running.as_ref().map(|(state, _)| &state.settings) == settings {
                return Ok(());
            }
            running.take()
        };
        if let Some((state, task)) = previous {
            task.abort();
            state.end_all(EndReason::Reconfigured).await;
            tracing::info!("Browser service stopped");
        }
        let Some(settings) = settings else {
            return Ok(());
        };
        settings.validate()?;
        let compile = |entries: &[AllowedHostEntry]| {
            entries
                .iter()
                .map(AllowedHostEntry::compile)
                .collect::<Result<Vec<_>>>()
        };
        let allowed = compile(&settings.allowed_host)?;
        let debug_allowed = compile(
            settings
                .debug
                .as_ref()
                .map_or(&[], |debug| debug.allowed_host.as_slice()),
        )?;
        let policy = {
            use sha2::{Digest as _, Sha256};
            let digest = Sha256::digest(serde_json::to_vec(&(
                &settings.allowed_host,
                &settings.debug,
            ))?);
            format!("{digest:x}")[..16].to_owned()
        };
        let spawner = self.launcher.configure(settings).await?;
        let state = Arc::new(State {
            settings: settings.clone(),
            allowed: Arc::new(allowed),
            debug_allowed: Arc::new(debug_allowed),
            policy,
            denial_hint: *self.denial_hint.lock().expect("denial hint"),
            reporter: Arc::clone(&self.reporter),
            spawner,
            sessions: Mutex::default(),
            order: Mutex::default(),
            tombstones: Mutex::default(),
        });
        let listen = self.config.listen;
        let listener = TcpListener::bind(listen)
            .await
            .with_context(|| format!("Cannot bind {listen}"))?;
        tracing::info!("Browser service on {listen}");
        let task = tokio::spawn(serve(listener, Arc::clone(&state))).abort_handle();
        *self.running.lock().expect("running") = Some((state, task));
        Ok(())
    }

    /// Ends the newest session to relieve memory pressure; false when none is open.
    pub fn shed(&self) -> bool {
        let Some(state) = self
            .running
            .lock()
            .expect("running")
            .as_ref()
            .map(|(state, _)| Arc::clone(state))
        else {
            return false;
        };
        let newest = state.order.lock().expect("order").last().cloned();
        let session = newest.and_then(|id| state.session(&id));
        match session {
            Some(session) => {
                tracing::warn!(session = session.id, "Ending the newest browser session");
                session.end(EndReason::MemoryPressure);
                true
            }
            None => false,
        }
    }
}

impl State {
    fn session(&self, id: &str) -> Option<Arc<Session>> {
        self.sessions
            .lock()
            .expect("sessions")
            .get(id)
            .cloned()
            .flatten()
    }

    fn owned_session(&self, id: &str, root: &str) -> Option<Arc<Session>> {
        self.session(id)
            .filter(|session| root_execution_id(&session.execution_id) == root)
    }

    fn owned_tombstone(&self, id: &str, root: &str) -> Option<Tombstone> {
        self.tombstones
            .lock()
            .expect("tombstones")
            .iter()
            .find(|tombstone| tombstone.id == id && tombstone.root_execution_id == root)
            .cloned()
    }

    async fn end_all(&self, reason: EndReason) {
        let sessions: Vec<_> = self
            .sessions
            .lock()
            .expect("sessions")
            .values()
            .flatten()
            .cloned()
            .collect();
        for session in &sessions {
            session.end(reason);
        }
        // Teardown removes each session.
        for _ in 0..100 {
            if self.sessions.lock().expect("sessions").is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tracing::warn!("Browser sessions still ending");
    }

    /// Waits for a session's teardown, giving up after [`STARTUP`].
    async fn ended(&self, id: &str) {
        let deadline = tokio::time::Instant::now() + STARTUP;
        while self.sessions.lock().expect("sessions").contains_key(id)
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Reserves a slot under `max_sessions`.
    fn reserve(&self, id: &str) -> bool {
        let mut sessions = self.sessions.lock().expect("sessions");
        if sessions.len() >= self.settings.max_sessions as usize {
            return false;
        }
        sessions.insert(id.to_owned(), None);
        true
    }

    fn release(&self, id: &str, ended: Option<(EndReason, &Session)>) {
        if let Some((reason, session)) = ended {
            session.log.push(log::Event::Ended { reason });
            let mut tombstones = self.tombstones.lock().expect("tombstones");
            if tombstones.len() >= TOMBSTONES {
                tombstones.pop_front();
            }
            for tombstone in tombstones.iter_mut() {
                if !retained(tombstone.at) {
                    tombstone.log = None;
                }
            }
            tombstones.push_back(Tombstone {
                id: id.to_owned(),
                root_execution_id: root_execution_id(&session.execution_id).to_owned(),
                reason,
                at: SystemTime::now(),
                log: Some(Arc::clone(&session.log)),
            });
        }
        self.sessions.lock().expect("sessions").remove(id);
        self.order.lock().expect("order").retain(|open| open != id);
    }

    async fn create(self: &Arc<Self>, opened: Opened<'_>) -> Result<Arc<Session>> {
        let target = opened.target;
        let debug_port = self.settings.debug.as_ref().map(|debug| debug.port);
        let rules = match target {
            Target::Allowed => intercept::Rules::new(Arc::clone(&self.allowed), false, debug_port),
            Target::Debug if debug_port.is_none() => bail!(Refused(
                StatusCode::BAD_REQUEST,
                "Debug sessions are not enabled"
            )),
            Target::Debug => {
                intercept::Rules::new(Arc::clone(&self.debug_allowed), true, debug_port)
            }
        };
        if !rules.usable() {
            bail!(Refused(
                StatusCode::BAD_REQUEST,
                match target {
                    Target::Allowed => "No allowed_host entry for normal sessions",
                    Target::Debug => "No allowed_host entry for debug sessions",
                }
            ));
        }
        let id = session_id()?;
        if !self.reserve(&id) {
            bail!(Refused(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many browser sessions"
            ));
        }
        match self.start(&id, opened, Arc::new(rules)).await {
            Ok(session) => Ok(session),
            Err(error) => {
                self.release(&id, None);
                Err(error)
            }
        }
    }

    async fn start(
        self: &Arc<Self>,
        id: &str,
        opened: Opened<'_>,
        rules: Arc<intercept::Rules>,
    ) -> Result<Arc<Session>> {
        let log = Arc::new(log::Log::new(log::Reporting {
            reporter: Arc::clone(&self.reporter),
            session_id: id.to_owned(),
            policy: self.policy.clone(),
            denial_hint: self.denial_hint.map(|hint| (hint, rules.is_debug())),
            debug_port: self.settings.debug.as_ref().map(|debug| debug.port),
        }));
        let user_agent = opened
            .user_agent
            .or(self.settings.user_agent.as_deref())
            .unwrap_or(DEFAULT_USER_AGENT);
        let mut process = self
            .spawner
            .spawn(Spawn {
                session_id: id,
                user_agent,
                memory_mb: self.settings.session_memory_mb,
                rules: &rules,
                log: &log,
            })
            .await
            .context("Cannot start the browser")?;
        let socket = process.cdp_socket().to_owned();
        let opened_page = async {
            let client = connect(&socket, &log, opened.verbose_console).await?;
            steps::Page::open(client, rules, Arc::clone(&log)).await
        };
        let page = match opened_page.await {
            Ok(page) => page,
            Err(error) => {
                process.kill().await;
                return Err(error.context("Cannot start the browser"));
            }
        };
        let created_at = SystemTime::now();
        let session = Arc::new(Session {
            id: id.to_owned(),
            execution_id: opened.execution_id.to_owned(),
            target: opened.target,
            created_at,
            expires_at: created_at + Duration::from_secs(opened.ttl_s.into()),
            page: tokio::sync::Mutex::new(page),
            log,
            results: Mutex::default(),
            stop_reason: Mutex::default(),
            stop: Notify::new(),
        });
        self.sessions
            .lock()
            .expect("sessions")
            .insert(id.to_owned(), Some(Arc::clone(&session)));
        self.order.lock().expect("order").push(id.to_owned());
        tracing::info!(session = id, "Browser session started");
        let (state, monitored) = (Arc::clone(self), Arc::clone(&session));
        tokio::spawn(async move {
            let reason = {
                let mut ended = process.ended();
                let mut check = tokio::time::interval(EXPIRY_CHECK);
                loop {
                    tokio::select! {
                        reason = &mut ended => {
                            tracing::warn!(session = monitored.id, ?reason, "Browser ended");
                            break reason;
                        }
                        () = monitored.stop.notified() => {
                            break monitored.stop_reason.lock().expect("reason").unwrap_or(EndReason::Deleted);
                        }
                        _ = check.tick() => {
                            if SystemTime::now() >= monitored.expires_at {
                                break EndReason::Ttl;
                            }
                        }
                    }
                }
            };
            process.kill().await;
            state.release(&monitored.id, Some((reason, &monitored)));
            tracing::info!(session = monitored.id, ?reason, "Browser session ended");
        });
        Ok(session)
    }
}

/// What a new session was asked for.
struct Opened<'a> {
    execution_id: &'a str,
    target: Target,
    ttl_s: u32,
    user_agent: Option<&'a str>,
    verbose_console: bool,
}

/// 256 random bits as 64 hex digits.
fn session_id() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|err| anyhow::anyhow!("Cannot generate a session ID: {err}"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Connects once the browser listens, within [`STARTUP`].
async fn connect(socket: &Path, log: &Arc<Log>, verbose_console: bool) -> Result<cdp::Client> {
    let deadline = tokio::time::Instant::now() + STARTUP;
    loop {
        match cdp::Client::connect(socket, Arc::clone(log), verbose_console).await {
            Ok(client) => return Ok(client),
            Err(error) if tokio::time::Instant::now() >= deadline => {
                return Err(error.context("Browser did not start"));
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
}

/// An error answered with its status instead of 500.
#[derive(Debug)]
struct Refused(StatusCode, &'static str);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.1)
    }
}

impl std::error::Error for Refused {}

type Reply = Response<Full<Bytes>>;

fn reply(status: StatusCode, body: &Value) -> Reply {
    let mut response = Response::new(Full::new(Bytes::from(body.to_string())));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

fn error(status: StatusCode, message: &str) -> Reply {
    reply(status, &json!({"error": message}))
}

fn retained(ended_at: SystemTime) -> bool {
    ended_at
        .elapsed()
        .is_ok_and(|elapsed| elapsed < LOG_RETENTION)
}

fn timestamp(at: SystemTime) -> String {
    time::OffsetDateTime::from(at)
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

async fn serve(listener: TcpListener, state: Arc<State>) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            let service = hyper::service::service_fn(move |request| {
                let state = Arc::clone(&state);
                async move { Ok::<_, std::convert::Infallible>(handle(&state, request).await) }
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
    }
}

async fn body<T: for<'de> Deserialize<'de> + Default>(request: Request<Incoming>) -> Result<T> {
    let bytes = Limited::new(request.into_body(), MAX_REQUEST)
        .collect()
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?
        .to_bytes();
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    Ok(serde_json::from_slice(&bytes)?)
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct CreateRequest {
    #[serde(default)]
    verbose_console: bool,
    ttl_s: Option<u32>,
    user_agent: Option<String>,
    #[serde(default)]
    target: Target,
}

/// What a session may load.
#[derive(Deserialize, Serialize, Default, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Target {
    /// The normal `allowed_host` entries, never the debug server.
    #[default]
    Allowed,
    /// Only the loopback debug server, so no third-party page shares a session with it.
    Debug,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct StepsRequest {
    steps: Vec<steps::Step>,
}

async fn handle(state: &Arc<State>, request: Request<Incoming>) -> Reply {
    let path = request.uri().path().to_owned();
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    // Obelisk sets the header on calls from activities and webhooks; nothing else may call.
    let Some(caller) = caller(&request) else {
        return error(
            StatusCode::BAD_REQUEST,
            "Missing or invalid Obelisk-Int-Execution-Id header",
        );
    };
    let root = root_execution_id(&caller);
    match (request.method().clone(), segments.as_slice()) {
        (Method::GET, ["v1", "sessions"]) => list(state),
        (Method::POST, ["v1", "sessions"]) => create(state, caller, request).await,
        (Method::GET, ["v1", "sessions", id]) => status(state, id, root).await,
        (Method::DELETE, ["v1", "sessions", id]) => match state.session(id) {
            Some(session) => {
                session.end(EndReason::Deleted);
                // Frees the slot before answering, so a new session can start right away.
                state.ended(id).await;
                reply(StatusCode::OK, &json!({"id": id}))
            }
            None => missing(state, id, root),
        },
        (Method::POST, ["v1", "sessions", id, "steps"]) => {
            run_steps(state, id, root, request).await
        }
        (Method::GET, ["v1", "sessions", id, "log"]) => session_log(state, id, root, request.uri()),
        _ => error(StatusCode::NOT_FOUND, "Not found"),
    }
}

fn caller(request: &Request<Incoming>) -> Option<String> {
    let mut values = request.headers().get_all(EXECUTION_ID_HEADER).iter();
    match (values.next().map(HeaderValue::to_str), values.next()) {
        (Some(Ok(value)), None) if execution_id(value) => Some(value.to_owned()),
        _ => None,
    }
}

fn root_execution_id(id: &str) -> &str {
    id.split_once('.').map_or(id, |(root, _)| root)
}

/// Open sessions, oldest first.
fn list(state: &State) -> Reply {
    let order = state.order.lock().expect("order").clone();
    let sessions: Vec<Value> = order
        .iter()
        .filter_map(|id| state.session(id))
        .map(|session| {
            json!({
                "id": session.id,
                "execution_id": session.execution_id,
                "target": session.target,
                "created_at": timestamp(session.created_at),
                "expires_at": timestamp(session.expires_at),
            })
        })
        .collect();
    reply(StatusCode::OK, &json!({ "sessions": sessions }))
}

fn missing(state: &State, id: &str, root: &str) -> Reply {
    state
        .owned_tombstone(id, root)
        .map_or_else(no_session, |ended| gone(&ended))
}

fn no_session() -> Reply {
    error(StatusCode::NOT_FOUND, "No such session")
}

fn gone(ended: &Tombstone) -> Reply {
    reply(
        StatusCode::GONE,
        &json!({"error": "Session ended", "id": ended.id, "end_reason": ended.reason, "ended_at": timestamp(ended.at)}),
    )
}

fn default_ttl_s(max_ttl_s: u32) -> u32 {
    DEFAULT_TTL_S.min(max_ttl_s)
}

async fn create(state: &Arc<State>, caller: String, request: Request<Incoming>) -> Reply {
    let request: CreateRequest = match body(request).await {
        Ok(request) => request,
        Err(err) => return error(StatusCode::BAD_REQUEST, &format!("{err:#}")),
    };
    let ttl_s = request
        .ttl_s
        .unwrap_or(default_ttl_s(state.settings.max_ttl_s));
    if ttl_s == 0 || ttl_s > state.settings.max_ttl_s {
        return error(
            StatusCode::BAD_REQUEST,
            &format!("ttl_s must be between 1 and {}", state.settings.max_ttl_s),
        );
    }
    if let Some(user_agent) = &request.user_agent
        && !obelisknet_lightpanda_policy::user_agent(user_agent)
    {
        return error(
            StatusCode::BAD_REQUEST,
            "user_agent must be printable ASCII without Mozilla",
        );
    }
    match state
        .create(Opened {
            execution_id: &caller,
            ttl_s,
            user_agent: request.user_agent.as_deref(),
            target: request.target,
            verbose_console: request.verbose_console,
        })
        .await
    {
        Ok(session) => reply(
            StatusCode::CREATED,
            &json!({"id": session.id, "expires_at": timestamp(session.expires_at)}),
        ),
        Err(err) => match err.downcast_ref::<Refused>() {
            Some(Refused(status, message)) => error(*status, message),
            None => {
                tracing::error!("Browser session failed to start: {err:#}");
                error(StatusCode::SERVICE_UNAVAILABLE, &format!("{err:#}"))
            }
        },
    }
}

async fn status(state: &Arc<State>, id: &str, root: &str) -> Reply {
    let Some(session) = state.owned_session(id, root) else {
        return missing(state, id, root);
    };
    let mut body = json!({"id": id, "expires_at": timestamp(session.expires_at)});
    // A running batch holds the page; its URL is in that batch's result.
    if let Ok(page) = session.page.try_lock() {
        if let Ok((url, title)) = page.url_and_title().await {
            let secrets = session.log.secrets();
            body["url"] = steps::scrub_str(&url, &secrets).into();
            body["title"] = steps::scrub_str(&title, &secrets).into();
        }
    } else {
        body["busy"] = true.into();
    }
    reply(StatusCode::OK, &body)
}

/// What the session did so far, or until it ended; `?after=<seq>` returns only newer entries.
fn session_log(state: &State, id: &str, root: &str, uri: &hyper::Uri) -> Reply {
    let mut body = json!({"id": id});
    let log = if let Some(session) = state.owned_session(id, root) {
        body["state"] = "open".into();
        body["expires_at"] = timestamp(session.expires_at).into();
        Arc::clone(&session.log)
    } else if let Some(ended) = state.owned_tombstone(id, root) {
        let Some(log) = ended.log.as_ref().filter(|_| retained(ended.at)) else {
            return gone(&ended);
        };
        body["state"] = "ended".into();
        body["end_reason"] = json!(ended.reason);
        body["ended_at"] = timestamp(ended.at).into();
        Arc::clone(log)
    } else {
        return no_session();
    };
    let after = match uri.query().map(|query| {
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(key, _)| key == "after")
            .map(|(_, value)| value.parse::<u64>())
    }) {
        Some(Some(Err(_))) => {
            return error(StatusCode::BAD_REQUEST, "after must be a sequence number");
        }
        Some(Some(Ok(after))) => Some(after),
        _ => None,
    };
    let (entries, dropped) = log.entries(after);
    let mut entries = serde_json::to_value(entries).unwrap_or_default();
    steps::scrub(&mut entries, &log.secrets());
    body["dropped"] = dropped.into();
    body["entries"] = entries;
    reply(StatusCode::OK, &body)
}

async fn run_steps(state: &Arc<State>, id: &str, root: &str, request: Request<Incoming>) -> Reply {
    let Some(session) = state.owned_session(id, root) else {
        return missing(state, id, root);
    };
    let key = request
        .headers()
        .get("idempotency-key")
        .and_then(|key| key.to_str().ok())
        .map(str::to_owned);
    let Ok(mut page) = session.page.try_lock() else {
        return error(StatusCode::CONFLICT, "A batch is already running");
    };
    if let Some(key) = &key
        && let Some((_, cached)) = session
            .results
            .lock()
            .expect("results")
            .iter()
            .find(|(cached, _)| cached == key)
    {
        let mut response = Response::new(Full::new(cached.clone()));
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        return response;
    }
    let request: StepsRequest = match body(request).await {
        Ok(request) => request,
        Err(err) => return error(StatusCode::BAD_REQUEST, &format!("{err:#}")),
    };
    if request.steps.len() > MAX_STEPS {
        return error(
            StatusCode::BAD_REQUEST,
            &format!("At most {MAX_STEPS} steps per batch"),
        );
    }
    if let Err(err) = steps::validate(&request.steps) {
        return error(StatusCode::BAD_REQUEST, &format!("{err:#}"));
    }
    let started_at = SystemTime::now();
    let mut results = Vec::with_capacity(request.steps.len());
    for step in &request.steps {
        if let Some(secret) = step.secret() {
            session.log.add_secret(secret);
        }
        let outcome = page.run(step).await;
        let secrets = session.log.secrets();
        let mut result = steps::StepResult {
            op: step.op(),
            ..Default::default()
        };
        match outcome {
            Ok(Some(mut value)) => {
                result.truncated = steps::scrub(&mut value, &secrets);
                result.value = Some(value);
            }
            Ok(None) => {}
            Err(err) => result.error = Some(steps::scrub_str(&format!("{err:#}"), &secrets)),
        }
        let failed = result.error.is_some();
        results.push(result);
        if failed || page.closed() {
            break;
        }
    }
    // The browser can drop the connection and keep running, as its watchdog does on a script
    // stalled by memory reclaim; the session is unusable but would hold its slot until the TTL.
    if page.closed() {
        session.end(EndReason::Crashed);
    }
    let secrets = session.log.secrets();
    let (url, title) = page.url_and_title().await.unwrap_or_default();
    let (url, title) = (
        steps::scrub_str(&url, &secrets),
        steps::scrub_str(&title, &secrets),
    );
    session.log.push(log::Event::Batch {
        started_at,
        ops: results.iter().map(|result| result.op).collect(),
        error: results.iter().find_map(|result| result.error.clone()),
        url: url.clone(),
        title: title.clone(),
    });
    let body = json!({
        "results": results,
        "url": url,
        "title": title,
        "denied_hosts": session.log.take_denied_hosts(),
        "denied_requests": session
            .log
            .take_denied_requests()
            .iter()
            .map(|request| steps::scrub_str(request, &secrets))
            .collect::<Vec<_>>(),
    });
    let bytes = Bytes::from(body.to_string());
    if let Some(key) = key {
        let mut cached = session.results.lock().expect("results");
        if cached.len() >= IDEMPOTENCY_KEYS {
            cached.pop_front();
        }
        cached.push_back((key, bytes.clone()));
    }
    let mut response = Response::new(Full::new(bytes));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_ttl_is_five_minutes_within_max_ttl() {
        assert_eq!(default_ttl_s(1800), 300);
        assert_eq!(default_ttl_s(60), 60);
    }

    const FORM: &str = r#"<!doctype html><title>Sign in</title>
<link rel=stylesheet href="https://denied.invalid/style.css">
<style>.hidden { display: none }</style>
<script>
console.info('info on load');
console.log('log on load');
console.debug('debug on load');
console.warn('on load', 42);
console.error('error on load');
throw new Error('page script failed');
</script>
<script>Promise.reject(new Error('page promise rejected'))</script>
<h1>Sign in</h1>
<form action="/done" method="get">
<label for=user>User</label><input id=user name=user>
<input name=pass type=password placeholder=Password>
<select name=color aria-label=Color><option value=r>Red</option><option value=g>Green</option></select>
<label><input type=checkbox name=keep value=yes> Keep me</label>
<button type=submit>Go</button>
<button class=hidden>Hidden</button>
</form>
<script>fetch('/blocked', {method: 'POST', body: 'x'}).catch(() => {})</script>"#;

    /// Every way a page makes requests, each to a `/x-` path no entry allows. Re-run on each
    /// Lightpanda upgrade: a new request path that skips interception fails here.
    const PROBE: &str = r#"<!doctype html><title>Probe</title>
<link rel=stylesheet href="/x-style.css">
<link rel=preload href="/x-preload" as=fetch>
<script src="/x-script.js"></script>
<img src="/x-img.png">
<iframe src="/x-frame"></iframe>
<form method=post action="/x-form"><input name=a value=1></form>
<script>
fetch('/x-fetch').catch(() => {});
fetch('/x-fetch-post', {method: 'POST', body: 'x'}).catch(() => {});
const xhr = new XMLHttpRequest(); xhr.open('DELETE', '/x-xhr'); xhr.send();
try { navigator.sendBeacon('/x-beacon', 'b'); } catch (e) {}
try { new EventSource('/x-sse'); } catch (e) {}
try { new Worker('/x-worker.js'); } catch (e) {}
try { new WebSocket('ws://' + location.host + '/x-ws'); } catch (e) {}
try { window.open('/x-popup'); } catch (e) {}
import('/x-module.js').catch(() => {});
setTimeout(() => document.forms[0].submit(), 200);
</script>"#;

    /// Serves `FORM` at `/`, `PROBE` at `/probe` and echoes the query string elsewhere,
    /// recording each request's path.
    async fn site() -> (u16, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let served = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&served);
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let served = Arc::clone(&recorded);
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(move |request: Request<Incoming>| {
                        served.lock().unwrap().push(request.uri().path().to_owned());
                        async move {
                            let body = match request.uri().path() {
                                "/" => FORM.to_owned(),
                                "/probe" => PROBE.to_owned(),
                                _ => format!(
                                    "<title>Done</title><p id=query>{}</p>",
                                    request.uri().query().unwrap_or_default()
                                ),
                            };
                            let mut response = Response::new(Full::new(Bytes::from(body)));
                            response.headers_mut().insert(
                                header::CONTENT_TYPE,
                                HeaderValue::from_static("text/html"),
                            );
                            Ok::<_, std::convert::Infallible>(response)
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        (port, served)
    }

    /// Obelisk's system event API: records each POST's authorization and body.
    async fn fake_obelisk() -> (u16, Arc<Mutex<Vec<(String, Value)>>>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let posted = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&posted);
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let posted = Arc::clone(&recorded);
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(move |request: Request<Incoming>| {
                        let posted = Arc::clone(&posted);
                        async move {
                            assert_eq!(request.uri().path(), "/v1/admin/system-events");
                            let auth = request
                                .headers()
                                .get(header::AUTHORIZATION)
                                .and_then(|value| value.to_str().ok())
                                .unwrap_or_default()
                                .to_owned();
                            let body = request.into_body().collect().await.unwrap().to_bytes();
                            posted
                                .lock()
                                .unwrap()
                                .push((auth, serde_json::from_slice(&body).unwrap()));
                            let mut response = Response::new(Full::new(Bytes::new()));
                            *response.status_mut() = StatusCode::NO_CONTENT;
                            Ok::<_, std::convert::Infallible>(response)
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        (port, posted)
    }

    async fn steps(client: &reqwest::Client, base: &str, id: &str, steps: Value) -> Value {
        client
            .post(format!("{base}/{id}/steps"))
            .json(&json!({ "steps": steps }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    /// Runs Lightpanda unconfined: tests only, launchers live with their consumers.
    struct Direct {
        lightpanda: std::path::PathBuf,
        root: std::path::PathBuf,
    }

    struct DirectProcess {
        child: tokio::process::Child,
        dir: std::path::PathBuf,
        socket: std::path::PathBuf,
    }

    impl Launcher for Direct {
        type Spawner = Direct;
        async fn configure(&self, _: &Settings) -> Result<Direct> {
            Ok(Direct {
                lightpanda: self.lightpanda.clone(),
                root: self.root.clone(),
            })
        }
    }

    impl Spawner for Direct {
        type Process = DirectProcess;
        async fn spawn(&self, spawn: Spawn<'_>) -> Result<DirectProcess> {
            let dir = self.root.join(spawn.session_id);
            std::fs::create_dir_all(&dir)?;
            let socket = dir.join("cdp.sock");
            let child = tokio::process::Command::new(&self.lightpanda)
                .args(lightpanda_args(&socket, spawn.user_agent, spawn.memory_mb))
                .envs(LIGHTPANDA_ENV)
                .kill_on_drop(true)
                .spawn()?;
            Ok(DirectProcess { child, dir, socket })
        }
    }

    impl Process for DirectProcess {
        fn cdp_socket(&self) -> &Path {
            &self.socket
        }
        async fn ended(&mut self) -> EndReason {
            let _ = self.child.wait().await;
            EndReason::Crashed
        }
        async fn kill(mut self) {
            let _ = self.child.kill().await;
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// Drives a real browser through the service: needs a Lightpanda binary in `LIGHTPANDA`.
    #[tokio::test]
    #[ignore = "needs Lightpanda"]
    async fn session_runs_steps() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let (port, served) = site().await;
        let (debug_port, debug_served) = site().await;
        // Short enough for socket paths.
        let root = std::path::PathBuf::from(format!("/tmp/browser-{}", std::process::id()));
        let listen = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let browser = Service::new(
            Direct {
                lightpanda: std::env::var("LIGHTPANDA").expect("LIGHTPANDA").into(),
                root: root.clone(),
            },
            Config { listen },
        );
        browser.set_denial_hint(|debug, origin, method| format!("{debug} {origin} {method}"));
        let settings = Settings {
            allowed_host: vec![AllowedHostEntry {
                pattern: format!("http://localhost:{port}"),
                methods: vec!["GET".to_owned()],
                request_url_regex: Some(format!("^GET http://localhost:{port}/(done|probe)?$")),
            }],
            // The debug page and its POST /blocked are allowed; other debug paths are not.
            debug: Some(DebugSettings {
                port: debug_port,
                allowed_host: vec![AllowedHostEntry {
                    pattern: format!("http://127.0.0.1:{debug_port}"),
                    methods: vec!["*".to_owned()],
                    request_url_regex: Some("^(GET http://[^/]+/|POST .*/blocked)$".to_owned()),
                }],
            }),
            max_sessions: 1,
            session_memory_mb: 256,
            max_ttl_s: 60,
            user_agent: None,
        };
        let (obelisk_port, posted) = fake_obelisk().await;
        browser.set_obelisk_api(
            format!("http://127.0.0.1:{obelisk_port}"),
            "boot-token".to_owned(),
        );
        browser.configure(Some(&settings)).await.unwrap();
        let caller = "E_01KAV3D5R8X1M8C2Y6Y0Q8ZJ9T.o:1_0";
        let anonymous = reqwest::Client::new()
            .get(format!("http://{listen}/v1/sessions"))
            .send()
            .await
            .unwrap();
        assert_eq!(anonymous.status(), StatusCode::BAD_REQUEST);
        let client_for = |execution| {
            reqwest::Client::builder()
                .default_headers(
                    [(
                        header::HeaderName::from_static(EXECUTION_ID_HEADER),
                        HeaderValue::from_static(execution),
                    )]
                    .into_iter()
                    .collect(),
                )
                .build()
                .unwrap()
        };
        let client = client_for(caller);
        let sibling = client_for("E_01KAV3D5R8X1M8C2Y6Y0Q8ZJ9T.n:tools_7.o:1_0");
        let other_root = client_for("E_01KAV3D5R8X1M8C2Y6Y0Q8ZJ9V");
        let base = format!("http://{listen}/v1/sessions");
        let created: Value = client
            .post(&base)
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let id = created["id"].as_str().unwrap();
        let full = client.post(&base).json(&json!({})).send().await.unwrap();
        assert_eq!(full.status(), StatusCode::TOO_MANY_REQUESTS);
        let listed: Value = other_root
            .get(&base)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(listed["sessions"].as_array().unwrap().len(), 1, "{listed}");
        assert_eq!(listed["sessions"][0]["id"], id);
        assert_eq!(listed["sessions"][0]["execution_id"], caller);
        assert_eq!(listed["sessions"][0]["target"], "allowed");

        let session_url = format!("{base}/{id}");
        let log_url = format!("{session_url}/log");
        for url in [&session_url, &log_url] {
            let response = other_root.get(url).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }
        let response = other_root
            .post(format!("{session_url}/steps"))
            .json(&json!({"steps": []}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        let batch = steps(
            &sibling,
            &base,
            id,
            json!([
                    {"op": "goto", "url": format!("http://localhost:{port}/")},
                    // Same document: no load event.
                    {"op": "goto", "url": format!("http://localhost:{port}/#form"), "timeout_ms": 5000},
                    {"op": "evaluate", "expression": "location.hash"},
                    {"op": "text", "locator": {"role": "heading"}},
                    {"op": "fill", "locator": {"label": "User"}, "value": "alice"},
                    {"op": "fill", "locator": {"placeholder": "Password"}, "value": "hun&ter 22",
                        "sensitive": true},
                    {"op": "select", "locator": {"label": "Color"}, "values": ["Green"]},
                    {"op": "check", "locator": {"label": "Keep me"}},
                    {"op": "count", "locator": {"role": "button"}},
                    {"op": "click", "locator": {"role": "button", "name": "Go"}},
                    {"op": "wait_for", "url": "**/done?*"},
                    {"op": "text", "locator": {"css": "#query"}},
                    {"op": "evaluate", "expression": "navigator.userAgent"},
            ]),
        )
        .await;
        eprintln!("{batch:#}");
        let results = batch["results"].as_array().unwrap();
        assert!(results.iter().all(|result| result["error"].is_null()));
        assert_eq!(results[2]["value"], "#form");
        assert_eq!(results[3]["value"], "Sign in");
        assert_eq!(results[6]["value"], json!(["g"]));
        // The hidden button is not counted.
        assert_eq!(results[8]["value"], 1);
        // The submitted password is redacted in its form-encoded shape.
        let query = results[11]["value"].as_str().unwrap();
        assert!(
            query.contains("user=alice&pass=[REDACTED]&color=g&keep=yes"),
            "{query}"
        );
        assert!(batch["url"].as_str().unwrap().contains("pass=[REDACTED]&"));
        assert_eq!(results[12]["value"], DEFAULT_USER_AGENT);
        assert_eq!(batch["title"], "Done");
        assert_eq!(
            sibling.get(&session_url).send().await.unwrap().status(),
            StatusCode::OK
        );
        // Interception refuses what a connection filter would, so it never sees it.
        assert_eq!(batch["denied_hosts"], json!([]));
        assert_eq!(
            batch["denied_requests"],
            json!([
                "GET https://denied.invalid/style.css",
                format!("POST http://localhost:{port}/blocked"),
            ])
        );

        let batch = steps(&client, &base, id, json!([
            {"op": "goto", "url": format!("http://localhost:{port}/probe")},
            {"op": "evaluate", "expression": "new Promise(resolve => setTimeout(() => resolve(document.title), 1500))"},
        ]))
        .await;
        eprintln!("{batch:#}");
        let leaked: Vec<_> = served
            .lock()
            .unwrap()
            .iter()
            .filter(|path| path.starts_with("/x-"))
            .cloned()
            .collect();
        assert!(
            leaked.is_empty(),
            "requests skipped interception: {leaked:?}"
        );
        let denied = batch["denied_requests"].as_array().unwrap();
        for request in [
            format!("GET http://localhost:{port}/x-fetch"),
            format!("POST http://localhost:{port}/x-fetch-post"),
            format!("DELETE http://localhost:{port}/x-xhr"),
            format!("GET http://localhost:{port}/x-script.js"),
            format!("GET http://localhost:{port}/x-style.css"),
        ] {
            assert!(denied.contains(&json!(request)), "{request} not denied");
        }

        // The log keeps what each batch's response hands over only once.
        let log = |after: Option<u64>| {
            let url = match after {
                Some(after) => format!("{base}/{id}/log?after={after}"),
                None => format!("{base}/{id}/log"),
            };
            let client = sibling.clone();
            async move {
                client
                    .get(url)
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap()
                    .json::<Value>()
                    .await
                    .unwrap()
            }
        };
        let open = log(None).await;
        assert_eq!(open["state"], "open");
        assert_eq!(open["dropped"], 0);
        let entries = open["entries"].as_array().unwrap();
        let page_error = |message: &str| {
            entries
                .iter()
                .find(|e| e["kind"] == "page_error" && e["message"] == message)
                .unwrap()
        };
        let exception = page_error("Error: page script failed");
        assert_eq!(exception["unhandled_rejection"], false);
        assert_eq!(exception["url"], format!("http://localhost:{port}/"));
        assert!(exception["line"].as_u64().unwrap() > 0);
        assert!(exception["column"].as_u64().unwrap() > 0);
        assert_eq!(
            page_error("Error: page promise rejected")["unhandled_rejection"],
            true
        );
        let consoles: Vec<_> = entries.iter().filter(|e| e["kind"] == "console").collect();
        assert!(
            consoles
                .iter()
                .any(|e| e["level"] == "warn" && e["message"] == "on load 42")
        );
        assert!(
            consoles
                .iter()
                .any(|e| e["level"] == "error" && e["message"] == "error on load")
        );
        assert!(
            consoles
                .iter()
                .all(|e| e["level"] == "warn" || e["level"] == "error")
        );
        let find = |kind: &str, url: &str| {
            entries
                .iter()
                .find(|entry| entry["kind"] == kind && entry["url"] == url)
                .unwrap_or_else(|| panic!("no {kind} {url} in {entries:#?}"))
        };
        let style = find("request", "https://denied.invalid/style.css");
        assert_eq!(style["denied_by"], "host");
        assert_eq!(style["method"], "GET");
        let fetch = find("request", &format!("http://localhost:{port}/x-fetch"));
        assert_eq!(fetch["denied_by"], "request");
        let probe = find("request", &format!("http://localhost:{port}/probe"));
        assert!(probe.get("denied_by").is_none(), "{probe}");
        assert_eq!(probe["resource_type"], "Document");

        // Denials are system events too, one per method, origin and reason.
        let events = posted.lock().unwrap().clone();
        assert!(
            events.iter().all(|(auth, _)| auth == "Bearer boot-token"),
            "{events:#?}"
        );
        let denied = |host: &str, method: &str, denied_by: &str| {
            events
                .iter()
                .map(|(_, event)| event)
                .filter(|event| {
                    event["code"] == "ext.browser.request.denied"
                        && event["details"]["host"] == host
                        && event["details"]["method"] == method
                        && event["details"]["denied_by"] == denied_by
                })
                .collect::<Vec<_>>()
        };
        let style = denied("denied.invalid", "GET", "host");
        assert_eq!(style.len(), 1, "{events:#?}");
        assert_eq!(style[0]["level"], "warning");
        assert_eq!(style[0]["details"]["session_id"], id);
        assert_eq!(
            style[0]["details"]["url"],
            "https://denied.invalid/style.css"
        );
        assert_eq!(
            style[0]["details"]["app_toml"],
            "false https://denied.invalid GET"
        );
        // Many probe GETs, one event.
        assert_eq!(
            denied("localhost", "GET", "request").len(),
            1,
            "{events:#?}"
        );
        assert_eq!(
            denied("localhost", "POST", "request").len(),
            1,
            "{events:#?}"
        );
        let batch = entries
            .iter()
            .rfind(|entry| entry["kind"] == "batch")
            .unwrap();
        assert_eq!(batch["ops"], json!(["goto", "evaluate"]));
        assert!(batch["started_at"].as_str().unwrap() < batch["at"].as_str().unwrap());
        let last = entries.last().unwrap()["seq"].as_u64().unwrap();
        assert_eq!(log(Some(last)).await["entries"], json!([]));
        assert_eq!(
            log(Some(last - 1)).await["entries"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let scheduled = steps(&client, &base, id, json!([
            {"op":"evaluate","expression":"setTimeout(() => console.warn('timer hun&ter 22'), 150); 'scheduled'"},
            {"op":"evaluate","expression":"throw new Error('step exception')"}
        ])).await;
        assert_eq!(
            scheduled["results"],
            json!([
                {"op":"evaluate","value":"scheduled"},
                {"op":"evaluate","error":"Error: step exception"}
            ])
        );
        let last = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let updates = log(Some(last)).await;
                let entries = updates["entries"].as_array().unwrap();
                if let Some(timer) = entries.iter().find(|e| e["message"] == "timer [REDACTED]") {
                    assert_eq!(timer["level"], "warn");
                    return entries.last().unwrap()["seq"].as_u64().unwrap();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("timer should reach the log between batches");
        let bad = client
            .get(format!("{base}/{id}/log?after=x"))
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

        // A debug session reaches only the debug listener.
        let debug: Value = client
            .post(&base)
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(debug["error"], "Too many browser sessions");
        let deleted = other_root.delete(&session_url).send().await.unwrap();
        assert!(deleted.status().is_success());
        let gone = sibling.get(&session_url).send().await.unwrap();
        assert_eq!(gone.status(), StatusCode::GONE);
        assert_eq!(gone.json::<Value>().await.unwrap()["end_reason"], "deleted");
        for url in [&session_url, &log_url] {
            let response = other_root.get(url).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }
        // An ended session's log stays readable.
        let ended = log(Some(last)).await;
        assert_eq!(ended["state"], "ended");
        assert_eq!(ended["end_reason"], "deleted");
        assert_eq!(ended["entries"][0]["kind"], "ended");
        assert_eq!(ended["entries"][0]["reason"], "deleted");
        let unknown = client.get(format!("{base}/nope/log")).send().await.unwrap();
        assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
        let debug: Value = client
            .post(&base)
            .json(&json!({"target": "debug", "verbose_console": true}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let debug_id = debug["id"].as_str().unwrap();
        let batch = steps(
            &client,
            &base,
            debug_id,
            json!([
                {"op": "goto", "url": format!("http://127.0.0.1:{debug_port}/")},
                {"op": "text", "locator": {"role": "heading"}},
                {"op": "goto", "url": format!("http://127.0.0.1:{debug_port}/done")},
            ]),
        )
        .await;
        eprintln!("{batch:#}");
        assert_eq!(batch["results"][1]["value"], "Sign in");
        let debug_log = client
            .get(format!("{base}/{debug_id}/log"))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        for level in ["info", "log", "debug"] {
            assert!(
                debug_log["entries"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|e| e["kind"] == "console"
                        && e["level"] == level
                        && e["message"] == format!("{level} on load")),
                "{debug_log}"
            );
        }
        // The debug entry allows the page's own POST, not other debug paths; nothing elsewhere.
        let reached = debug_served.lock().unwrap().clone();
        assert!(reached.contains(&"/blocked".to_owned()), "{reached:?}");
        assert!(!reached.contains(&"/done".to_owned()), "{reached:?}");
        let denied = batch["denied_requests"].as_array().unwrap();
        assert!(denied.contains(&json!("GET https://denied.invalid/style.css")));
        assert!(denied.contains(&json!(format!("GET http://127.0.0.1:{debug_port}/done"))));
        let batch = steps(
            &client,
            &base,
            debug_id,
            json!([{"op": "goto", "url": format!("http://localhost:{port}/")}]),
        )
        .await;
        assert_eq!(
            batch["denied_requests"],
            json!([format!("GET http://localhost:{port}/")])
        );
        client
            .delete(format!("{base}/{debug_id}"))
            .send()
            .await
            .unwrap();
        let again = client.post(&base).json(&json!({})).send().await.unwrap();
        assert_eq!(again.status(), StatusCode::CREATED);
        browser.configure(None).await.unwrap();
        let _ = std::fs::remove_dir_all(root);
    }
}
