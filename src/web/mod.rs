//! Loopback-only Studio server with isolated, expiring MVCC sessions.
mod page;

use crate::benchmark;
use crate::sql::{Database, Engine, QueryResult, Session};
use crate::storage::{PageId, PAGE_SIZE};
use anyhow::{ensure, Result};
use axum::{
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

const HTML: &str = include_str!("../../web/index.html");
const CSS: &str = include_str!("../../web/style.css");
const JS: &str = include_str!("../../web/app.js");
const SAMPLE: &str = include_str!("../../examples/sample.sql");

#[derive(Clone)]
struct App {
    engine: Engine,
    path: Arc<std::path::PathBuf>,
    clients: Arc<Mutex<Clients>>,
    order: usize,
    bench: Arc<Semaphore>,
    pg: Option<(u16, Arc<AtomicUsize>)>,
}

//The registry only protects entry lookup. SQL and inspection hold a single
//client lock. Distinct clients can read and stage writes simultaneously.
type Clients = HashMap<Option<HeaderValue>, Arc<Mutex<Client>>>;
const MAX_CLIENTS: usize = 64;

#[derive(Default)]
struct Client {
    session: Option<Session>,
    touched: Option<Instant>,
}

const IDLE_LIMIT: Duration = Duration::from_secs(600);

#[derive(Clone, Copy)]
enum Access {
    Inspect,
    Sql,
    Buffer,
    Wal,
    Control,
    Checkpoint,
    Flush,
}

type ApiResult = Result<Json<Value>, ApiError>;

struct ApiError(StatusCode, String);
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error":self.1}))).into_response()
    }
}

fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

fn conflict(message: &str) -> ApiError {
    ApiError(StatusCode::CONFLICT, message.into())
}

impl App {
    fn pg_info(&self) -> Value {
        self.pg.as_ref().map_or(Value::Null, |(port, n)| {
            json!({
                "host":"127.0.0.1","port":port,"clients":n.load(Ordering::Relaxed)
            })
        })
    }

    fn client(&self, id: Option<HeaderValue>) -> Result<Arc<Mutex<Client>>, ApiError> {
        let mut registry = self
            .clients
            .lock()
            .map_err(|_| internal("session registry unavailable"))?;
        //Only reclaim clients with no queued requests. Drop session handles
        //after releasing the registry so rollback cannot block other lookups.
        let mut retired = Vec::new();
        registry.retain(|_, slot| {
            if Arc::strong_count(slot) == 1
                && slot
                    .try_lock()
                    .is_ok_and(|client| client.touched.is_some_and(|t| t.elapsed() >= IDLE_LIMIT))
            {
                retired.push(slot.clone());
                false
            } else {
                true
            }
        });
        if registry.len() >= MAX_CLIENTS && !registry.contains_key(&id) {
            let inactive = registry
                .iter()
                .filter_map(|(key, slot)| {
                    if Arc::strong_count(slot) != 1 {
                        return None;
                    }
                    let client = slot.try_lock().ok()?;
                    if client.session.as_ref().is_some_and(Session::in_transaction) {
                        return None;
                    }
                    Some((key.clone(), client.touched))
                })
                .min_by_key(|(_, time)| *time);
            if let Some((key, _)) = inactive {
                retired.extend(registry.remove(&key));
            } else {
                return Err(ApiError(
                    StatusCode::TOO_MANY_REQUESTS,
                    "all Studio sessions are busy".into(),
                ));
            }
        }
        let client = registry.entry(id).or_default().clone();
        drop(registry);
        drop(retired);
        Ok(client)
    }

    fn wal(&self, session: &Session) -> Result<Value, ApiError> {
        let mut body = self
            .engine
            .database()
            .lock()
            .map_err(|_| internal("database unavailable"))?
            .pool
            .wal_status();
        if body["state"] != "faulted" {
            body["state"] = json!(if session.in_transaction() {
                "active"
            } else {
                "idle"
            });
        }
        body["owned"] = json!(session.in_transaction());
        body["tx_id"] = json!(session.tx_id());
        body["snapshot"] = json!(session.snapshot());
        body["pgwire"] = self.pg_info();
        body["mvcc"] = self.engine.status();
        Ok(body)
    }

