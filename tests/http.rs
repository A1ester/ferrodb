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
    send_as(app, uri, payload, &[]).await
}

async fn send_as(
    app: &Router,
    uri: &str,
    payload: Option<Value>,
    headers: &[(&str, &str)],
) -> Result<(StatusCode, Value)> {
    let mut builder = Request::builder().uri(uri).header("host", "127.0.0.1:8080");
    for &(name, value) in headers {
        builder = builder.header(name, value);
    }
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
    assert_eq!(
        schema["tables"][1]["indexes"][0]["name"],
        "idx_orders_status_amount"
    );
    assert_eq!(
        schema["tables"][1]["indexes"][0]["columns"],
        json!(["status", "amount"])
    );
    let wal = ok(&router, "/api/wal", None).await?;
    assert_eq!(
        wal["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "COMMIT")
            .count(),
        1
    );
    sql(&router, "UPDATE orders SET amount = 713.5 WHERE id = 3").await?;
    //Simulate a database created from the old, unindexed sample.
    sql(&router, "DROP INDEX idx_orders_status_amount").await?;
    ok(&router, "/api/sample", Some(json!({}))).await?;
    ok(&router, "/api/sample", Some(json!({}))).await?;
    assert_eq!(
        ok(&router, "/api/status", None).await?["tables"][1]["indexes"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        sql(&router, "SELECT amount FROM orders WHERE id=3").await?["rows"],
        json!([[713.5]])
    );
    Ok(())
}

#[tokio::test]
async fn sample_conflict_does_not_touch_existing_objects() -> Result<()> {
    let (_dir, router) = app()?;
    sql(&router, "BEGIN").await?;
    ok(&router, "/api/sample", Some(json!({}))).await?;
    assert_eq!(ok(&router, "/api/wal", None).await?["state"], "active");
    sql(&router, "ROLLBACK").await?;
    assert!(sql(&router, "SHOW TABLES").await?["rows"]
        .as_array()
        .unwrap()
        .is_empty());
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
    sql(
        &router,
        "DROP TABLE products; BEGIN; CREATE TABLE existing(id INT PRIMARY KEY, tag TEXT);
        CREATE INDEX idx_orders_status_amount ON existing(tag)",
    )
    .await?;
    assert_eq!(send(&router, "/api/sample", Some(json!({}))).await?.0, 400);
    assert_eq!(ok(&router, "/api/wal", None).await?["state"], "active");
    assert_eq!(
        sql(&router, "SHOW TABLES").await?["rows"],
        json!([["existing", 0]])
    );
    sql(&router, "ROLLBACK").await?;
    Ok(())
}

#[tokio::test]
async fn failed_rollback_exposes_only_diagnostics_and_never_republishes() -> Result<()> {
    use std::fs;
    let dir = tempfile::tempdir()?;
    let mut master = Database::open(dir.path().join("studio.db"), 4, 4)?;
    master.execute_batch("BEGIN; CREATE TABLE transient(id INT PRIMARY KEY)")?;
    let db = dir.path().join("studio.db");
    let wal = dir.path().join("studio.db.wal");
    //Simulate storage damage between BEGIN and ROLLBACK.
    let file = fs::OpenOptions::new().write(true).open(&wal)?;
    file.set_len(0)?;
    drop(file);
    let tx = "/api/transaction";
    assert!(master.execute("ROLLBACK").is_err());
    let router = web::router(Arc::new(Mutex::new(master)), 4);
    assert_eq!(ok(&router, "/api/wal", None).await?["state"], "faulted");
    for (url, body) in [
        ("/api/status", None),
        ("/api/page/0", None),
        (
            "/api/query",
            Some(json!({"sql":"CREATE TABLE retry (id INT PRIMARY KEY)"})),
        ),
        ("/api/checkpoint", Some(json!({}))),
        (tx, Some(json!({"action":"commit"}))),
    ] {
        assert_eq!(send(&router, url, body).await?.0, 503);
    }
    drop(router);
    assert_eq!(wal.metadata()?.len(), 0);
    assert_eq!(Database::open(db, 2, 4)?.schema(), json!([]));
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
    let wal = dir.path().join("studio.db.wal");
    assert!(wal.metadata()?.len() > 0);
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
    assert_eq!(wal.metadata()?.len(), 0);
    drop(router);
    let mut db = Database::open(dir.path().join("studio.db"), 2, 4)?;
    assert_eq!(db.execute("SELECT * FROM t")?.rows, vec![vec![json!(1)]]);
    Ok(())
}

#[tokio::test]
async fn transactions_follow_the_session_even_for_raw_sql() -> Result<()> {
    let (_dir, router) = app()?;
    let mine = [("x-ferro-session", "first")];
    let other = [("x-ferro-session", "second")];
    let control = "/api/transaction";
    let (_, wal) = send_as(&router, control, Some(json!({"action":"begin"})), &mine).await?;
    assert_eq!(wal["state"], "active");
    assert_eq!(wal["owned"], true);
    let tx = wal["tx_id"].as_u64().unwrap().to_string();
    let guarded = [mine[0], ("x-ferro-tx", tx.as_str())];
    let create = json!({"sql":"CREATE TABLE pending (id INT PRIMARY KEY)"});
    assert_eq!(
        send_as(&router, "/api/query", Some(create.clone()), &guarded)
            .await?
            .0,
        200
    );
    //Uncommitted DDL is only visible through the owner's snapshot.
    assert_eq!(
        send_as(&router, "/api/status", None, &other).await?.1["tables"],
        json!([])
    );
    assert_eq!(send_as(&router, "/api/page/0", None, &other).await?.0, 200);
    assert_eq!(
        send_as(&router, "/api/btree/pending", None, &other)
            .await?
            .0,
        400
    );
    assert_eq!(
        send_as(&router, "/api/tree?table=pending", None, &mine)
            .await?
            .0,
        200
    );
    assert_eq!(ok(&router, "/api/status", None).await?["tables"], json!([]));
    assert_eq!(
        send_as(&router, "/api/wal", None, &other).await?.1["owned"],
        false
    );
    assert_eq!(
        send_as(&router, "/api/checkpoint", Some(json!({})), &mine)
            .await?
            .0,
        409
    );
    let stolen = [other[0], ("x-ferro-tx", tx.as_str())];
    assert_eq!(
        send_as(&router, control, Some(json!({"action":"commit"})), &stolen)
            .await?
            .0,
        409
    );
    let (_, rolled) = send_as(
        &router,
        control,
        Some(json!({"action":"rollback"})),
        &guarded,
    )
    .await?;
    assert_eq!(rolled["state"], "idle");
    assert_eq!(
        send_as(&router, "/api/query", Some(create), &guarded)
            .await?
            .0,
        409
    );
    assert_eq!(ok(&router, "/api/status", None).await?["tables"], json!([]));
    let begin = json!({"sql":"BEGIN TRANSACTION; CREATE TABLE visible (id INT PRIMARY KEY)"});
    assert_eq!(
        send_as(&router, "/api/query", Some(begin), &other).await?.0,
        200
    );
    assert_eq!(
        send_as(&router, control, Some(json!({"action":"commit"})), &mine)
            .await?
            .0,
        400
    );
    let (_, committed) =
        send_as(&router, control, Some(json!({"action":"commit"})), &other).await?;
    assert_eq!(committed["state"], "idle");
    assert!(committed["wal_bytes"].as_u64().unwrap() > 0);
    let events = committed["events"].as_array().unwrap();
    //Private rollbacks never touch the durable WAL.
    for tag in ["BEGIN", "PAGE_WRITE", "COMMIT"] {
        assert!(
            events.iter().any(|e| e["kind"] == tag),
            "{tag} missing in {events:?}"
        );
    }
    assert_eq!(
        sql(&router, "SHOW TABLES").await?["rows"],
        json!([["visible", 0]])
    );
    let checkpoint = ok(&router, control, Some(json!({"action":"checkpoint"}))).await?;
    assert_eq!(checkpoint["wal_bytes"], 0);
    assert_eq!(checkpoint["lsn"], checkpoint["checkpoint_lsn"]);
    assert_eq!(
        send(&router, control, Some(json!({"action":"bogus"})))
            .await?
            .0,
        400
    );
    Ok(())
}

#[tokio::test]
async fn failed_mvcc_publish_blocks_other_sessions() -> Result<()> {
    let (dir, router) = app()?;
    sql(
        &router,
        "CREATE TABLE data (id INT PRIMARY KEY); BEGIN; INSERT INTO data VALUES(1)",
    )
    .await?;
    let wal = dir.path().join("studio.db.wal");
    let file = std::fs::OpenOptions::new().write(true).open(&wal)?;
    assert!(file.metadata()?.len() > 0);
    file.set_len(0)?;
    drop(file);
    assert_eq!(
        send(
            &router,
            "/api/transaction",
            Some(json!({"action":"commit"}))
        )
        .await?
        .0,
        500
    );
    let other = [("x-ferro-session", "other")];
    assert_eq!(
        send_as(&router, "/api/wal", None, &other).await?.1["state"],
        "faulted"
    );
    assert_eq!(send_as(&router, "/api/status", None, &other).await?.0, 503);
    assert_eq!(
        send_as(
            &router,
            "/api/query",
            Some(json!({"sql":"CREATE TABLE retry(id INT PRIMARY KEY)"})),
            &other
        )
        .await?
        .0,
        503
    );
    Ok(())
}

#[tokio::test]
async fn snapshots_and_index_visibility_are_session_local() -> Result<()> {
    let (_dir, router) = app()?;
    let a = [("x-ferro-session", "writer")];
    let b = [("x-ferro-session", "reader")];
    let tx = "/api/transaction";
    let stmt = "/api/query";
    let probe = "/api/probe?table=t&key=1";
    let tree = "/api/btree/t?index=by_name";
    sql(&router,"CREATE TABLE t(id INT PRIMARY KEY,name TEXT); INSERT INTO t VALUES(1,'A'),(2,'B'),(3,'C'); CREATE INDEX by_name ON t(name)").await?;
    let (writer, reader) = tokio::join!(
        send_as(&router, tx, Some(json!({"action":"begin"})), &a),
        send_as(&router, tx, Some(json!({"action":"begin"})), &b)
    );
    let (writer, reader) = (writer?.1, reader?.1);
    assert_ne!(writer["tx_id"], reader["tx_id"]);
    assert_eq!(writer["snapshot"], reader["snapshot"]);
    assert!(writer["snapshot"].is_number());
    assert_eq!(
        send_as(
            &router,
            stmt,
            Some(json!({"sql":"UPDATE t SET name='new' WHERE id=1"})),
            &a
        )
        .await?
        .0,
        200
    );
    assert_eq!(
        send_as(&router, probe, None, &a).await?.1["row"],
        json!([1, "new"])
    );
    assert_eq!(
        send_as(&router, probe, None, &b).await?.1["row"],
        json!([1, "A"])
    );
    let previous = send_as(&router, tree, None, &b).await?.1;
    let changed = send_as(&router, tree, None, &a).await?.1;
    assert_ne!(previous["levels"], changed["levels"]);
    assert_eq!(
        send_as(&router, tx, Some(json!({"action":"commit"})), &a)
            .await?
            .0,
        200
    );
    assert_eq!(
        send_as(&router, probe, None, &b).await?.1["row"],
        json!([1, "A"])
    );
    assert_eq!(send_as(&router, tree, None, &b).await?.1, previous);
    assert_eq!(ok(&router, tree, None).await?, changed);
    let pinned = send_as(&router, "/api/wal", None, &b).await?.1;
    assert_eq!(pinned["mvcc"]["oldest"], reader["snapshot"]);
    assert_eq!(pinned["mvcc"]["active"].as_array().unwrap().len(), 1);
    assert_eq!(pinned["mvcc"]["active"][0]["tx_id"], reader["tx_id"]);
    assert!(pinned["mvcc"]["retained_versions"].as_u64().unwrap() >= 1);
    assert_eq!(
        send_as(
            &router,
            stmt,
            Some(json!({"sql":"DELETE FROM t WHERE id=1"})),
            &b
        )
        .await?
        .0,
        200
    );
    let (code, error) = send_as(&router, stmt, Some(json!({"sql":"COMMIT"})), &b).await?;
    assert_eq!(code, 409, "{error}");
    let idle = send_as(&router, "/api/wal", None, &b).await?.1;
    assert_eq!(idle["state"], "idle");
    assert_eq!(idle["mvcc"]["conflicts"], 1);
    assert_eq!(idle["mvcc"]["retained_versions"], 0);
    assert_eq!(
        send_as(&router, probe, None, &b).await?.1["row"],
        json!([1, "new"])
    );
    assert!(ok(&router, "/api/probe?table=t&key=-1", None).await?["row"].is_null());
    assert_eq!(
        send(&router, "/api/probe?table=t%3BDROP%20TABLE%20t&key=1", None)
            .await?
            .0,
        400
    );
    Ok(())
}

fn check_layout(info: &Value) {
    assert_eq!(info["bytes"].as_array().unwrap().len(), 4096);
    assert_eq!(
        info["used"].as_u64().unwrap() + info["free"].as_u64().unwrap(),
        4096
    );
    let mut end = 0;
    for field in info["fields"].as_array().unwrap() {
        assert_eq!(field["start"], end);
        let next = field["end"].as_u64().unwrap();
        assert!(next > end && next <= 4096);
        end = next;
    }
    assert_eq!(end, 4096);
}

#[tokio::test]
async fn page_and_tree_inspection_bypass_even_a_one_frame_pool() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("studio.db");
    let db = Database::open(&path, 1, 4)?;
    let router = web::router(Arc::new(Mutex::new(db)), 4);
    let insert = format!("CREATE TABLE t(id INT PRIMARY KEY,v TEXT); INSERT INTO t VALUES (1,'{}'),(3,'b'),(5,'c'),(7,'d')", "x".repeat(6000));
    sql(&router, &insert).await?;
    let stats = ok(&router, "/api/buffer", None).await?;
    let tree = ok(&router, "/api/btree/t", None).await?;
    assert_eq!(ok(&router, "/api/tree?table=t", None).await?, tree);
    let root_id = tree["root"].as_u64().unwrap();
    let leaf_id = tree["levels"][1][0]["id"].as_u64().unwrap();
    let root = ok(&router, &format!("/api/page/{root_id}"), None).await?;
    let leaf = ok(&router, &format!("/api/page/{leaf_id}"), None).await?;
    assert_eq!(root["kind"], "Internal");
    assert_eq!(leaf["kind"], "Leaf");
    assert_eq!(leaf["dirty"], true);
    assert!(leaf["page_lsn"].is_number());
    assert_eq!(
        leaf["entries"],
        tree["levels"][1][0]["keys"].as_array().unwrap().len()
    );
    assert_eq!(leaf["next"], tree["levels"][1][1]["id"]);
    let raw: Vec<u8> = serde_json::from_value(leaf["bytes"].clone())?;
    assert_eq!(&raw[..4], b"BPL2");
    let start = u16::from_le_bytes(raw[6..8].try_into()?) as usize;
    let count = u16::from_le_bytes(raw[4..6].try_into()?) as usize;
    assert_eq!(leaf["free"], start - (12 + count * 12));
    let fields = leaf["fields"].as_array().unwrap();
    let gap = fields.iter().find(|f| f["kind"] == "free").unwrap();
    assert_eq!(gap["start"], 12 + count * 12);
    assert_eq!(gap["end"], start);
    assert_eq!(i64::from_le_bytes(raw[12..20].try_into()?), 1);
    let kinds: Vec<_> = leaf["fields"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["kind"].as_str().unwrap())
        .collect();
    for name in ["header", "key", "length", "data", "free"] {
        assert!(kinds.contains(&name));
    }
    let descriptor = u32::from_le_bytes(raw[20..24].try_into()?);
    assert_eq!(descriptor >> 24, 128);
    assert!(descriptor & 0x00ff_ffff >= 6000);
    let overflow_id = u32::from_le_bytes(raw[4092..4096].try_into()?);
    let overflow = ok(&router, &format!("/api/page/{overflow_id}"), None).await?;
    assert_eq!(overflow["kind"], "Overflow");
    assert_eq!(overflow["used"], 4096);
    let header = ok(&router, "/api/page/0", None).await?;
    assert_eq!(header["kind"], "Header");
    let header_bytes: Vec<u8> = serde_json::from_value(header["bytes"].clone())?;
    let catalog_id = u32::from_le_bytes(header_bytes[16..20].try_into()?);
    let catalog = ok(&router, &format!("/api/page/{catalog_id}"), None).await?;
    assert_eq!(catalog["kind"], "Catalog");
    for info in [&header, &root, &leaf, &overflow, &catalog] {
        check_layout(info);
    }
    assert_eq!(ok(&router, "/api/next-key?table=t", None).await?["key"], 8);
    for uri in [
        "/api/page/-1",
        "/api/page/4294967295",
        "/api/page/invalid",
        "/api/btree/missing",
    ] {
        assert_eq!(send(&router, uri, None).await?.0, 400);
    }
    assert_eq!(ok(&router, "/api/buffer", None).await?, stats);
    ok(&router, "/api/checkpoint", Some(json!({}))).await?;
    let after = ok(&router, &format!("/api/page/{leaf_id}"), None).await?;
    assert_eq!(after["dirty"], false);
    assert_eq!(after["bytes"], leaf["bytes"]);
    drop(router);
    let file = std::fs::read(&path)?;
    let offset = leaf_id as usize * 4096;
    assert_eq!(&file[offset..offset + 4096], raw.as_slice());
    let db = Database::open(path, 1, 128)?;
    let router = web::router(Arc::new(Mutex::new(db)), 128);
    let info = ok(&router, "/api/status", None).await?;
    assert_eq!(info["order"], 128);
    assert_eq!(info["tables"][0]["order"], 4);
    sql(&router, "DROP TABLE t").await?;
    let freed = ok(&router, &format!("/api/page/{leaf_id}"), None).await?;
    assert_eq!(freed["kind"], "Free");
    check_layout(&freed);
    Ok(())
}

#[tokio::test]
async fn secondary_tree_and_overflow_pages_bypass_a_one_frame_pool() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Database::open(dir.path().join("studio.db"), 1, 4)?;
    let router = web::router(Arc::new(Mutex::new(db)), 4);
    sql(
        &router,
        &format!(
            "CREATE TABLE t (id INT PRIMARY KEY, tag TEXT, n INT NOT NULL);
         INSERT INTO t VALUES (1,'Paid',8),(2,'Paid',8),(3,NULL,8),(4,'{}',8);
         CREATE INDEX by_tag ON t (tag,n)",
            "z".repeat(6000)
        ),
    )
    .await?;
    let stats = ok(&router, "/api/buffer", None).await?;
    let schema = ok(&router, "/api/status", None).await?;
    let table = &schema["tables"][0];
    assert_eq!(table["columns"][2]["not_null"], true);
    assert_eq!(table["columns"][1]["not_null"], false);
    let route = "/api/btree/t?index=by_tag";
    let tree = ok(&router, route, None).await?;
    assert_eq!(
        ok(&router, "/api/tree?table=t&index=BY_TAG", None).await?,
        tree
    );
    assert_eq!(tree["root"], table["indexes"][0]["root"]);
    assert_eq!(
        tree["levels"][1][0]["keys"],
        json!(["(NULL, 8, 3)", "('Paid', 8, 1)"])
    );
    assert_eq!(tree["levels"][1][1]["keys"][0], "('Paid', 8, 2)");
    let primary = ok(&router, "/api/btree/t?index=PRIMARY", None).await?;
    assert_ne!(tree["root"], primary["root"]);
    let internal = ok(&router, &format!("/api/page/{}", tree["root"]), None).await?;
    let leaf = ok(
        &router,
        &format!("/api/page/{}", tree["levels"][1][1]["id"]),
        None,
    )
    .await?;
    assert_eq!(internal["kind"], "Index internal");
    assert_eq!(leaf["kind"], "Index leaf");
    let pointer = leaf["fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["label"] == "First key overflow page")
        .unwrap()["start"]
        .as_u64()
        .unwrap() as usize;
    let bytes: Vec<u8> = serde_json::from_value(leaf["bytes"].clone())?;
    let id = u32::from_le_bytes(bytes[pointer..pointer + 4].try_into()?);
    let overflow = ok(&router, &format!("/api/page/{id}"), None).await?;
    assert_eq!(overflow["kind"], "Index overflow");
    assert_eq!(overflow["used"], 4096);
    for page in [&internal, &leaf, &overflow] {
        check_layout(page);
    }
    assert_eq!(
        send(&router, "/api/btree/t?index=missing", None).await?.0,
        400
    );
    assert_eq!(ok(&router, "/api/buffer", None).await?, stats);
    sql(&router, "BEGIN; DROP INDEX by_tag").await?;
    assert_eq!(send(&router, route, None).await?.0, 400);
    sql(&router, "ROLLBACK").await?;
    assert_eq!(ok(&router, route, None).await?, tree);
    Ok(())
}

fn operator<'a>(op: &'a Value, name: &str) -> Option<&'a Value> {
    if op["name"] == name {
        return Some(op);
    }
    op["children"]
        .as_array()?
        .iter()
        .find_map(|child| operator(child, name))
}

