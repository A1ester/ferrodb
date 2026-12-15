//! Loopback-only Studio server. SQLite-style single-writer access, one file per process.
use crate::benchmark;
use crate::sql::{Database, QueryResult};
use crate::storage::PAGE_SIZE;
use anyhow::{ensure, Result};
use axum::{
    extract::{DefaultBodyLimit, Query, Request, State},
    http::{header, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::sync::Semaphore;

const HTML: &str = include_str!("../../web/index.html");
const CSS: &str = include_str!("../../web/style.css");
const JS: &str = include_str!("../../web/app.js");
const SAMPLE: &str = include_str!("../../examples/sample.sql");

#[derive(Clone)]
struct App {
    db: Arc<Mutex<Database>>,
    order: usize,
    bench: Arc<Semaphore>,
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

impl App {
    async fn access<T, F>(self, op: F) -> ApiResult
    where
        T: Serialize + Send + 'static,
        F: FnOnce(&mut Database) -> Result<T> + Send + 'static,
    {
        tokio::task::spawn_blocking(move || {
            let mut db = self
                .db
                .lock()
                .map_err(|_| internal("database unavailable"))?;
            let outcome = op(&mut db);
            //A failed batch may still have successfully completed earlier statements.
            db.pool.persist().map_err(internal)?;
            drop(db);
            let value = outcome.map_err(|e| ApiError(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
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
        .route("/api/query", post(query))
        .route("/api/sample", post(sample))
        .route("/api/checkpoint", post(checkpoint))
        .route("/api/benchmark", post(bench))
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024))
        .layer(middleware::from_fn(local))
        .with_state(App {
            db,
            order,
            bench: Arc::new(Semaphore::new(1)),
        })
}

async fn status(State(app): State<App>) -> ApiResult {
    let order = app.order;
    app.access(move |db| {
        Ok(json!({
            "path":db.pool.path().to_string_lossy(), "display_path": display_path(db.pool.path()),
            "size":u64::from(db.pool.header().pages)*PAGE_SIZE as u64,
            "order":order,"tables":db.schema()
        }))
    })
    .await
}

async fn buffer(State(app): State<App>) -> ApiResult {
    app.access(|db| Ok(db.pool.stats())).await
}

#[derive(Deserialize)]
struct Table {
    table: String,
}
async fn tree(State(app): State<App>, Query(t): Query<Table>) -> ApiResult {
    app.access(move |db| db.inspect(&t.table)).await
}

#[derive(Deserialize)]
struct Script {
    sql: String,
}
#[derive(Serialize)]
struct Output {
    results: Vec<QueryResult>,
}

async fn query(State(app): State<App>, Json(input): Json<Script>) -> ApiResult {
    app.access(move |db| {
        Ok(Output {
            results: db.execute_batch(&input.sql)?,
        })
    })
    .await
}

async fn checkpoint(State(app): State<App>, Json(_): Json<Value>) -> ApiResult {
    app.access(|db| {
        db.checkpoint()?;
        Ok(db.pool.stats())
    })
    .await
}

async fn sample(State(app): State<App>, Json(_): Json<Value>) -> ApiResult {
    app.access(|db| {
        let schema = db.schema();
        let tables = schema.as_array().unwrap();
        let mut matches = 0;
        for (name, cols) in [
            ("orders", ["id", "customer_id", "amount", "status"]),
            ("products", ["id", "name", "price", "stock"]),
            ("customers", ["id", "name", "city", "tier"]),
        ] {
            if let Some(table) = tables.iter().find(|t| {
                t["name"]
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case(name))
            }) {
                ensure!(
                    table["columns"]
                        .as_array()
                        .is_some_and(|c| c.iter().map(|v| &v["name"]).eq(cols)),
                    "sample table name conflict: {name}"
                );
                matches += 1;
            }
        }
        ensure!(
            matches == 0 || matches == 3,
            "a sample table name is already in use"
        );
        let script = if matches == 3 {
            "SELECT * FROM orders ORDER BY id;"
        } else {
            SAMPLE
        };
        Ok(Output {
            results: db.execute_batch(script)?,
        })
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
