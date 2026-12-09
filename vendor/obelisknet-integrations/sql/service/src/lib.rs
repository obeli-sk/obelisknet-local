//! Hrana over HTTP (`/v2/pipeline`, `/v3/pipeline` and `/v3/cursor` with JSON, no batons) served
//! from one SQLite file, with refinery-compatible migrations and the Studio at `/studio/`.
mod db;
pub mod hrana;

pub use db::{Access, Database, Options, PipelineError, SyncFuture, Syncer};
pub use obelisknet_sql_policy as policy;

use anyhow::{Context as _, Result};
use bytes::Bytes;
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::body::Incoming;
use hyper::header::{CACHE_CONTROL, CONTENT_TYPE, HeaderValue, LOCATION};
use hyper::{Method, Request, Response, StatusCode};
use obelisknet_sql_policy::Migration;
use serde::de::DeserializeOwned;
use std::path::Path;
use std::sync::Arc;
use tokio::net::TcpListener;

/// Set by a trusted proxy to `read` for callers that may only read; responses echo the access.
pub const ACCESS_HEADER: &str = "obelisknet-sql-access";
pub const MAX_REQUEST_BYTES: usize = 4 << 20;

const STUDIO: &[(&str, &str, &[u8])] = &[
    (
        "index.html",
        "text/html; charset=utf-8",
        include_bytes!("studio/index.html"),
    ),
    (
        "studio.js",
        "text/javascript; charset=utf-8",
        include_bytes!("studio/studio.js"),
    ),
    (
        "studio.css",
        "text/css; charset=utf-8",
        include_bytes!("studio/studio.css"),
    ),
];

fn response(
    status: StatusCode,
    content_type: &str,
    body: impl Into<Bytes>,
) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, content_type)
        .body(Full::new(body.into()))
        .expect("valid response")
}

fn error(status: StatusCode, message: &str) -> Response<Full<Bytes>> {
    response(
        status,
        "application/json",
        serde_json::json!({ "message": message }).to_string(),
    )
}

async fn read_json<T: DeserializeOwned>(
    request: Request<Incoming>,
) -> Result<T, Box<Response<Full<Bytes>>>> {
    let body = Limited::new(request.into_body(), MAX_REQUEST_BYTES)
        .collect()
        .await
        .map_err(|_| {
            Box::new(error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Request body too large",
            ))
        })?
        .to_bytes();
    serde_json::from_slice(&body).map_err(|err| {
        Box::new(error(
            StatusCode::BAD_REQUEST,
            &format!("Invalid request: {err}"),
        ))
    })
}

fn pipeline_error(err: &PipelineError) -> Response<Full<Bytes>> {
    error(
        StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        &err.message,
    )
}

/// Tells the Studio whether to offer edits.
fn with_access(mut response: Response<Full<Bytes>>, access: Access) -> Response<Full<Bytes>> {
    let granted = if access == Access::Read {
        "read"
    } else {
        "write"
    };
    response
        .headers_mut()
        .insert(ACCESS_HEADER, HeaderValue::from_static(granted));
    response
}

/// Answers one HTTP request.
pub async fn handle(db: &Arc<Database>, request: Request<Incoming>) -> Response<Full<Bytes>> {
    let access = match request.headers().get(ACCESS_HEADER) {
        Some(value) if value == "read" => Access::Read,
        _ => Access::Write,
    };
    let path = request.uri().path().to_owned();
    match (request.method(), path.as_str()) {
        (&Method::POST, "/v2/pipeline" | "/v3/pipeline") => {
            let pipeline = match read_json(request).await {
                Ok(pipeline) => pipeline,
                Err(response) => return *response,
            };
            match db.pipeline(pipeline, access).await {
                Ok(result) => with_access(
                    response(
                        StatusCode::OK,
                        "application/json",
                        serde_json::to_vec(&result).expect("serializable"),
                    ),
                    access,
                ),
                Err(err) => pipeline_error(&err),
            }
        }
        // The batch runs to completion before the entries are written: requests are short.
        (&Method::POST, "/v3/cursor") => {
            let cursor: hrana::CursorRequest = match read_json(request).await {
                Ok(cursor) => cursor,
                Err(response) => return *response,
            };
            let pipeline = hrana::PipelineRequest {
                baton: cursor.baton,
                requests: vec![hrana::StreamRequest::Batch {
                    batch: cursor.batch,
                }],
            };
            match db.pipeline(pipeline, access).await {
                Ok(result) => {
                    let header = hrana::CursorResponse {
                        baton: None,
                        base_url: None,
                    };
                    let mut body = serde_json::to_vec(&header).expect("serializable");
                    body.push(b'\n');
                    let entries = result.results.into_iter().flat_map(hrana::cursor_entries);
                    for entry in entries {
                        serde_json::to_writer(&mut body, &entry).expect("serializable");
                        body.push(b'\n');
                    }
                    with_access(
                        response(StatusCode::OK, "application/x-ndjson", body),
                        access,
                    )
                }
                Err(err) => pipeline_error(&err),
            }
        }
        (&Method::GET, "/v2" | "/v3" | "/health") => response(StatusCode::OK, "text/plain", ""),
        (&Method::GET, "/version") => response(
            StatusCode::OK,
            "text/plain",
            concat!("obelisknet-sql ", env!("CARGO_PKG_VERSION")),
        ),
        (&Method::GET, "/studio") => Response::builder()
            .status(StatusCode::PERMANENT_REDIRECT)
            .header(LOCATION, "/studio/")
            .body(Full::default())
            .expect("valid response"),
        (&Method::GET, path) if path.starts_with("/studio/") => {
            let file = path.trim_start_matches("/studio/");
            let file = if file.is_empty() { "index.html" } else { file };
            match STUDIO.iter().find(|(name, _, _)| *name == file) {
                Some((_, content_type, body)) => {
                    let mut response = response(StatusCode::OK, content_type, *body);
                    response
                        .headers_mut()
                        .insert(CACHE_CONTROL, "no-cache".parse().expect("valid header"));
                    response
                }
                None => error(StatusCode::NOT_FOUND, "Not found"),
            }
        }
        _ => error(StatusCode::NOT_FOUND, "Not found"),
    }
}

/// Serves HTTP/1.1 on `listener` until the task is dropped.
pub async fn serve(listener: TcpListener, db: Arc<Database>) -> Result<()> {
    loop {
        let (stream, _) = listener.accept().await.context("Accepting a connection")?;
        let db = db.clone();
        tokio::spawn(async move {
            let service = hyper::service::service_fn(move |request| {
                let db = db.clone();
                async move { Ok::<_, std::convert::Infallible>(handle(&db, request).await) }
            });
            if let Err(err) = hyper::server::conn::http1::Builder::new()
                .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                .await
            {
                tracing::debug!("SQL connection failed: {err}");
            }
        });
    }
}

/// The migrations in a directory on disk.
pub fn read_migrations(dir: &Path) -> Result<Vec<Migration>> {
    let mut files = std::collections::BTreeMap::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("Reading {}", dir.display()))? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let sql = std::fs::read_to_string(entry.path())
                .with_context(|| format!("Reading {}", entry.path().display()))?;
            files.insert(format!("migrations/{name}"), sql);
        }
    }
    obelisknet_sql_policy::migrations("migrations", &files)
}
