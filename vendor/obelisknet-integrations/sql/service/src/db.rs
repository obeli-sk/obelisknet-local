//! The database file: one writer, a few query-only readers, migrations and sync-on-commit.
use crate::hrana::{self, Budget, PipelineRequest, PipelineResponse};
use anyhow::{Context as _, Result};
use obelisknet_sql_policy::{Applied, HISTORY_TABLE, Migration};
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::{Connection, OpenFlags};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Semaphore, watch};

pub type SyncFuture<'a> = Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

/// Makes committed writes durable before they are acknowledged, e.g. by a Litestream sync.
pub trait Syncer: Send + Sync + 'static {
    fn sync(&self) -> SyncFuture<'_>;
}

pub struct Options {
    pub path: PathBuf,
    /// `PRAGMA max_page_count` of every connection.
    pub max_page_count: Option<u64>,
    /// A request running longer is interrupted.
    pub timeout: Duration,
    pub readers: usize,
    /// Bytes of row values one response may carry.
    pub max_response_bytes: usize,
}

impl Options {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            max_page_count: None,
            timeout: Duration::from_secs(5),
            readers: 4,
            max_response_bytes: 16 << 20,
        }
    }
}

/// What a caller may do with the database.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
}

/// A failure of the whole pipeline, answered with its HTTP status.
#[derive(Debug)]
pub struct PipelineError {
    pub status: u16,
    pub message: String,
}

impl PipelineError {
    fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

struct Conn {
    conn: Connection,
    /// Milliseconds after `base` at which the running request is interrupted.
    deadline: Arc<AtomicU64>,
    base: Instant,
}

impl Conn {
    fn open(options: &Options, read_only: bool) -> Result<Self> {
        let conn = Connection::open_with_flags(
            &options.path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_URI,
        )
        .with_context(|| format!("Opening {}", options.path.display()))?;
        conn.busy_timeout(options.timeout)?;
        conn.pragma_update(None, "journal_mode", "wal")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        if let Some(pages) = options.max_page_count {
            conn.pragma_update(None, "max_page_count", i64::try_from(pages)?)?;
        }
        if read_only {
            conn.pragma_update(None, "query_only", true)?;
        }
        let deadline = Arc::new(AtomicU64::new(u64::MAX));
        let base = Instant::now();
        let mut conn = conn;
        {
            let deadline = deadline.clone();
            conn.progress_handler(
                1000,
                Some(move || {
                    u64::try_from(base.elapsed().as_millis())
                        .is_ok_and(|now| now > deadline.load(Ordering::Relaxed))
                }),
            )?;
        }
        conn.authorizer(Some(authorize))?;
        Ok(Self {
            conn,
            deadline,
            base,
        })
    }

