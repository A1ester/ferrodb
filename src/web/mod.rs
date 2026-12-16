//! Loopback-only Studio server. SQLite-style single-writer access, one file per process.
mod page;

use crate::benchmark;
use crate::sql::{Database, QueryResult};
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
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

const HTML: &str = include_str!("../../web/index.html");
const CSS: &str = include_str!("../../web/style.css");
const JS: &str = include_str!("../../web/app.js");
const SAMPLE: &str = include_str!("../../examples/sample.sql");

#[derive(Clone)]
struct App {
    db: Arc<Mutex<Database>>,
    lease: Arc<Mutex<Option<Lease>>>,
    order: usize,
    bench: Arc<Semaphore>,
}

//The browser supplies a per-tab token. Clients without one share an anonymous session.
struct Lease {
    owner: Option<HeaderValue>,
    last_request: Instant,
}

const IDLE_LIMIT: Duration = Duration::from_secs(600);

#[derive(Clone, Copy)]
enum Access {
    Inspect,
    Sql,
    Buffer,
    Wal,
    Control,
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
    async fn access<T, F>(self, headers: HeaderMap, mode: Access, op: F) -> ApiResult
    where
        T: Serialize + Send + 'static,
        F: FnOnce(&mut Database) -> Result<T> + Send + 'static,
    {
        let session = headers.get("x-ferro-session").cloned();
        let expected_tx = headers.get("x-ferro-tx").cloned();
        tokio::task::spawn_blocking(move || {
            let mut db = self
                .db
                .lock()
                .map_err(|_| internal("database unavailable"))?;
            //Always take the database lock first. The owner check and SQL operation
            //must be indivisible even when BEGIN/COMMIT arrive as raw SQL.
            let mut lease = self
                .lease
                .lock()
                .map_err(|_| internal("session unavailable"))?;
            let observer = matches!(mode, Access::Wal | Access::Buffer);
            if db.pool.is_faulted() && !observer {
                return Err(ApiError(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "database faulted; reopen to recover".into(),
                ));
            }
            if !db.pool.is_faulted()
                && lease
                    .as_ref()
                    .is_some_and(|l| l.last_request.elapsed() >= IDLE_LIMIT)
            {
                let was_owner = lease.take().is_some_and(|l| l.owner == session);
                db.execute("ROLLBACK").map_err(internal)?;
                if was_owner && !observer {
                    return Err(conflict("idle transaction rolled back; retry explicitly"));
                }
            }
            if !observer && lease.as_ref().is_some_and(|l| l.owner != session) {
                return Err(conflict("another session owns the transaction"));
            }
            if matches!(mode, Access::Sql | Access::Control) {
                if let Some(tx) = expected_tx {
                    let current = db.pool.wal_status()["tx_id"].as_u64();
                    if current.is_none_or(|id| id.to_string().as_bytes() != tx.as_bytes()) {
                        return Err(conflict("transaction changed; refresh and retry"));
                    }
                }
            }
            let outcome = op(&mut db);
            if !db.in_transaction() {
                *lease = None;
            } else if !observer {
                *lease = Some(Lease {
                    owner: session.clone(),
                    last_request: Instant::now(),
                });
            }
            let owned = lease.as_ref().is_some_and(|l| l.owner == session);
            let faulted = db.pool.is_faulted();
            drop(lease);
            drop(db);
            let value = outcome.map_err(|e| {
                if faulted {
                    internal(e)
                } else {
                    ApiError(StatusCode::BAD_REQUEST, format!("{e:#}"))
                }
            })?;
            let mut body = serde_json::to_value(value).map_err(internal)?;
            if matches!(mode, Access::Control | Access::Wal) {
                body["owned"] = json!(owned);
            }
            Ok(Json(body))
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
        .route("/api/wal", get(wal))
        .route("/api/transaction", post(transaction))
        .route("/api/query", post(query))
        .route("/api/sample", post(sample))
        .route("/api/checkpoint", post(checkpoint))
        .route("/api/benchmark", post(bench))
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024))
        .layer(middleware::from_fn(local))
        .with_state(App {
            db,
            lease: Arc::new(Mutex::new(None)),
            order,
            bench: Arc::new(Semaphore::new(1)),
        })
}

async fn status(State(app): State<App>, headers: HeaderMap) -> ApiResult {
    let order = app.order;
    app.access(headers, Access::Inspect, move |db| {
        Ok(json!({
            "path":db.pool.path().to_string_lossy(), "display_path": display_path(db.pool.path()),
            "size":u64::from(db.pool.header().pages)*PAGE_SIZE as u64,
            "order":order,"tables":db.schema()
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
    app.access(headers, Access::Control, move |db| {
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
        Ok(db.pool.wal_status())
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
    app.access(headers, Access::Sql, |db| {
        db.checkpoint()?;
        Ok(db.pool.stats())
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
