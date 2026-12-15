use anyhow::Result;
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    Router,
};
use ferrodb::{sql::Database, web};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;
use tower::ServiceExt;

fn app() -> Result<(TempDir, Router)> {
    let dir = tempfile::tempdir()?;
    let db = Database::open(dir.path().join("studio.db"), 64, 6)?;
    Ok((dir, web::router(Arc::new(Mutex::new(db)), 6)))
}

async fn send(app: &Router, uri: &str, payload: Option<Value>) -> Result<(StatusCode, Value)> {
    let builder = Request::builder().uri(uri).header("host", "127.0.0.1:8080");
    let req = match payload {
        Some(v) => builder
            .method("POST")
            .header("content-type", "application/json")
            .header("origin", "http://127.0.0.1:8080")
            .body(Body::from(v.to_string()))?,
        None => builder.body(Body::empty())?,
    };
    let response = app.clone().oneshot(req).await?;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await?;
    Ok((status, serde_json::from_slice(&bytes)?))
}

async fn ok(app: &Router, route: &str, body: Option<Value>) -> Result<Value> {
    let (code, v) = send(app, route, body).await?;
    assert_eq!(code, StatusCode::OK, "{v}");
    Ok(v)
}
async fn sql(app: &Router, sql: &str) -> Result<Value> {
    let mut v = ok(app, "/api/query", Some(json!({"sql":sql}))).await?;
    Ok(v["results"].as_array_mut().unwrap().pop().unwrap())
}

#[tokio::test]
async fn static_assets_are_embedded_and_offline() -> Result<()> {
    let (_dir, router) = app()?;
    for (uri, mime, marker) in [
        ("/", "text/html", "FerroDB"),
        ("/app.js", "text/javascript", "/api/"),
        ("/style.css", "text/css", "--"),
    ] {
        let req = Request::builder().uri(uri).body(Body::empty())?;
        let resp = router.clone().oneshot(req).await?;
        assert!(resp.status().is_success());
        assert!(resp.headers()["content-type"].to_str()?.starts_with(mime));
        assert!(resp.headers().contains_key("content-security-policy"));
        let bytes = to_bytes(resp.into_body(), usize::MAX).await?;
        let asset = std::str::from_utf8(&bytes)?;
        assert!(asset.contains(marker));
        assert!(!asset.contains("https://"));
    }
    Ok(())
}

#[tokio::test]
async fn status_sample_and_safe_reload() -> Result<()> {
    let (_dir, router) = app()?;
    let empty = ok(&router, "/api/status", None).await?;
    assert!(empty["path"].as_str().unwrap().ends_with("studio.db"));
    assert_eq!(empty["tables"], json!([]));
    assert_eq!(empty["size"], 4096);
    assert_eq!(empty["order"], 6);
    let sample = ok(&router, "/api/sample", Some(json!({}))).await?;
    assert_eq!(
        sample["results"].as_array().unwrap().last().unwrap()["rows"]
            .as_array()
            .unwrap()
            .len(),
        24
    );
    let schema = ok(&router, "/api/status", None).await?;
    assert_eq!(schema["tables"].as_array().unwrap().len(), 3);
    assert_eq!(schema["tables"][1]["columns"][0]["primary"], true);
    assert_eq!(schema["tables"][1]["rows"], 24);
    sql(&router, "UPDATE orders SET amount = 713.5 WHERE id = 3").await?;
    ok(&router, "/api/sample", Some(json!({}))).await?;
    assert_eq!(
        sql(&router, "SELECT amount FROM orders WHERE id=3").await?["rows"],
        json!([[713.5]])
    );
    Ok(())
}

#[tokio::test]
async fn sample_conflict_does_not_touch_existing_objects() -> Result<()> {
    let (_dir, router) = app()?;
    sql(
        &router,
        "CREATE TABLE products (id INT PRIMARY KEY); INSERT INTO products VALUES (99)",
    )
    .await?;
    let (code, body) = send(&router, "/api/sample", Some(json!({}))).await?;
    assert_eq!(code, 400);
    assert!(body["error"].is_string());
    assert_eq!(
        sql(&router, "SHOW TABLES").await?["rows"],
        json!([["products", 1]])
    );
    Ok(())
}