#[tokio::test]
async fn complex_plans_and_null_results_reach_studio() -> Result<()> {
    let (_dir, router) = app()?;
    ok(&router, "/api/sample", Some(json!({}))).await?;
    let query = "SELECT c.id, c.name, COUNT(o.id) AS orders, SUM(o.amount) AS revenue
        FROM customers c LEFT JOIN orders o ON c.id = o.customer_id
        GROUP BY c.id, c.name HAVING COUNT(o.id) >= 1 ORDER BY revenue DESC, c.id";
    let dry = sql(&router, &format!("EXPLAIN {query}")).await?;
    let actual = sql(&router, &format!("EXPLAIN ANALYZE {query}")).await?;
    for (name, rows) in [("HashJoin", 24), ("Aggregate", 8)] {
        let expected = operator(&dry["operator"], name).unwrap();
        assert!(expected["actual_rows"].is_null());
        let op = operator(&actual["operator"], name).unwrap();
        assert!(op["estimated_rows"].is_number());
        assert_eq!(op["actual_rows"], rows);
        assert!(op["pages"].is_number() && op["elapsed_us"].is_number());
        assert!(op["details"].is_string());
    }
    let nested = sql(
        &router,
        "EXPLAIN ANALYZE SELECT c.id FROM customers c JOIN products p ON p.id > c.id",
    )
    .await?;
    let op = operator(&nested["operator"], "NestedLoopJoin").unwrap();
    assert_eq!(op["actual_rows"], 28);
    let indexed = sql(&router, "EXPLAIN ANALYZE SELECT id, amount FROM orders WHERE status='Paid' AND amount>=100 ORDER BY amount DESC").await?;
    assert_eq!(indexed["plan"], "SECONDARY_INDEX_SCAN");
    let scan = operator(&indexed["operator"], "SECONDARY_INDEX_SCAN").unwrap();
    assert!(scan["details"]
        .as_str()
        .unwrap()
        .contains("idx_orders_status_amount"));
    assert_eq!(scan["actual_rows"], 5);
    let tree = ok(
        &router,
        "/api/btree/orders?index=idx_orders_status_amount",
        None,
    )
    .await?;
    let primary = ok(&router, "/api/btree/orders", None).await?;
    let visited = indexed["visited_pages"].as_array().unwrap();
    assert!(visited.contains(&tree["root"]) && visited.contains(&primary["root"]));
    let combined = sql(
        &router,
        "EXPLAIN ANALYZE SELECT c.id, SUM(o.amount)
        FROM orders o INNER JOIN customers c ON c.id=o.customer_id
        WHERE o.status='Paid' AND o.amount>=100 GROUP BY c.id",
    )
    .await?;
    let aggregate = operator(&combined["operator"], "Aggregate").unwrap();
    let join = operator(aggregate, "HashJoin").unwrap();
    assert_eq!(
        operator(join, "SECONDARY_INDEX_SCAN").unwrap()["actual_rows"],
        5
    );
    let nulls = sql(&router, "SELECT c.id, o.status FROM customers c LEFT JOIN orders o ON c.id=o.customer_id AND o.id<0 WHERE c.id=1").await?;
    assert_eq!(nulls["rows"], json!([[1, null]]));
    Ok(())
}

