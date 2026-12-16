use anyhow::Result;
use ferrodb::sql::{Database, Engine};
use serde_json::json;
use std::process::Command;
use std::sync::{Arc, Mutex};
use tempfile::tempdir;

fn data(db: &mut Database) -> Result<()> {
    db.execute("CREATE TABLE t(id INT PRIMARY KEY, x INT, y INT)")?;
    let text = (0..500)
        .map(|i| format!("({},{},{i})", i * 100, if i < 450 { 0 } else { 1 }))
        .collect::<Vec<_>>()
        .join(",");
    db.execute(&format!("INSERT INTO t VALUES {text}"))?;
    db.execute_batch("CREATE INDEX ix ON t(x); CREATE INDEX iy ON t(y)")?;
    Ok(())
}

#[test]
fn analyze_skew_costs_sparse_keys_and_out_of_core_histograms() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("stats.db");
    let mut db = Database::open(&path, 4, 16)?;
    data(&mut db)?;
    let common = "EXPLAIN SELECT id FROM t WHERE x=0";
    assert_eq!(db.execute(common)?.plan, "SECONDARY_INDEX_SCAN");
    db.set_work_mem(16384)?;
    let r = db.execute("aNaLyZe T")?;
    assert_eq!(r.scanned_rows, 500);
    assert!(r.spill_bytes > 0 && r.spill_files > 0);
    assert_eq!(json!(r.rows[1]), json!(["t", "x", 500, 2, 0, 0, 1, 32]));
    let stats = db.schema()[0]["statistics"].clone();
    let buckets = stats["columns"][1]["buckets"].as_array().unwrap();
    assert_eq!(buckets.len(), 32);
    assert!(buckets
        .iter()
        .all(|b| matches!(b["rows"].as_u64(), Some(15 | 16))));
    assert_eq!(db.execute(common)?.plan, "SEQ_SCAN");
    let rare = db.execute("EXPLAIN ANALYZE SELECT id FROM t WHERE x=1")?;
    assert_eq!(rare.plan, "SECONDARY_INDEX_SCAN");
    assert_eq!(rare.operator.unwrap().estimated_rows, 50);
    assert_eq!(rare.scanned_rows, 50);
    let selective = db.execute("EXPLAIN SELECT id FROM t WHERE x=0 AND y=2")?;
    assert!(selective.rows[0][4].as_str().unwrap().starts_with("iy "));
    let small = db.execute("EXPLAIN SELECT id FROM t WHERE y>=490")?;
    assert_eq!(small.operator.unwrap().estimated_rows, 10);
    let pk = db.execute("EXPLAIN SELECT id FROM t WHERE id>=100 AND id<=800")?;
    assert_eq!(pk.plan, "INDEX_SCAN");
    assert_eq!(pk.operator.unwrap().estimated_rows, 8);
    assert_eq!(
        db.execute("EXPLAIN SELECT id FROM t WHERE id>50000")?
            .operator
            .unwrap()
            .estimated_rows,
        0
    );
    db.execute("CHECKPOINT")?;
    drop(db);
    let mut db = Database::open(&path, 2, 16)?;
    assert_eq!(db.schema()[0]["statistics"], stats);
    assert_eq!(db.execute(common)?.plan, "SEQ_SCAN");
    db.execute("VACUUM")?;
    assert_eq!(db.schema()[0]["statistics"], stats);
    Ok(())
}