    async fn access<T, F>(self, headers: HeaderMap, mode: Access, op: F) -> ApiResult
    where
        T: Serialize + Send + 'static,
        F: FnOnce(&mut Database) -> Result<T> + Send + 'static,
    {
        let id = headers.get("x-ferro-session").cloned();
        let expected_tx = headers.get("x-ferro-tx").cloned();
        tokio::task::spawn_blocking(move || {
            let slot = self.client(id)?;
            let mut client = slot.lock().map_err(|_| internal("session unavailable"))?;
            let main = self.engine.database();
            //An immutable generation remains readable during a concurrent publish.
            let faulted = || -> Result<bool, ApiError> {
                match main.try_lock() {
                    Ok(db) => Ok(db.pool.is_faulted()),
                    Err(TryLockError::WouldBlock) => Ok(false),
                    Err(TryLockError::Poisoned(_)) => Err(internal("database unavailable")),
                }
            };
            let observer = matches!(mode, Access::Wal | Access::Buffer);
            if faulted()? {
                return match mode {
                    Access::Wal | Access::Buffer => {
                        let db = main.lock().map_err(|_| internal("database unavailable"))?;
                        Ok(Json(if matches!(mode, Access::Wal) {
                            let mut body = db.pool.wal_status();
                            body["owned"] = json!(false);
                            body
                        } else {
                            json!(db.pool.stats())
                        }))
                    }
                    _ => Err(ApiError(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "database faulted; reopen to recover".into(),
                    )),
                };
            }
            if client.session.is_none() {
                client.session = Some(self.engine.session().map_err(internal)?);
                client.touched = Some(Instant::now());
            }
            let session = client
                .session
                .as_mut()
                .ok_or_else(|| internal("session unavailable"))?;
            if matches!(mode, Access::Wal) {
                return self.wal(session).map(Json);
            }
            if !observer && !matches!(mode, Access::Inspect) {
                if let Some(tx) = expected_tx {
                    if session
                        .tx_id()
                        .is_none_or(|current| current.to_string().as_bytes() != tx.as_bytes())
                    {
                        return Err(conflict("transaction changed; refresh and retry"));
                    }
                }
            }
            let checkpoint = matches!(mode, Access::Checkpoint | Access::Flush);
            if checkpoint && session.in_transaction() {
                return Err(conflict("finish this transaction before checkpoint"));
            }
            let outcome = if matches!(mode, Access::Buffer) && !session.in_transaction() {
                let mut db = main.lock().map_err(|_| internal("database unavailable"))?;
                op(&mut db)
            } else {
                session.with(op)
            };
            if !observer {
                client.touched = Some(Instant::now());
            }
            let value = match outcome {
                Ok(value) => value,
                Err(e) if faulted()? => return Err(internal(e)),
                Err(e) => {
                    let message = format!("{e:#}");
                    if message.to_ascii_lowercase().contains("write conflict") {
                        return Err(conflict(&message));
                    }
                    return Err(ApiError(StatusCode::BAD_REQUEST, message));
                }
            };
            if matches!(mode, Access::Control | Access::Checkpoint) {
                return self
                    .wal(
                        client
                            .session
                            .as_ref()
                            .ok_or_else(|| internal("session unavailable"))?,
                    )
                    .map(Json);
            }
            drop(client);
            Ok(Json(serde_json::to_value(value).map_err(internal)?))
        })
        .await
        .map_err(internal)?
    }
}

//No cross-origin writes or access via foreign Host names.
async fn local(req: Request, next: Next) -> Response {
    let h = req.headers();
    let host = h.get(header::HOST).and_then(|v| v.to_str().ok());
    let acceptable = host.is_none_or(|s| {
        let (name, port) = s.split_once(':').map_or((s, None), |(a, b)| (a, Some(b)));
        matches!(name, "127.0.0.1" | "localhost") && port.is_none_or(|p| p.parse::<u16>().is_ok())
    });
    let same = h
        .get(header::ORIGIN)
        .is_none_or(|o| host.is_some_and(|s| o.as_bytes() == format!("http://{s}").as_bytes()));
    if !acceptable || !same {
        return ApiError(StatusCode::FORBIDDEN, "loopback origin required".into()).into_response();
    }
    if h.get("x-ferro-session")
        .is_some_and(|v| v.is_empty() || v.as_bytes().len() > 128)
    {
        return ApiError(StatusCode::BAD_REQUEST, "invalid session ID".into()).into_response();
    }
    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::CONTENT_SECURITY_POLICY,HeaderValue::from_static(
        "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'; form-action 'none'; object-src 'none'"
    ));
    response
}

pub fn router(db: Arc<Mutex<Database>>, order: usize) -> Router {
    router_with_engine(Engine::new(db), order)
}

pub fn router_with_engine(engine: Engine, order: usize) -> Router {
    studio(engine, order, None)
}

