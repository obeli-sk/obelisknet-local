//! Hrana pipeline messages and their execution on one connection.
use base64::Engine as _;
use base64::alphabet::STANDARD;
use base64::engine::DecodePaddingMode;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
use rusqlite::Connection;
use rusqlite::fallible_iterator::FallibleIterator as _;
use rusqlite::types::{Value as SqlValue, ValueRef};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Deserialize)]
pub struct PipelineRequest {
    pub baton: Option<String>,
    pub requests: Vec<StreamRequest>,
}

#[derive(Serialize)]
pub struct PipelineResponse {
    pub baton: Option<String>,
    pub base_url: Option<String>,
    pub results: Vec<StreamResult>,
}

/// Body of `POST /v3/cursor`.
#[derive(Deserialize)]
pub struct CursorRequest {
    pub baton: Option<String>,
    pub batch: Batch,
}

/// First line of a cursor response; entries follow, one JSON object per line.
#[derive(Serialize)]
pub struct CursorResponse {
    pub baton: Option<String>,
    pub base_url: Option<String>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CursorEntry {
    StepBegin {
        step: usize,
        cols: Vec<Col>,
    },
    StepEnd {
        affected_row_count: u64,
        #[serde(with = "optional_integer")]
        last_insert_rowid: Option<i64>,
    },
    StepError {
        step: usize,
        error: Error,
    },
    Row {
        row: Vec<Value>,
    },
    Error {
        error: Error,
    },
}

/// Replays the result of a cursor's batch as cursor entries; skipped steps produce none.
pub fn cursor_entries(result: StreamResult) -> Vec<CursorEntry> {
    let result = match result {
        StreamResult::Ok {
            response: StreamResponse::Batch { result },
        } => result,
        StreamResult::Error { error } => return vec![CursorEntry::Error { error }],
        StreamResult::Ok { .. } => {
            return vec![CursorEntry::Error {
                error: Error::new("Unexpected batch response", "INTERNAL"),
            }];
        }
    };
    let mut entries = Vec::new();
    let steps = result.step_results.into_iter().zip(result.step_errors);
    for (step, (stmt_result, error)) in steps.enumerate() {
        if let Some(error) = error {
            entries.push(CursorEntry::StepError { step, error });
        } else if let Some(stmt_result) = stmt_result {
            entries.push(CursorEntry::StepBegin {
                step,
                cols: stmt_result.cols,
            });
            entries.extend(
                stmt_result
                    .rows
                    .into_iter()
                    .map(|row| CursorEntry::Row { row }),
            );
            entries.push(CursorEntry::StepEnd {
                affected_row_count: stmt_result.affected_row_count,
                last_insert_rowid: stmt_result.last_insert_rowid,
            });
        }
    }
    entries
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamRequest {
    Close,
    Execute {
        stmt: Stmt,
    },
    Batch {
        batch: Batch,
    },
    Sequence {
        sql: Option<String>,
        sql_id: Option<i32>,
    },
    StoreSql {
        sql_id: i32,
        sql: String,
    },
    CloseSql {
        sql_id: i32,
    },
    Describe {
        sql: Option<String>,
        sql_id: Option<i32>,
    },
    GetAutocommit,
    #[serde(other)]
    Unsupported,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamResult {
    Ok { response: StreamResponse },
    Error { error: Error },
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamResponse {
    Close,
    Execute { result: StmtResult },
    Batch { result: BatchResult },
    Sequence,
    StoreSql,
    CloseSql,
    Describe { result: DescribeResult },
    GetAutocommit { is_autocommit: bool },
}

#[derive(Serialize)]
pub struct DescribeResult {
    pub params: Vec<DescribeParam>,
    pub cols: Vec<Col>,
    pub is_explain: bool,
    pub is_readonly: bool,
}

#[derive(Serialize)]
pub struct DescribeParam {
    pub name: Option<String>,
}

#[derive(Serialize, Clone, Debug)]
pub struct Error {
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

impl Error {
    fn new(message: impl Into<String>, code: &str) -> Self {
        Self {
            message: message.into(),
            code: Some(code.to_owned()),
        }
    }
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        let code = match &error {
            rusqlite::Error::SqliteFailure(failure, _) => match failure.code {
                rusqlite::ErrorCode::OperationInterrupted => "SQLITE_INTERRUPT",
                rusqlite::ErrorCode::ConstraintViolation => "SQLITE_CONSTRAINT",
                rusqlite::ErrorCode::DiskFull => "SQLITE_FULL",
                rusqlite::ErrorCode::ReadOnly => "SQLITE_READONLY",
                rusqlite::ErrorCode::AuthorizationForStatementDenied => "SQLITE_AUTH",
                rusqlite::ErrorCode::DatabaseBusy => "SQLITE_BUSY",
                _ => "SQLITE_ERROR",
            },
            _ => "SQLITE_ERROR",
        };
        let message = match &error {
            rusqlite::Error::SqliteFailure(_, Some(message)) => message.clone(),
            other => other.to_string(),
        };
        Self::new(message, code)
    }
}

#[derive(Deserialize)]
pub struct Stmt {
    pub sql: Option<String>,
    pub sql_id: Option<i32>,
    #[serde(default)]
    pub args: Vec<Value>,
    #[serde(default)]
    pub named_args: Vec<NamedArg>,
    pub want_rows: Option<bool>,
}

#[derive(Deserialize)]
pub struct NamedArg {
    pub name: String,
    pub value: Value,
}

#[derive(Deserialize)]
pub struct Batch {
    pub steps: Vec<BatchStep>,
}

#[derive(Deserialize)]
pub struct BatchStep {
    pub condition: Option<Condition>,
    pub stmt: Stmt,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Condition {
    Ok { step: usize },
    Error { step: usize },
    Not { cond: Box<Condition> },
    And { conds: Vec<Condition> },
    Or { conds: Vec<Condition> },
    IsAutocommit,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Value {
    Null,
    Integer {
        #[serde(with = "integer")]
        value: i64,
    },
    Float {
        value: f64,
    },
    Text {
        value: String,
    },
    Blob {
        base64: String,
    },
}

mod integer {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(value: &i64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(value)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Integer {
            Text(String),
            Number(i64),
        }
        match Integer::deserialize(deserializer)? {
            Integer::Text(text) => text.parse().map_err(D::Error::custom),
            Integer::Number(number) => Ok(number),
        }
    }
}

#[derive(Serialize)]
pub struct Col {
    pub name: Option<String>,
    pub decltype: Option<String>,
}

#[derive(Serialize)]
pub struct StmtResult {
    pub cols: Vec<Col>,
    pub rows: Vec<Vec<Value>>,
    pub affected_row_count: u64,
    #[serde(with = "optional_integer")]
    pub last_insert_rowid: Option<i64>,
}

mod optional_integer {
    use serde::Serializer;

    pub fn serialize<S: Serializer>(value: &Option<i64>, serializer: S) -> Result<S::Ok, S::Error> {
        match value {
            Some(value) => serializer.collect_str(value),
            None => serializer.serialize_none(),
        }
    }
}

#[derive(Serialize)]
pub struct BatchResult {
    pub step_results: Vec<Option<StmtResult>>,
    pub step_errors: Vec<Option<Error>>,
}

/// Bounds of one pipeline's execution.
pub struct Budget {
    /// Bytes of row values left for the response.
    pub response_bytes: usize,
    /// Whether a statement that may write ran.
    pub wrote: bool,
}

const MAX_SQL_BYTES: usize = 1 << 20;

/// Writes padded base64 and reads either form: the Rust libSQL client omits the padding.
const BASE64: GeneralPurpose = GeneralPurpose::new(
    &STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

fn to_sql(value: &Value) -> Result<SqlValue, Error> {
    Ok(match value {
        Value::Null => SqlValue::Null,
        Value::Integer { value } => SqlValue::Integer(*value),
        Value::Float { value } => SqlValue::Real(*value),
        Value::Text { value } => SqlValue::Text(value.clone()),
        Value::Blob { base64 } => SqlValue::Blob(
            BASE64
                .decode(base64)
                .map_err(|_| Error::new("Invalid base64 blob", "ARGS_INVALID"))?,
        ),
    })
}

fn from_sql(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(value) => Value::Integer { value },
        ValueRef::Real(value) => Value::Float { value },
        ValueRef::Text(text) => Value::Text {
            value: String::from_utf8_lossy(text).into_owned(),
        },
        ValueRef::Blob(blob) => Value::Blob {
            base64: BASE64.encode(blob),
        },
    }
}

fn value_size(value: &Value) -> usize {
    match value {
        Value::Text { value } => value.len(),
        Value::Blob { base64 } => base64.len(),
        _ => 8,
    }
}

/// The first keyword of a statement, upper-cased, after whitespace and comments.
pub fn first_keyword(sql: &str) -> String {
    let mut rest = sql;
    loop {
        rest = rest.trim_start();
        if let Some(comment) = rest.strip_prefix("--") {
            rest = comment.split_once('\n').map_or("", |(_, rest)| rest);
        } else if let Some(comment) = rest.strip_prefix("/*") {
            rest = comment.split_once("*/").map_or("", |(_, rest)| rest);
        } else {
            break;
        }
    }
    rest.chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect::<String>()
        .to_ascii_uppercase()
}

fn check_sql(sql: &str) -> Result<(), Error> {
    if sql.len() > MAX_SQL_BYTES {
        return Err(Error::new("SQL text is too long", "SQL_TOO_LONG"));
    }
    if first_keyword(sql) == "VACUUM" {
        return Err(Error::new("VACUUM is not allowed", "SQLITE_AUTH"));
    }
    Ok(())
}

/// SQL texts stored by `store_sql` earlier in the same pipeline.
pub type Stored = HashMap<i32, String>;

fn resolve<'a>(
    sql: Option<&'a str>,
    sql_id: Option<i32>,
    stored: &'a Stored,
) -> Result<&'a str, Error> {
    match (sql, sql_id) {
        (Some(sql), None) => Ok(sql),
        (None, Some(id)) => stored
            .get(&id)
            .map(String::as_str)
            .ok_or_else(|| Error::new(format!("SQL text {id} was not stored"), "SQL_NOT_FOUND")),
        _ => Err(Error::new(
            "Exactly one of `sql` and `sql_id` is required",
            "SQL_NOT_FOUND",
        )),
    }
}

fn columns(prepared: &rusqlite::Statement<'_>) -> Vec<Col> {
    prepared
        .columns()
        .map(|col| Col {
            name: Some(col.name().to_owned()),
            decltype: col.decl_type().map(str::to_owned),
        })
        .collect()
}

pub fn execute(
    conn: &Connection,
    stmt: &Stmt,
    stored: &Stored,
    budget: &mut Budget,
) -> Result<StmtResult, Error> {
    let sql = resolve(stmt.sql.as_deref(), stmt.sql_id, stored)?;
    check_sql(sql)?;
    let mut prepared = conn.prepare(sql)?;
    if !prepared.readonly() {
        budget.wrote = true;
    }
    if stmt.args.len() > prepared.parameter_count() {
        return Err(Error::new("Too many arguments", "ARGS_INVALID"));
    }
    for (index, arg) in stmt.args.iter().enumerate() {
        prepared.raw_bind_parameter(index + 1, to_sql(arg)?)?;
    }
    for arg in &stmt.named_args {
        let index = if arg.name.starts_with([':', '@', '$', '?']) {
            prepared.parameter_index(&arg.name)?
        } else {
            [":", "@", "$"]
                .iter()
                .map(|prefix| prepared.parameter_index(&format!("{prefix}{}", arg.name)))
                .find_map(|index| index.transpose())
                .transpose()?
        };
        let index = index.ok_or_else(|| {
            Error::new(format!("Unknown parameter `{}`", arg.name), "ARGS_INVALID")
        })?;
        prepared.raw_bind_parameter(index, to_sql(&arg.value)?)?;
    }
    let cols = columns(&prepared);
    let want_rows = stmt.want_rows.unwrap_or(true);
    let column_count = cols.len();
    let mut rows = Vec::new();
    let mut raw = prepared.raw_query();
    while let Some(row) = raw.next()? {
        if want_rows {
            let mut values = Vec::with_capacity(column_count);
            for index in 0..column_count {
                let value = from_sql(row.get_ref(index)?);
                budget.response_bytes = budget
                    .response_bytes
                    .checked_sub(value_size(&value))
                    .ok_or_else(|| {
                        Error::new("The result is too large, use LIMIT", "RESPONSE_TOO_LARGE")
                    })?;
                values.push(value);
            }
            rows.push(values);
        }
    }
    drop(raw);
    let affected_row_count = if prepared.readonly() {
        0
    } else {
        conn.changes()
    };
    let last_insert_rowid = Some(conn.last_insert_rowid());
    Ok(StmtResult {
        cols,
        rows,
        affected_row_count,
        last_insert_rowid,
    })
}

fn eval(condition: &Condition, conn: &Connection, results: &BatchResult) -> Result<bool, Error> {
    let step = |step: usize| {
        if step >= results.step_results.len() {
            return Err(Error::new(
                "Condition refers to a later step",
                "BATCH_COND_INVALID",
            ));
        }
        Ok((
            results.step_results[step].is_some(),
            results.step_errors[step].is_some(),
        ))
    };
    Ok(match condition {
        Condition::Ok { step: index } => step(*index)?.0,
        Condition::Error { step: index } => step(*index)?.1,
        Condition::Not { cond } => !eval(cond, conn, results)?,
        Condition::And { conds } => {
            let mut all = true;
            for cond in conds {
                all &= eval(cond, conn, results)?;
            }
            all
        }
        Condition::Or { conds } => {
            let mut any = false;
            for cond in conds {
                any |= eval(cond, conn, results)?;
            }
            any
        }
        Condition::IsAutocommit => conn.is_autocommit(),
    })
}

pub fn batch(
    conn: &Connection,
    batch: &Batch,
    stored: &Stored,
    budget: &mut Budget,
) -> Result<BatchResult, Error> {
    let mut results = BatchResult {
        step_results: Vec::with_capacity(batch.steps.len()),
        step_errors: Vec::with_capacity(batch.steps.len()),
    };
    for step in &batch.steps {
        let run = match &step.condition {
            Some(condition) => eval(condition, conn, &results)?,
            None => true,
        };
        let (result, error) = if run {
            match execute(conn, &step.stmt, stored, budget) {
                Ok(result) => (Some(result), None),
                Err(error) => (None, Some(error)),
            }
        } else {
            (None, None)
        };
        results.step_results.push(result);
        results.step_errors.push(error);
    }
    Ok(results)
}

/// Prepares a statement without running it.
pub fn describe(conn: &Connection, sql: &str) -> Result<DescribeResult, Error> {
    check_sql(sql)?;
    let prepared = conn.prepare(sql)?;
    Ok(DescribeResult {
        params: (1..=prepared.parameter_count())
            .map(|index| DescribeParam {
                name: prepared.parameter_name(index).map(str::to_owned),
            })
            .collect(),
        cols: columns(&prepared),
        is_explain: prepared.is_explain() != 0,
        is_readonly: prepared.readonly(),
    })
}

pub fn sequence(conn: &Connection, sql: &str, budget: &mut Budget) -> Result<(), Error> {
    if sql.len() > MAX_SQL_BYTES {
        return Err(Error::new("SQL text is too long", "SQL_TOO_LONG"));
    }
    if sql
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|word| word.eq_ignore_ascii_case("VACUUM"))
    {
        return Err(Error::new("VACUUM is not allowed", "SQLITE_AUTH"));
    }
    let mut batch = rusqlite::Batch::new(conn, sql);
    while let Some(mut stmt) = batch.next()? {
        if !stmt.readonly() {
            budget.wrote = true;
        }
        let mut rows = stmt.raw_query();
        while rows.next()?.is_some() {}
    }
    Ok(())
}

/// Runs every request in order; an error answers its request only.
pub fn run(
    conn: &Connection,
    requests: &[StreamRequest],
    budget: &mut Budget,
) -> Vec<StreamResult> {
    let mut results = Vec::with_capacity(requests.len());
    let mut stored = Stored::new();
    for request in requests {
        let response = match request {
            StreamRequest::Close => Ok(StreamResponse::Close),
            StreamRequest::Execute { stmt } => execute(conn, stmt, &stored, budget)
                .map(|result| StreamResponse::Execute { result }),
            StreamRequest::Batch { batch: steps } => {
                batch(conn, steps, &stored, budget).map(|result| StreamResponse::Batch { result })
            }
            StreamRequest::Sequence { sql, sql_id } => resolve(sql.as_deref(), *sql_id, &stored)
                .and_then(|sql| sequence(conn, sql, budget))
                .map(|()| StreamResponse::Sequence),
            StreamRequest::StoreSql { sql_id, sql } => {
                stored.insert(*sql_id, sql.clone());
                Ok(StreamResponse::StoreSql)
            }
            StreamRequest::CloseSql { sql_id } => {
                stored.remove(sql_id);
                Ok(StreamResponse::CloseSql)
            }
            StreamRequest::Describe { sql, sql_id } => resolve(sql.as_deref(), *sql_id, &stored)
                .and_then(|sql| describe(conn, sql))
                .map(|result| StreamResponse::Describe { result }),
            StreamRequest::GetAutocommit => Ok(StreamResponse::GetAutocommit {
                is_autocommit: conn.is_autocommit(),
            }),
            StreamRequest::Unsupported => Err(Error::new(
                "Request type is not supported",
                "PROTO_REQUEST_UNSUPPORTED",
            )),
        };
        results.push(match response {
            Ok(response) => StreamResult::Ok { response },
            Err(error) => StreamResult::Error { error },
        });
    }
    results
}

/// Whether every statement of the pipeline prepares as read-only on `conn`.
pub fn read_only(conn: &Connection, requests: &[StreamRequest]) -> bool {
    let mut stored = Stored::new();
    let readonly = |stmt: &Stmt, stored: &Stored| {
        resolve(stmt.sql.as_deref(), stmt.sql_id, stored)
            .is_ok_and(|sql| conn.prepare(sql).is_ok_and(|prepared| prepared.readonly()))
    };
    requests.iter().all(|request| match request {
        StreamRequest::StoreSql { sql_id, sql } => {
            stored.insert(*sql_id, sql.clone());
            true
        }
        StreamRequest::Close
        | StreamRequest::CloseSql { .. }
        | StreamRequest::Describe { .. }
        | StreamRequest::GetAutocommit
        | StreamRequest::Unsupported => true,
        StreamRequest::Execute { stmt } => readonly(stmt, &stored),
        StreamRequest::Batch { batch } => {
            batch.steps.iter().all(|step| readonly(&step.stmt, &stored))
        }
        StreamRequest::Sequence { .. } => false,
    })
}