#[tokio::test]
async fn query_plan_and_tree_reflect_mutations() -> Result<()> {
    let (_dir, router) = app()?;
    let result = sql(
        &router,
        "CREATE TABLE t(id INT PRIMARY KEY); INSERT INTO t VALUES (5),(1),(4),(2),(3),(6)",
    )
    .await?;
    assert_eq!(result["affected"], 6);
    let tree = ok(&router, "/api/tree?table=t", None).await?;
    assert_eq!(tree["levels"].as_array().unwrap().len(), 2);
    assert_eq!(tree["levels"][1][0]["next"], tree["levels"][1][1]["id"]);
    let explain = sql(&router, "EXPLAIN SELECT * FROM t WHERE id >= 3").await?;
    assert_eq!(explain["plan"], "INDEX_SCAN");
    assert!(explain["estimated_cost"].as_f64().unwrap() > 0.0);
    assert_eq!(explain["scanned_rows"], 0);
    let actual = sql(
        &router,
        "SELECT * FROM t WHERE id>=3 AND id<6 ORDER BY id DESC",
    )
    .await?;
    assert_eq!(actual["rows"], json!([[5], [4], [3]]));
    assert_eq!(actual["scanned_rows"], 3);
    assert!(actual["elapsed_us"].is_number() && actual["page_reads"].is_number());
    sql(&router, "DELETE FROM t WHERE id > 2").await?;
    let pruned = ok(&router, "/api/tree?table=t", None).await?;
    assert_eq!(pruned["levels"][0][0]["keys"], json!([1, 2]));
    assert_eq!(send(&router, "/api/tree?table=missing", None).await?.0, 400);
    Ok(())
}

#[tokio::test]
async fn pool_checkpoint_and_partial_batch_recovery() -> Result<()> {
    let (dir, router) = app()?;
    let(code,b)=send(&router,"/api/query",Some(json!({"sql":"CREATE TABLE t(id INT PRIMARY KEY); INSERT INTO t VALUES (1); INSERT INTO t VALUES (2),(1);"}))).await?;
    assert_eq!(code, 400);
    assert!(b["error"].is_string());
    assert!(dir.path().join("studio.db.journal").exists());
    let dirty = ok(&router, "/api/buffer", None).await?;
    assert_eq!(dirty["frames"].as_array().unwrap().len(), 64);
    assert!(dirty["frames"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["dirty"] == true));
    let clean = ok(&router, "/api/checkpoint", Some(json!({}))).await?;
    assert!(clean["frames"]
        .as_array()
        .unwrap()
        .iter()
        .all(|f| f["dirty"] == false));
    assert!(!dir.path().join("studio.db.journal").exists());
    drop(router);
    let mut db = Database::open(dir.path().join("studio.db"), 2, 4)?;
    assert_eq!(db.execute("SELECT * FROM t")?.rows, vec![vec![json!(1)]]);
    Ok(())
}

#[tokio::test]
async fn benchmark_is_measured_and_isolated() -> Result<()> {
    let (_dir, router) = app()?;
    let data = ok(&router, "/api/benchmark", Some(json!({"rows":1000}))).await?;
    assert_eq!(data["index_scanned"], 1);
    assert_eq!(data["seq_scanned"], 1000);
    for key in ["write_ms", "index_us", "seq_us", "speedup"] {
        assert!(data[key].as_f64().unwrap() > 0.);
    }
    assert_eq!(
        send(&router, "/api/benchmark", Some(json!({"rows":99999})))
            .await?
            .0,
        400
    );
    assert_eq!(ok(&router, "/api/status", None).await?["tables"], json!([]));
    Ok(())
}

#[tokio::test]
async fn reject_foreign_origins_hosts_and_non_json_writes() -> Result<()> {
    let (_dir, router) = app()?;
    for (host, origin, status) in [
        ("127.0.0.1:8080", "https://other.invalid", 403),
        ("other.invalid", "http://other.invalid", 403),
        ("localhost", "http://localhost", 415),
    ] {
        let req = Request::builder()
            .method("POST")
            .uri("/api/sample")
            .header("host", host)
            .header("origin", origin)
            .body(Body::from("{}"))?;
        assert_eq!(router.clone().oneshot(req).await?.status(), status);
    }
    assert_eq!(ok(&router, "/api/status", None).await?["tables"], json!([]));
    Ok(())
}