/// Report only listener metadata. The owner controls socket lifetime.
pub fn studio(engine: Engine, order: usize, pg: Option<&crate::pgwire::Server>) -> Router {
    let path = engine
        .database()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .pool
        .path()
        .to_owned();
    Router::new()
        .route("/", get(|| async { Html(HTML) }))
        .route(
            "/style.css",
            get(|| async { ([(header::CONTENT_TYPE, "text/css; charset=utf-8")], CSS) }),
        )
        .route(
            "/app.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    JS,
                )
            }),
        )
        .route("/api/status", get(status))
        .route("/api/buffer", get(buffer))
        .route("/api/tree", get(tree))
        .route("/api/btree/{table}", get(btree))
        .route("/api/page/{id}", get(page_info))
        .route("/api/next-key", get(next_key))
        .route("/api/probe", get(probe))
        .route("/api/wal", get(wal))
        .route("/api/transaction", post(transaction))
        .route("/api/query", post(query))
        .route("/api/sample", post(sample))
        .route("/api/checkpoint", post(checkpoint))
        .route("/api/benchmark", post(bench))
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024))
        .layer(middleware::from_fn(local))
        .with_state(App {
            engine,
            path: Arc::new(path),
            clients: Arc::new(Mutex::new(HashMap::new())),
            order,
            bench: Arc::new(Semaphore::new(1)),
            pg: pg.map(|s| (s.port(), s.counter())),
        })
}

async fn status(State(app): State<App>, headers: HeaderMap) -> ApiResult {
    let pg = app.pg_info();
    let order = app.order;
    let path = app.path.clone();
    app.access(headers, Access::Inspect, move |db| {
        Ok(json!({
            "path":path.to_string_lossy(), "display_path": display_path(&path),
            "size":u64::from(db.pool.header().pages)*PAGE_SIZE as u64,
            "pgwire":pg,"order":order,"work_mem":db.work_mem(),"tables":db.schema()
        }))
    })
    .await
}

async fn buffer(State(app): State<App>, headers: HeaderMap) -> ApiResult {
    app.access(headers, Access::Buffer, |db| Ok(db.pool.stats()))
        .await
}

#[derive(Deserialize)]
struct Table {
    table: String,
    index: Option<String>,
}

#[derive(Deserialize)]
struct Index {
    index: Option<String>,
}
async fn tree(State(app): State<App>, headers: HeaderMap, Query(t): Query<Table>) -> ApiResult {
    btree(
        State(app),
        headers,
        Path(t.table),
        Query(Index { index: t.index }),
    )
    .await
}

async fn btree(
    State(app): State<App>,
    headers: HeaderMap,
    Path(table): Path<String>,
    Query(index): Query<Index>,
) -> ApiResult {
    app.access(headers, Access::Inspect, move |db| match index.index {
        Some(name) if !name.eq_ignore_ascii_case("primary") => db.inspect_index(&table, &name),
        _ => db.inspect(&table),
    })
    .await
}