    fn run(
        &self,
        request: &PipelineRequest,
        timeout: Duration,
        budget: &mut Budget,
    ) -> Result<Vec<hrana::StreamResult>, PipelineError> {
        let deadline = self.base.elapsed() + timeout;
        self.deadline.store(
            u64::try_from(deadline.as_millis()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
        let results = hrana::run(&self.conn, &request.requests, budget);
        self.deadline.store(u64::MAX, Ordering::Relaxed);
        if !self.conn.is_autocommit() {
            let _ = self.conn.execute_batch("ROLLBACK");
            return Err(PipelineError::new(
                400,
                "Interactive transactions are not supported: the request ended inside a \
                 transaction, which was rolled back. Send the statements as one `batch`.",
            ));
        }
        Ok(results)
    }
}

/// Pragmas a request may read; none may be set except `defer_foreign_keys`.
const READ_PRAGMAS: &[&str] = &[
    "collation_list",
    "compile_options",
    "data_version",
    "foreign_key_check",
    "foreign_key_list",
    "foreign_keys",
    "freelist_count",
    "function_list",
    "index_info",
    "index_list",
    "index_xinfo",
    "integrity_check",
    "max_page_count",
    "page_count",
    "page_size",
    "quick_check",
    "schema_version",
    "table_info",
    "table_list",
    "table_xinfo",
    "user_version",
];

fn authorize(context: AuthContext<'_>) -> Authorization {
    let history = |table: &str| table.eq_ignore_ascii_case(HISTORY_TABLE);
    match context.action {
        AuthAction::Attach { .. } | AuthAction::Detach { .. } => Authorization::Deny,
        AuthAction::Insert { table_name }
        | AuthAction::Delete { table_name }
        | AuthAction::Update { table_name, .. }
        | AuthAction::DropTable { table_name }
        | AuthAction::AlterTable { table_name, .. }
        | AuthAction::CreateTrigger { table_name, .. }
        | AuthAction::CreateIndex { table_name, .. }
            if history(table_name) =>
        {
            Authorization::Deny
        }
        AuthAction::Pragma {
            pragma_name,
            pragma_value,
        } => {
            let name = pragma_name.to_ascii_lowercase();
            let allowed = if pragma_value.is_none() {
                READ_PRAGMAS.contains(&name.as_str())
            } else {
                name == "defer_foreign_keys"
                    // Arguments of the introspection pragmas.
                    || [
                        "table_info",
                        "table_xinfo",
                        "index_info",
                        "index_xinfo",
                        "index_list",
                        "foreign_key_list",
                        "foreign_key_check",
                        "integrity_check",
                        "quick_check",
                        "table_list",
                    ]
                    .contains(&name.as_str())
            };
            if allowed {
                Authorization::Allow
            } else {
                Authorization::Deny
            }
        }
        _ => Authorization::Allow,
    }
}

/// Shares one sync among concurrent commits.
struct Coalescer {
    syncer: Arc<dyn Syncer>,
    state: Mutex<CoalesceState>,
    /// The last finished sync: the commit number it covered and whether it failed.
    finished: watch::Sender<(u64, Option<String>)>,
}

#[derive(Default)]
struct CoalesceState {
    committed: u64,
    running: bool,
}

impl Coalescer {
    fn commit(&self) -> u64 {
        let mut state = self.state.lock().unwrap();
        state.committed += 1;
        state.committed
    }

    async fn wait(&self, commit: u64) -> Result<()> {
        let mut finished = self.finished.subscribe();
        loop {
            let target = {
                let mut state = self.state.lock().unwrap();
                let (done, ref error) = *finished.borrow_and_update();
                if done >= commit {
                    return error
                        .clone()
                        .map_or(Ok(()), |error| Err(anyhow::anyhow!(error)));
                }
                if state.running {
                    None
                } else {
                    state.running = true;
                    Some(state.committed)
                }
            };
            match target {
                Some(target) => {
                    let result = self.syncer.sync().await;
                    self.state.lock().unwrap().running = false;
                    let error = result.as_ref().err().map(|error| format!("{error:#}"));
                    self.finished.send_replace((target, error));
                    return result;
                }
                None => {
                    let _ = finished.changed().await;
                }
            }
        }
    }
}

pub struct Database {
    options: Options,
    writer: Arc<tokio::sync::Mutex<Conn>>,
    readers: Mutex<Vec<Conn>>,
    reader_slots: Semaphore,
    migrating: AtomicBool,
    coalescer: Coalescer,
}

struct NoSync;

impl Syncer for NoSync {
    fn sync(&self) -> SyncFuture<'_> {
        Box::pin(async { Ok(()) })
    }
}

fn joined<T>(result: Result<T, tokio::task::JoinError>) -> Result<T, PipelineError> {
    result.map_err(|error| PipelineError::new(500, error.to_string()))
}

impl Database {
    /// Opens or creates the file; `syncer` runs after every request that wrote.
    pub fn open(options: Options, syncer: Option<Arc<dyn Syncer>>) -> Result<Arc<Self>> {
        if let Some(parent) = options.path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("Creating {}", parent.display()))?;
        }
        let writer = Conn::open(&options, false)?;
        Ok(Arc::new(Self {
            reader_slots: Semaphore::new(options.readers.max(1)),
            options,
            writer: Arc::new(tokio::sync::Mutex::new(writer)),
            readers: Mutex::default(),
            migrating: AtomicBool::new(false),
            coalescer: Coalescer {
                syncer: syncer.unwrap_or_else(|| Arc::new(NoSync)),
                state: Mutex::default(),
                finished: watch::Sender::new((0, None)),
            },
        }))
    }

    pub fn path(&self) -> &std::path::Path {
        &self.options.path
    }

    fn budget(&self) -> Budget {
        Budget {
            response_bytes: self.options.max_response_bytes,
            wrote: false,
        }
    }