#[tokio::test]
async fn analyzed_plan_reports_runtime_and_query_page_ids() -> Result<()> {
    let (_dir, router) = app()?;
    ok(&router, "/api/sample", Some(json!({}))).await?;
    let explain = sql(&router, "EXPLAIN SELECT id FROM orders LIMIT 3").await?;
    assert_eq!(explain["kind"], "explain");
    assert!(explain["operator"]["actual_rows"].is_null());
    let result = sql(&router, "EXPLAIN ANALYZE SELECT id FROM orders LIMIT 3").await?;
    assert_eq!(result["kind"], "analyze");
    assert_eq!(result["scanned_rows"], 3);
    assert_eq!(result["operator"]["actual_rows"], 3);
    assert!(result["operator"]["estimated_rows"].is_number());
    assert!(result["operator"]["elapsed_us"].is_number());
    let tree = ok(&router, "/api/btree/orders", None).await?;
    assert_eq!(result["visited_pages"][0], tree["root"]);
    Ok(())
}

#[tokio::test]
async fn benchmark_is_measured_and_isolated() -> Result<()> {
    let (_dir, router) = app()?;
    let data = ok(&router, "/api/benchmark", Some(json!({"rows":1000}))).await?;
    assert_eq!(data["index_scanned"], 1);
    assert_eq!(data["seq_scanned"], 1000);
    assert_eq!(data["secondary_seq_scanned"], 1000);
    assert_eq!(data["secondary_scanned"], 1);
    for key in [
        "write_ms",
        "index_us",
        "seq_us",
        "speedup",
        "secondary_us",
        "secondary_seq_us",
    ] {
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

#[tokio::test]
async fn constraints_and_vacuum_through_the_sql_endpoint() -> Result<()> {
    let (_dir, router) = app()?;
    let state = ok(&router, "/api/status", None).await?;
    assert_eq!(state["work_mem"], 8 * 1024 * 1024);
    sql(
        &router,
        "CREATE TABLE goods(id INT PRIMARY KEY, label TEXT UNIQUE, qty INT DEFAULT 2 CHECK(qty>0))",
    )
    .await?;
    sql(
        &router,
        "INSERT INTO goods (id,label) VALUES (1,'x'),(2,'y')",
    )
    .await?;
    let state = ok(&router, "/api/status", None).await?;
    assert_eq!(state["tables"][0]["indexes"][0]["unique"], true);
    let packed = sql(&router, "VACUUM").await?;
    assert_eq!(packed["plan"], "VACUUM");
    assert!(packed["rows"][0][1].is_u64());
    let data = sql(
        &router,
        "WITH q AS (SELECT id,qty FROM goods) SELECT id,qty*3 FROM q ORDER BY id LIMIT 1 OFFSET 1",
    )
    .await?;
    assert_eq!(data["rows"], json!([[2, 6]]));
    Ok(())
}

#[tokio::test]
async fn studio_only_advertises_the_bound_loopback_endpoint() -> Result<()> {
    let (_dir, standalone) = app()?;
    assert!(ok(&standalone, "/api/status", None).await?["pgwire"].is_null());
    let dir = tempfile::tempdir()?;
    let db = Database::open(dir.path().join("shared.db"), 4, 8)?;
    let engine = ferrodb::sql::Engine::new(Arc::new(Mutex::new(db)));
    let pg = ferrodb::pgwire::listen(engine.clone(), 0)?;
    let studio = web::studio(engine.clone(), 8, Some(&pg));
    assert!(pg.port() > 0);
    for route in ["/api/status", "/api/wal"] {
        let body = ok(&studio, route, None).await?;
        assert_eq!(
            body["pgwire"],
            json!({"host":"127.0.0.1","port":pg.port(),"clients":0})
        );
    }
    let mut client = engine.session()?;
    client.execute("BEGIN")?;
    client.execute("CREATE TABLE outside(id INT PRIMARY KEY)")?;
    assert_eq!(ok(&studio, "/api/status", None).await?["tables"], json!([]));
    client.execute("COMMIT")?;
    assert_eq!(
        ok(&studio, "/api/status", None).await?["tables"][0]["name"],
        "outside"
    );
    Ok(())
}

#[tokio::test]
async fn studio_exposes_transactional_histograms() -> Result<()> {
    let (_dir, studio) = app()?;
    let query = |sql: &str| ok(&studio, "/api/query", Some(json!({"sql":sql})));
    query("CREATE TABLE inventory(id INT PRIMARY KEY, code TEXT);INSERT INTO inventory VALUES (1,NULL),(2,'r'),(3,'r'),(4,'b');ANALYZE inventory").await?;
    let data = ok(&studio, "/api/status", None).await?;
    let dist = &data["tables"][0]["statistics"]["columns"][1];
    assert_eq!(dist["ndv"], 2);
    assert_eq!(dist["nulls"], 1);
    assert_eq!(dist["min"], "b");
    assert_eq!(dist["max"], "r");
    assert_eq!(
        dist["buckets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["rows"].as_u64().unwrap())
            .sum::<u64>(),
        3
    );
    query("BEGIN;UPDATE inventory SET code='x' WHERE id=2").await?;
    assert!(ok(&studio, "/api/status", None).await?["tables"][0]["statistics"].is_null());
    query("ROLLBACK").await?;
    assert_eq!(
        ok(&studio, "/api/status", None).await?["tables"],
        data["tables"]
    );
    Ok(())
}