async fn page_info(
    State(app): State<App>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult {
    app.access(headers, Access::Inspect, move |db| {
        page::inspect(&mut db.pool, PageId(id.parse()?))
    })
    .await
}

async fn next_key(State(app): State<App>, headers: HeaderMap, Query(t): Query<Table>) -> ApiResult {
    app.access(headers, Access::Inspect, move |db| {
        Ok(json!({"key": db.next_key(&t.table)?}))
    })
    .await
}

#[derive(Deserialize)]
struct Probe {
    table: String,
    key: i64,
}

//One fixed primary-key lookup per session. Only identifiers from the
//catalog enter SQL. User-provided text cannot alter a transaction here.
async fn probe(
    State(app): State<App>,
    headers: HeaderMap,
    Query(probe): Query<Probe>,
) -> ApiResult {
    app.access(headers, Access::Inspect, move |db| {
        let schema = db.schema();
        let table = schema
            .as_array()
            .and_then(|tables| tables.iter().find(|t| t["name"] == probe.table))
            .ok_or_else(|| anyhow::anyhow!("table not visible"))?;
        let name = table["name"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing table name"))?;
        let key = table["columns"]
            .as_array()
            .and_then(|columns| columns.iter().find(|c| c["primary"] == true))
            .and_then(|c| c["name"].as_str())
            .ok_or_else(|| anyhow::anyhow!("missing primary key"))?;
        ensure!(
            [name, key]
                .iter()
                .all(|id| id.chars().all(|c| c == '_' || c.is_alphanumeric())),
            "unsupported identifier"
        );
        let result = db.execute(&format!("SELECT * FROM {name} WHERE {key}={}", probe.key))?;
        Ok(json!({"columns":result.columns,"row":result.rows.first()}))
    })
    .await
}

async fn wal(State(app): State<App>, headers: HeaderMap) -> ApiResult {
    app.access(headers, Access::Wal, |db| Ok(db.pool.wal_status()))
        .await
}

#[derive(Deserialize)]
struct Action {
    action: String,
}

async fn transaction(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<Action>,
) -> ApiResult {
    let mode = if input.action.eq_ignore_ascii_case("checkpoint") {
        Access::Checkpoint
    } else {
        Access::Control
    };
    app.access(headers, mode, move |db| {
        match input.action.to_ascii_lowercase().as_str() {
            "begin" => {
                ensure!(!db.in_transaction(), "transaction already active");
                db.execute("BEGIN")?;
            }
            "commit" => {
                db.execute("COMMIT")?;
            }
            "rollback" => {
                db.execute("ROLLBACK")?;
            }
            "checkpoint" => db.checkpoint()?,
            _ => anyhow::bail!("expected begin, commit, rollback or checkpoint"),
        }
        Ok(())
    })
    .await
}

#[derive(Deserialize)]
struct Script {
    sql: String,
}
#[derive(Serialize)]
struct Output {
    results: Vec<QueryResult>,
}

async fn query(State(app): State<App>, headers: HeaderMap, Json(input): Json<Script>) -> ApiResult {
    app.access(headers, Access::Sql, move |db| {
        Ok(Output {
            results: db.execute_batch(&input.sql)?,
        })
    })
    .await
}

async fn checkpoint(State(app): State<App>, headers: HeaderMap, Json(_): Json<Value>) -> ApiResult {
    let main = app.engine.database();
    app.access(headers, Access::Flush, move |db| {
        db.checkpoint()?;
        Ok(main
            .lock()
            .map_err(|_| anyhow::anyhow!("database unavailable"))?
            .pool
            .stats())
    })
    .await
}

async fn sample(State(app): State<App>, headers: HeaderMap, Json(_): Json<Value>) -> ApiResult {
    app.access(headers, Access::Sql, |db| {
        let schema = db.schema();
        let tables = schema.as_array().unwrap();
        let mut matches = 0;
        let mut indexed = false;
        for (name, cols, kinds) in [
            (
                "orders",
                ["id", "customer_id", "amount", "status"],
                ["INT", "INT", "FLOAT", "TEXT"],
            ),
            (
                "products",
                ["id", "name", "price", "stock"],
                ["INT", "TEXT", "FLOAT", "INT"],
            ),
            (
                "customers",
                ["id", "name", "city", "tier"],
                ["INT", "TEXT", "TEXT", "TEXT"],
            ),
        ] {
            if let Some(table) = tables.iter().find(|t| {
                t["name"]
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case(name))
            }) {
                ensure!(
                    table["columns"]
                        .as_array()
                        .is_some_and(|c| c.len() == cols.len()
                            && c.iter().enumerate().all(|(i, v)| {
                                v["name"] == cols[i]
                                    && v["kind"] == kinds[i]
                                    && v["primary"] == (i == 0)
                            })),
                    "sample table name conflict: {name}"
                );
                if name == "orders" {
                    indexed = table["indexes"].as_array().is_some_and(|indexes| {
                        indexes
                            .iter()
                            .any(|index| index["columns"] == json!(["status", "amount"]))
                    });
                }
                matches += 1;
            }
        }
        ensure!(
            matches == 0 || matches == 3,
            "a sample table name is already in use"
        );
        //Preflight a name collision before issuing SQL in a caller-owned transaction.
        if !indexed {
            for table in tables {
                ensure!(
                    !table["indexes"].as_array().is_some_and(|indexes| {
                        indexes.iter().any(|idx| {
                            idx["name"]
                                .as_str()
                                .is_some_and(|s| s.eq_ignore_ascii_case("idx_orders_status_amount"))
                        })
                    }),
                    "sample index name conflict: idx_orders_status_amount"
                );
            }
        }
        if matches == 3 {
            //Upgrade an existing sample without replacing its rows or custom indexes.
            if !indexed {
                db.execute("CREATE INDEX idx_orders_status_amount ON orders (status, amount)")?;
            }
            return Ok(Output {
                results: db.execute_batch("SELECT * FROM orders ORDER BY id;")?,
            });
        }
        //Load all three sample tables together, preserving a caller's open transaction.
        let implicit = !db.in_transaction();
        if implicit {
            db.execute("BEGIN")?;
        }
        let results = db.execute_batch(SAMPLE)?;
        if implicit {
            db.execute("COMMIT")?;
        }
        Ok(Output { results })
    })
    .await
}

#[derive(Deserialize)]
struct Size {
    rows: usize,
}
async fn bench(State(app): State<App>, Json(size): Json<Size>) -> ApiResult {
    let permit = app.bench.try_acquire_owned().map_err(|_| {
        ApiError(
            StatusCode::TOO_MANY_REQUESTS,
            "benchmark already running".into(),
        )
    })?;
    tokio::task::spawn_blocking(move || {
        let _guard = permit;
        let result = benchmark::run(size.rows)
            .map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.to_string()))?;
        Ok(Json(json!(result)))
    })
    .await
    .map_err(internal)?
}

fn display_path(path: &std::path::Path) -> String {
    if std::env::current_exe().is_ok_and(|exe| exe.parent() == path.parent()) {
        if let Some(name) = path.file_name() {
            return format!("./{}", name.to_string_lossy());
        }
    }
    path.to_string_lossy().into_owned()
}