    pub async fn pipeline(
        self: &Arc<Self>,
        request: PipelineRequest,
        access: Access,
    ) -> Result<PipelineResponse, PipelineError> {
        if request.baton.is_some() {
            return Err(PipelineError::new(
                400,
                "Batons are not supported: every request is its own stream",
            ));
        }
        if self.migrating.load(Ordering::Relaxed) {
            return Err(PipelineError::new(503, "Migrations are running"));
        }
        let request = Arc::new(request);
        let read = {
            let _slot = self.reader_slots.acquire().await.expect("never closed");
            let (this, request) = (self.clone(), request.clone());
            joined(tokio::task::spawn_blocking(move || this.read(&request, access)).await)??
        };
        let results = match read {
            Some(results) => results,
            None => {
                let writer = self.writer.clone().lock_owned().await;
                let this = self.clone();
                let (results, commit) = joined(
                    tokio::task::spawn_blocking(move || {
                        let mut budget = this.budget();
                        let results = writer.run(&request, this.options.timeout, &mut budget);
                        (results, budget.wrote.then(|| this.coalescer.commit()))
                    })
                    .await,
                )?;
                let results = results?;
                if let Some(commit) = commit {
                    self.coalescer.wait(commit).await.map_err(|error| {
                        tracing::error!("Sync failed: {error:#}");
                        PipelineError::new(
                            503,
                            "The write was committed but could not be replicated",
                        )
                    })?;
                }
                results
            }
        };
        Ok(PipelineResponse {
            baton: None,
            base_url: None,
            results,
        })
    }

    /// Runs a pipeline on a reader when it only reads or `access` is read-only.
    fn read(
        &self,
        request: &PipelineRequest,
        access: Access,
    ) -> Result<Option<Vec<hrana::StreamResult>>, PipelineError> {
        let pooled = self.readers.lock().unwrap().pop();
        let conn = match pooled {
            Some(conn) => conn,
            None => Conn::open(&self.options, true)
                .map_err(|error| PipelineError::new(500, format!("{error:#}")))?,
        };
        let result = (access == Access::Read || hrana::read_only(&conn.conn, &request.requests))
            .then(|| conn.run(request, self.options.timeout, &mut self.budget()));
        self.readers.lock().unwrap().push(conn);
        result.transpose()
    }

    /// Applies pending migrations in one transaction and syncs; the API answers 503 meanwhile.
    pub async fn migrate(self: &Arc<Self>, migrations: Vec<Migration>) -> Result<Vec<String>> {
        let mut writer = self.writer.clone().lock_owned().await;
        self.migrating.store(true, Ordering::Relaxed);
        let this = self.clone();
        let applied = tokio::task::spawn_blocking(move || {
            let applied = apply(&this.options, &migrations);
            // A fresh writer does not keep a schema cache from before the migrations.
            let reopened = Conn::open(&this.options, false).map(|conn| *writer = conn);
            this.migrating.store(false, Ordering::Relaxed);
            reopened.and(applied)
        })
        .await??;
        if !applied.is_empty() {
            let commit = self.coalescer.commit();
            self.coalescer
                .wait(commit)
                .await
                .context("Syncing the migrations")?;
        }
        Ok(applied)
    }
}

/// The migrations of `migrations` that were applied now.
fn apply(options: &Options, migrations: &[Migration]) -> Result<Vec<String>> {
    let mut conn = Connection::open(&options.path)?;
    conn.busy_timeout(options.timeout)?;
    if let Some(pages) = options.max_page_count {
        conn.pragma_update(None, "max_page_count", i64::try_from(pages)?)?;
    }
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {HISTORY_TABLE}(version INT4 PRIMARY KEY, name VARCHAR(255), \
         applied_on VARCHAR(255), checksum VARCHAR(255))"
    ))?;
    let applied = tx
        .prepare(&format!(
            "SELECT version, name, checksum FROM {HISTORY_TABLE} ORDER BY version"
        ))?
        .query_map([], |row| {
            Ok(Applied {
                version: row.get(0)?,
                name: row.get(1)?,
                checksum: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let pending = obelisknet_sql_policy::pending(&applied, migrations)?;
    let mut names = Vec::new();
    for migration in pending {
        anyhow::ensure!(
            !hrana::first_keyword(&migration.sql).eq("VACUUM"),
            "Migration {migration}: VACUUM cannot run in a migration"
        );
        tx.execute_batch(&migration.sql)
            .with_context(|| format!("Migration {migration} failed"))?;
        tx.execute(
            &format!(
                "INSERT INTO {HISTORY_TABLE} (version, name, applied_on, checksum) VALUES (?, ?, ?, ?)"
            ),
            rusqlite::params![
                migration.version,
                migration.name,
                now_rfc3339(),
                migration.checksum()
            ],
        )?;
        names.push(migration.to_string());
    }
    tx.commit()?;
    Ok(names)
}

fn now_rfc3339() -> String {
    // SQLite formats the timestamp, so no date dependency is needed.
    Connection::open_in_memory()
        .and_then(|conn| {
            conn.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ')", [], |row| {
                row.get(0)
            })
        })
        .unwrap_or_default()
}