#[test]
fn analyze_all_handles_null_empty_text_and_signed_zero() -> Result<()> {
    let dir = tempdir()?;
    let mut db = Database::open(dir.path().join("all.db"), 4, 8)?;
    assert!(db.execute("ANALYZE")?.rows.is_empty());
    db.execute_batch("CREATE TABLE a(id INT PRIMARY KEY, x FLOAT, y TEXT, z INT);
       CREATE TABLE b(id INT PRIMARY KEY);
       INSERT INTO a VALUES (-3,-0.0,'h',NULL),(1,0.0,NULL,NULL),(2,3.25,'a',NULL),(3,NULL,'a',NULL)")?;
    let r = db.execute("ANALYZE")?;
    assert_eq!(r.scanned_rows, 4);
    assert_eq!(r.rows.len(), 5);
    let schema = db.schema();
    let cols = &schema[0]["statistics"]["columns"];
    assert_eq!(cols[1]["ndv"], 2);
    assert_eq!(cols[1]["nulls"], 1);
    assert_eq!(cols[2]["min"], "a");
    assert_eq!(cols[2]["max"], "h");
    assert_eq!(cols[3]["nulls"], 4);
    assert_eq!(cols[3]["ndv"], 0);
    assert_eq!(cols[3]["buckets"], json!([]));
    assert_eq!(schema[1]["statistics"]["rows"], 0);
    assert_eq!(
        db.execute("EXPLAIN SELECT * FROM a WHERE z IS NULL")?
            .operator
            .unwrap()
            .estimated_rows,
        4
    );
    assert_eq!(
        db.execute("EXPLAIN SELECT * FROM a WHERE z IS NOT NULL")?
            .operator
            .unwrap()
            .estimated_rows,
        0
    );
    assert!(db.execute("ANALYZE missing").is_err());
    assert!(db.execute("ANALYZE a b").is_err());
    assert_eq!(db.schema(), schema);
    Ok(())
}

#[test]
fn invalidation_and_rollback_are_transactional() -> Result<()> {
    let dir = tempdir()?;
    let mut db = Database::open(dir.path().join("undo.db"), 2, 8)?;
    db.execute_batch("CREATE TABLE t(id INT PRIMARY KEY, v INT);INSERT INTO t VALUES(1,10),(2,20); BEGIN; ANALYZE; ROLLBACK")?;
    assert!(db.schema()[0]["statistics"].is_null());
    db.execute("ANALYZE t")?;
    let original = db.schema();
    for change in [
        "DELETE FROM t WHERE id=1",
        "UPDATE t SET v=v+1",
        "INSERT INTO t VALUES(3,30)",
        "ALTER TABLE t ADD z INT",
        "ALTER TABLE t DROP v",
    ] {
        db.execute("BEGIN")?;
        db.execute(change)?;
        assert!(db.schema()[0]["statistics"].is_null());
        db.execute("ROLLBACK")?;
        assert_eq!(db.schema(), original);
    }
    db.execute_batch("BEGIN;UPDATE t SET v=99 WHERE id=1; ANALYZE t")?;
    assert_eq!(db.schema()[0]["statistics"]["columns"][1]["max"], 99);
    assert!(db.execute("INSERT INTO t VALUES(1,10)").is_err());
    assert_eq!(db.schema(), original);
    db.execute_batch("ALTER TABLE t RENAME COLUMN v TO renamed; CREATE INDEX nv ON t(renamed)")?;
    assert_eq!(
        db.schema()[0]["statistics"]["columns"][1]["name"],
        "renamed"
    );
    db.execute("DELETE FROM t")?;
    assert!(db.schema()[0]["statistics"].is_null());
    Ok(())
}

#[test]
fn stale_analysis_cannot_replace_current_distribution() -> Result<()> {
    let dir = tempdir()?;
    let db = Database::open(dir.path().join("mvcc.db"), 3, 8)?;
    let engine = Engine::new(Arc::new(Mutex::new(db)));
    let mut a = engine.session()?;
    let mut b = engine.session()?;
    a.execute_batch("CREATE TABLE t(id INT PRIMARY KEY, v INT);INSERT INTO t VALUES(1,8),(2,3); BEGIN; ANALYZE t")?;
    b.execute("UPDATE t SET v=10 WHERE id=2")?;
    assert!(a.execute("COMMIT").is_err());
    assert!(b.with(|db| Ok(db.schema()))?[0]["statistics"].is_null());
    b.execute("ANALYZE t")?;
    a.execute_batch("BEGIN; UPDATE t SET v=4 WHERE id=1")?;
    b.execute("UPDATE t SET v=12 WHERE id=2")?;
    a.execute("COMMIT")?;
    assert!(b.with(|db| Ok(db.schema()))?[0]["statistics"].is_null());
    b.execute("ANALYZE")?;
    assert_eq!(
        b.with(|db| Ok(db.schema()))?[0]["statistics"]["columns"][1]["max"],
        12
    );
    Ok(())
}

#[test]
fn recover_only_committed_statistics_after_exit() -> Result<()> {
    const CHILD: &str = "FERRODB_STATS_EXIT";
    if let Some(path) = std::env::var_os(CHILD) {
        let mut db = Database::open(path, 2, 8)?;
        db.execute_batch(
            "CREATE TABLE t(id INT PRIMARY KEY, v INT);INSERT INTO t VALUES(1,5),(2,7);
           CHECKPOINT; ANALYZE; BEGIN; DELETE FROM t; ANALYZE",
        )?;
        std::process::exit(71);
    }
    let dir = tempdir()?;
    let path = dir.path().join("crash.db");
    let status = Command::new(std::env::current_exe()?)
        .args(["--exact", "recover_only_committed_statistics_after_exit"])
        .env(CHILD, &path)
        .status()?;
    assert_eq!(status.code(), Some(71));
    for _ in 0..2 {
        let db = Database::open(&path, 3, 8)?;
        assert_eq!(db.schema()[0]["statistics"]["columns"][1]["max"], 7);
        assert_eq!(db.schema()[0]["statistics"]["rows"], 2);
    }
    Ok(())
}

#[test]
fn constrained_fct5_catalog_upgrades_on_commit() -> Result<()> {
    use ferrodb::btree::{key, BPlusTree, SecondaryTree};
    use ferrodb::sql::Scalar;
    use ferrodb::storage::BufferPool;
    //Recorded from v0.6.0 with CREATE TABLE t(id INT PRIMARY KEY,x TEXT UNIQUE).
    let cat=b"\xffFCT5\x01\x01t\x01t\x02\x02id\x00\x01\x01\x01x\x02\x00\x00\x00\x06\x01\x01\x01\x0c__unique_t_1\x01\x01\x02\x00\x00\x00\x01\x0c__unique_t_1\x01\x02";
    let mut row = b"\xffR4".to_vec();
    row.extend(2u64.to_le_bytes());
    row.extend(0u64.to_le_bytes());
    row.extend(b"\x02\x00\x02\x02\x01A");
    let dir = tempdir()?;
    let path = dir.path().join("v06.db");
    {
        let mut pool = BufferPool::open(&path, 3)?;
        pool.begin()?;
        let mut t = BPlusTree::create(&mut pool, 6)?;
        t.insert(&mut pool, 1, row)?;
        let mut idx = SecondaryTree::create(&mut pool, 6)?;
        idx.insert(
            &mut pool,
            key::encode(&[Scalar::Text("A".into()), Scalar::Int(1)]),
        )?;
        pool.save_catalog(cat)?;
        pool.commit()?;
    }
    let mut db = Database::open(&path, 2, 8)?;
    db.execute_batch("BEGIN; ANALYZE; ROLLBACK")?;
    assert_eq!(db.pool.load_catalog()?, cat);
    db.execute("ANALYZE")?;
    assert!(db.pool.load_catalog()?.starts_with(b"\xffFCT7"));
    drop(db);
    let mut db = Database::open(&path, 2, 8)?;
    assert_eq!(db.schema()[0]["statistics"]["columns"][1]["min"], "A");
    assert!(db.execute("INSERT INTO t VALUES(2,'A')").is_err());
    assert_eq!(db.execute("SELECT id FROM t WHERE x='A'")?.rows[0][0], 1);
    Ok(())
}
