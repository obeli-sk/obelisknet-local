use obelisknet_sql::policy::Migration;
use obelisknet_sql::{ACCESS_HEADER, Database, Options, SyncFuture, Syncer};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

struct CountingSync(AtomicUsize);

impl Syncer for CountingSync {
    fn sync(&self) -> SyncFuture<'_> {
        Box::pin(async {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
}

struct Server {
    url: String,
    db: Arc<Database>,
    syncs: Arc<CountingSync>,
    _dir: tempfile::TempDir,
}

async fn server(options: impl FnOnce(&mut Options)) -> Server {
    let dir = tempfile::tempdir().unwrap();
    let mut opts = Options::new(dir.path().join("sql/app.sqlite"));
    options(&mut opts);
    let syncs = Arc::new(CountingSync(AtomicUsize::new(0)));
    let db = Database::open(opts, Some(syncs.clone())).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(obelisknet_sql::serve(listener, db.clone()));
    Server {
        url,
        db,
        syncs,
        _dir: dir,
    }
}

impl Server {
    async fn pipeline_as(&self, body: Value, read: bool) -> (u16, Value) {
        let mut request = reqwest::Client::new()
            .post(format!("{}/v2/pipeline", self.url))
            .json(&body);
        if read {
            request = request.header(ACCESS_HEADER, "read");
        }
        let response = request.send().await.unwrap();
        (response.status().as_u16(), response.json().await.unwrap())
    }

    async fn pipeline(&self, body: Value) -> (u16, Value) {
        self.pipeline_as(body, false).await
    }

    async fn execute(&self, sql: &str) -> Value {
        let (status, body) = self
            .pipeline(json!({"requests": [{"type": "execute", "stmt": {"sql": sql}}]}))
            .await;
        assert_eq!(status, 200, "{body}");
        body["results"][0].clone()
    }
}

impl Server {
    /// Posts to `/v3/cursor` and returns the status and the response lines.
    async fn cursor(&self, batch: Value, read: bool) -> (u16, Vec<Value>) {
        let mut request = reqwest::Client::new()
            .post(format!("{}/v3/cursor", self.url))
            .json(&json!({"baton": null, "batch": batch}));
        if read {
            request = request.header(ACCESS_HEADER, "read");
        }
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        let body = response.text().await.unwrap();
        let lines = if status == 200 {
            assert!(body.ends_with('\n'), "{body}");
            body.lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        } else {
            vec![serde_json::from_str(&body).unwrap()]
        };
        (status, lines)
    }
}

fn text(value: &str) -> Value {
    json!({"type": "text", "value": value})
}

#[tokio::test(flavor = "multi_thread")]
async fn execute_and_batch_round_trip_values() {
    let server = server(|_| {}).await;
    server
        .execute("CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, score REAL, data BLOB)")
        .await;
    let (status, body) = server
        .pipeline(json!({"baton": null, "requests": [
            {"type": "batch", "batch": {"steps": [
                {"stmt": {"sql": "BEGIN IMMEDIATE"}},
                {"condition": {"type": "ok", "step": 0}, "stmt": {
                    "sql": "INSERT INTO t(id, name, score, data) VALUES (?, :name, @score, $data)",
                    "args": [{"type": "integer", "value": "9007199254740993"}],
                    "named_args": [
                        {"name": "name", "value": text("ada")},
                        {"name": "@score", "value": {"type": "float", "value": 1.5}},
                        {"name": "data", "value": {"type": "blob", "base64": "AAE="}},
                    ],
                }},
                {"condition": {"type": "ok", "step": 1}, "stmt": {"sql": "INSERT INTO t(id) VALUES (9007199254740993)"}},
                {"condition": {"type": "ok", "step": 2}, "stmt": {"sql": "COMMIT"}},
                {"condition": {"type": "not", "cond": {"type": "ok", "step": 3}}, "stmt": {"sql": "ROLLBACK"}},
            ]}},
            {"type": "execute", "stmt": {"sql": "SELECT id, name, score, data, NULL AS absent FROM t"}},
            {"type": "close"},
        ]}))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["baton"], Value::Null);
    let batch = &body["results"][0]["response"]["result"];
    assert_eq!(batch["step_results"][1]["affected_row_count"], 1);
    assert_eq!(
        batch["step_results"][1]["last_insert_rowid"],
        "9007199254740993"
    );
    assert_eq!(
        batch["step_errors"][2]["code"], "SQLITE_CONSTRAINT",
        "the duplicate key fails"
    );
    assert_eq!(batch["step_results"][3], Value::Null, "COMMIT is skipped");
    assert!(batch["step_results"][4].is_object(), "ROLLBACK runs");
    let select = &body["results"][1]["response"]["result"];
    assert_eq!(select["rows"], json!([]), "the batch rolled back: {body}");
    assert_eq!(
        select["cols"][1],
        json!({"name": "name", "decltype": "TEXT"})
    );
    assert_eq!(body["results"][2]["response"]["type"], "close");

    let (_, body) = server
        .pipeline(json!({"requests": [
            {"type": "execute", "stmt": {
                "sql": "INSERT INTO t VALUES (?, ?, ?, ?)",
                "args": [{"type": "integer", "value": "-3"}, text("é"), {"type": "float", "value": 0.25}, {"type": "blob", "base64": "AAE="}],
            }},
            {"type": "execute", "stmt": {"sql": "SELECT * FROM t"}},
        ]}))
        .await;
    assert_eq!(
        body["results"][1]["response"]["result"]["rows"],
        json!([[
            {"type": "integer", "value": "-3"},
            text("é"),
            {"type": "float", "value": 0.25},
            {"type": "blob", "base64": "AAE="},
        ]])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn only_requests_that_write_wait_for_a_sync() {
    let server = server(|_| {}).await;
    server.execute("CREATE TABLE t(x)").await;
    let after_create = server.syncs.0.load(Ordering::SeqCst);
    assert_eq!(after_create, 1);
    server.execute("SELECT * FROM t").await;
    server.execute("SELECT 1").await;
    assert_eq!(server.syncs.0.load(Ordering::SeqCst), after_create);
    server.execute("INSERT INTO t VALUES (1)").await;
    assert_eq!(server.syncs.0.load(Ordering::SeqCst), after_create + 1);
    // Concurrent writes may share a sync, never need more than one each.
    let mut writes = tokio::task::JoinSet::new();
    for i in 0..20 {
        let url = format!("{}/v2/pipeline", server.url);
        let body = json!({"requests": [{"type": "execute", "stmt": {"sql": format!("INSERT INTO t VALUES ({i})")}}]});
        writes.spawn(async move {
            let response = reqwest::Client::new()
                .post(url)
                .json(&body)
                .send()
                .await
                .unwrap();
            response.status().as_u16()
        });
    }
    while let Some(status) = writes.join_next().await {
        assert_eq!(status.unwrap(), 200);
    }
    assert!(server.syncs.0.load(Ordering::SeqCst) <= after_create + 21);
}

#[tokio::test(flavor = "multi_thread")]
async fn batons_and_open_transactions_are_rejected() {
    let server = server(|_| {}).await;
    server.execute("CREATE TABLE t(x)").await;
    let (status, _) = server
        .pipeline(json!({"baton": "b", "requests": [{"type": "close"}]}))
        .await;
    assert_eq!(status, 400);
    let (status, body) = server
        .pipeline(json!({"requests": [
            {"type": "execute", "stmt": {"sql": "BEGIN"}},
            {"type": "execute", "stmt": {"sql": "INSERT INTO t VALUES (1)"}},
        ]}))
        .await;
    assert_eq!(status, 400);
    assert!(
        body["message"].as_str().unwrap().contains("batch"),
        "{body}"
    );
    let count = server.execute("SELECT count(*) FROM t").await;
    assert_eq!(count["response"]["result"]["rows"][0][0]["value"], "0");
}

#[tokio::test(flavor = "multi_thread")]
async fn authorizer_and_read_access() {
    let server = server(|_| {}).await;
    server.execute("CREATE TABLE t(x)").await;
    for sql in [
        "ATTACH 'other.db' AS other",
        "VACUUM",
        "PRAGMA journal_mode = delete",
        "PRAGMA writable_schema = 1",
        "INSERT INTO refinery_schema_history VALUES (1, 'x', '', '')",
    ] {
        let result = server.execute(sql).await;
        assert_eq!(result["type"], "error", "{sql}: {result}");
    }
    for sql in [
        "PRAGMA table_info(t)",
        "SELECT * FROM pragma_table_info('t')",
        "PRAGMA user_version",
    ] {
        let result = server.execute(sql).await;
        assert_eq!(result["type"], "ok", "{sql}: {result}");
    }
    let insert =
        json!({"requests": [{"type": "execute", "stmt": {"sql": "INSERT INTO t VALUES (1)"}}]});
    let (status, body) = server.pipeline_as(insert.clone(), true).await;
    assert_eq!(status, 200);
    assert_eq!(
        body["results"][0]["error"]["code"], "SQLITE_READONLY",
        "{body}"
    );
    let select =
        json!({"requests": [{"type": "execute", "stmt": {"sql": "SELECT count(*) FROM t"}}]});
    let (_, body) = server.pipeline_as(select, true).await;
    assert_eq!(
        body["results"][0]["response"]["result"]["rows"][0][0]["value"],
        "0"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn page_cap_and_timeout() {
    let server = server(|options| {
        options.max_page_count = Some(20);
        options.timeout = std::time::Duration::from_millis(200);
    })
    .await;
    server.execute("CREATE TABLE t(x)").await;
    let full = server
        .execute("WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 1000) INSERT INTO t SELECT randomblob(1000) FROM c")
        .await;
    assert_eq!(full["error"]["code"], "SQLITE_FULL", "{full}");
    let slow = server
        .execute("WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c) SELECT count(*) FROM c")
        .await;
    assert_eq!(slow["error"]["code"], "SQLITE_INTERRUPT", "{slow}");
}

#[tokio::test(flavor = "multi_thread")]
async fn migrations_apply_once_and_accept_newer_history() {
    let server = server(|_| {}).await;
    let v1 = Migration::new(
        "V1__users.sql",
        "CREATE TABLE users(id INTEGER PRIMARY KEY);".into(),
    )
    .unwrap();
    let v2 = Migration::new(
        "V2__name.sql",
        "ALTER TABLE users ADD COLUMN name TEXT;".into(),
    )
    .unwrap();
    assert_eq!(
        server.db.migrate(vec![v1.clone()]).await.unwrap(),
        ["V1__users"]
    );
    assert_eq!(
        server
            .db
            .migrate(vec![v1.clone(), v2.clone()])
            .await
            .unwrap(),
        ["V2__name"]
    );
    // The previous configuration still starts.
    assert!(
        server
            .db
            .migrate(vec![v1.clone()])
            .await
            .unwrap()
            .is_empty()
    );
    // A failing migration leaves nothing behind.
    let bad = Migration::new(
        "V3__bad.sql",
        "CREATE TABLE ok(x); SELECT * FROM missing;".into(),
    )
    .unwrap();
    let error = server.db.migrate(vec![v1, v2, bad]).await.unwrap_err();
    assert!(format!("{error:#}").contains("V3__bad"), "{error:#}");
    let tables = server
        .execute("SELECT group_concat(name) FROM sqlite_schema WHERE name = 'ok'")
        .await;
    assert_eq!(tables["response"]["result"]["rows"][0][0]["type"], "null");
    let names = server.execute("SELECT name FROM users").await;
    assert_eq!(names["type"], "ok", "{names}");
}

#[tokio::test(flavor = "multi_thread")]
async fn v3_pipeline_and_cursor() {
    let server = server(|_| {}).await;
    let client = reqwest::Client::new();
    let probe = client
        .get(format!("{}/v3", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(probe.status().as_u16(), 200);
    let response = client
        .post(format!("{}/v3/pipeline", server.url))
        .json(&json!({"baton": null, "requests": [
            {"type": "execute", "stmt": {"sql": "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT)"}},
            {"type": "get_autocommit"},
        ]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(
        body["results"][1]["response"],
        json!({"type": "get_autocommit", "is_autocommit": true})
    );

    let (status, lines) = server
        .cursor(
            json!({"steps": [
                {"stmt": {"sql": "BEGIN"}},
                {"stmt": {"sql": "INSERT INTO t(name) VALUES (?), (?)", "args": [text("a"), text("b")]},
                 "condition": {"type": "ok", "step": 0}},
                {"stmt": {"sql": "INSERT INTO missing VALUES (1)"}},
                {"stmt": {"sql": "SELECT name FROM t ORDER BY id"}},
                {"stmt": {"sql": "ROLLBACK"}, "condition": {"type": "error", "step": 1}},
                {"stmt": {"sql": "COMMIT"}, "condition": {"type": "not", "cond": {"type": "is_autocommit"}}},
            ]}),
            false,
        )
        .await;
    assert_eq!(status, 200, "{lines:?}");
    let types: Vec<_> = lines[1..]
        .iter()
        .map(|line| {
            let kind = line["type"].as_str().unwrap();
            match line["step"].as_u64() {
                Some(step) => format!("{kind}:{step}"),
                None => kind.to_owned(),
            }
        })
        .collect();
    assert_eq!(lines[0], json!({"baton": null, "base_url": null}));
    // The skipped ROLLBACK (step 4) has no entries.
    assert_eq!(
        types,
        [
            "step_begin:0",
            "step_end",
            "step_begin:1",
            "step_end",
            "step_error:2",
            "step_begin:3",
            "row",
            "row",
            "step_end",
            "step_begin:5",
            "step_end",
        ]
    );
    assert_eq!(lines[4]["affected_row_count"], 2);
    assert_eq!(lines[4]["last_insert_rowid"], "2");
    assert_eq!(
        lines[6]["cols"],
        json!([{"name": "name", "decltype": "TEXT"}])
    );
    assert_eq!(lines[7]["row"], json!([text("a")]));
    assert_eq!(
        server.execute("SELECT count(*) FROM t").await["response"]["result"]["rows"][0][0]["value"],
        "2"
    );

    // `describe` prepares without running; blobs may omit base64 padding.
    let syncs = server.syncs.0.load(Ordering::SeqCst);
    let (status, body) = server
        .pipeline(json!({"requests": [
            {"type": "describe", "sql": "INSERT INTO t(name) VALUES (:name) RETURNING id"},
            {"type": "execute", "stmt": {"sql": "SELECT length(?)", "args": [{"type": "blob", "base64": "AAE"}]}},
        ]}))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["results"][0]["response"]["result"],
        json!({
            "params": [{"name": ":name"}],
            "cols": [{"name": "id", "decltype": "INTEGER"}],
            "is_explain": false,
            "is_readonly": false,
        })
    );
    assert_eq!(
        body["results"][1]["response"]["result"]["rows"][0][0]["value"],
        "2"
    );
    assert_eq!(
        server.syncs.0.load(Ordering::SeqCst),
        syncs,
        "describe ran nothing"
    );

    // Read access applies to cursors too.
    let (status, lines) = server
        .cursor(json!({"steps": [{"stmt": {"sql": "DELETE FROM t"}}]}), true)
        .await;
    assert_eq!(status, 200);
    assert_eq!(lines[1]["type"], "step_error", "{lines:?}");

    // A batch that leaves a transaction open fails like a pipeline does.
    let (status, lines) = server
        .cursor(json!({"steps": [{"stmt": {"sql": "BEGIN"}}]}), false)
        .await;
    assert_eq!(status, 400);
    assert!(lines[0]["message"].as_str().unwrap().contains("batch"));
}
