use anyhow::Result;
use ferrodb::sql::Database;
use serde_json::{json, to_value};
use std::{path::Path, process::Command};
use tempfile::tempdir;

fn setup(path: &Path, rows: usize, order: usize) -> Result<Database> {
    let mut db = Database::open(path, 5, order)?;
    db.execute("CREATE TABLE t(k INT PRIMARY KEY, tag TEXT, price FLOAT, n INT NOT NULL)")?;
    for start in (0..rows).step_by(500) {
        let batch = (start..rows.min(start + 500))
            .map(|i| {
                let tag = ["NULL", "'blue'", "'blue'", "'red'", "'a''b'"][i % 5];
                let price = if i % 13 == 0 {
                    "NULL".into()
                } else {
                    format!("{}", (i % 41) as f64 - 19.5)
                };
                format!("({i},{tag},{price},{})", i % 7)
            })
            .collect::<Vec<_>>()
            .join(",");
        db.execute(&format!("INSERT INTO t VALUES {batch}"))?;
    }
    Ok(db)
}

const INDEXES: &str = "CREATE INDEX ix_tag_price ON t(tag,price); CREATE INDEX ix_n ON t(n)";

//The disjunction prevents bound extraction without changing SQL truth.
fn compare(db: &mut Database, filter: &str, tail: &str) -> Result<usize> {
    let indexed = db.execute(&format!("SELECT * FROM t WHERE {filter} {tail}"))?;
    let reference = db.execute(&format!("SELECT * FROM t WHERE ({filter}) OR 0=1 {tail}"))?;
    assert_eq!(indexed.plan, "SECONDARY_INDEX_SCAN", "{filter}");
    assert_eq!(reference.plan, "SEQ_SCAN");
    assert_eq!(indexed.rows, reference.rows, "{filter} {tail}");
    Ok(indexed.scanned_rows)
}

#[test]
fn build_over_5500_rows_and_seek_duplicate_prefixes() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("data.db");
    let mut db = setup(&path, 5500, 64)?;
    let results = db.execute_batch(INDEXES)?;
    assert!(results.iter().all(|r| r.scanned_rows == 5500));
    assert_eq!(compare(&mut db, "tag='blue'", "ORDER BY k")?, 2200);
    assert_eq!(compare(&mut db, "tag IS NULL", "ORDER BY k")?, 1100);
    assert_eq!(compare(&mut db, "n=5", "ORDER BY k LIMIT 10")?, 10);
    for predicate in [
        "tag='a''b' AND price < 0",
        "tag='blue' AND price IS NULL",
        "tag='blue' AND price IS NOT NULL",
        "tag IS NULL AND price>=-18.5 AND price<4.5",
        "tag='red' AND price>-1.5 AND price<=5.5",
        "tag='red' AND price > 0 AND price < 0",
        "tag='blue' AND price=7.5",
        "tag='blue' AND NOT (n=4 OR price<=0)",
    ] {
        compare(&mut db, predicate, "ORDER BY k")?;
    }
    let limited = db.execute("SELECT k FROM t WHERE tag='blue' ORDER BY k LIMIT 9")?;
    assert_eq!(limited.plan, "SEQ_SCAN");
    assert_eq!(
        json!(limited.rows),
        json!([[1], [2], [6], [7], [11], [12], [16], [17], [21]])
    );
    compare(&mut db, "tag='blue'", "ORDER BY k LIMIT 300")?;
    compare(
        &mut db,
        "tag='blue' AND price>0",
        "ORDER BY k DESC LIMIT 11",
    )?;
    assert_eq!(
        db.execute("SELECT * FROM t WHERE price=10.5")?.plan,
        "SEQ_SCAN"
    );
    assert_eq!(
        db.execute("SELECT * FROM t WHERE tag='blue' AND k=2")?.plan,
        "INDEX_SCAN"
    );
    let dry = db.execute("EXPLAIN SELECT k FROM t WHERE n=5")?;
    assert_eq!(dry.scanned_rows, 0);
    assert!(dry.visited_pages.is_empty());
    assert_eq!(dry.plan, "SECONDARY_INDEX_SCAN");
    let actual = db.execute("EXPLAIN ANALYZE SELECT k FROM t WHERE n=5 LIMIT 4")?;
    assert_eq!(actual.scanned_rows, 4);
    let scan = &actual.operator.as_ref().unwrap().children[0].children[0].children[0];
    assert_eq!(scan.name, "SECONDARY_INDEX_SCAN");
    assert_eq!(scan.actual_rows, Some(4));
    assert!(scan.details.as_deref().unwrap().contains("ix_n"));
    let stats = to_value(db.pool.stats())?;
    let topology = db.inspect_index("T", "IX_TAG_PRICE")?;
    assert!(topology["levels"].as_array().unwrap().len() >= 3);
    assert_eq!(stats, to_value(db.pool.stats())?);
    drop(db);
    let mut db = Database::open(&path, 3, 4)?;
    assert_eq!(
        db.schema()[0]["indexes"][0]["columns"],
        json!(["tag", "price"])
    );
    assert_eq!(compare(&mut db, "tag='blue'", "ORDER BY k")?, 2200);
    Ok(())
}

#[test]
fn maintenance_rollback_recovery_and_drop_cascade() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("updates.db");
    let mut db = setup(&path, 240, 5)?;
    db.execute_batch(INDEXES)?;
    db.execute_batch("BEGIN; INSERT INTO t VALUES(-1,'x',3,8); UPDATE t SET tag='blue',price=4.5,k=900 WHERE n=8; UPDATE t SET n=20 WHERE tag='red'; DELETE FROM t WHERE tag IS NULL; COMMIT")?;
    assert!(compare(&mut db, "tag='blue' AND price=4.5", "ORDER BY k")? > 0);
    assert_eq!(compare(&mut db, "n=8", "ORDER BY k")?, 1);
    assert_eq!(compare(&mut db, "n=20", "ORDER BY k")?, 48);
    assert_eq!(compare(&mut db, "tag IS NULL", "ORDER BY k")?, 0);
    let before = db.schema();
    let tree = db.inspect_index("t", "ix_tag_price")?;
    db.execute_batch("BEGIN; UPDATE t SET price=NULL,tag='x'; DELETE FROM t WHERE n=20; DROP INDEX ix_n; CREATE INDEX tmp ON t(price); DROP TABLE t; ROLLBACK")?;
    assert_eq!(db.schema(), before);
    assert_eq!(db.inspect_index("t", "ix_tag_price")?, tree);
    for sql in [
        "CREATE INDEX IX_N ON t(price)",
        "CREATE INDEX bad ON t(n,N)",
        "CREATE INDEX bad ON t(missing)",
        "DROP INDEX missing",
        "UPDATE t SET k=2 WHERE k=1",
        "UPDATE t SET k=NULL WHERE k=2",
        "INSERT INTO t VALUES(10000,'x',0,99),(2,NULL,0,99)",
        "UPDATE t SET n=NULL WHERE n=20",
    ] {
        assert!(db.execute(sql).is_err(), "{sql}");
        assert_eq!(db.schema(), before);
        assert_eq!(db.inspect_index("t", "ix_tag_price")?, tree);
    }
    compare(&mut db, "n=20", "ORDER BY k")?;
    compare(&mut db, "tag='blue'", "ORDER BY k")?;
    db.execute("DROP INDEX IX_N")?;
    assert_eq!(db.execute("SELECT * FROM t WHERE n=20")?.plan, "SEQ_SCAN");
    db.execute("DROP TABLE t")?;
    db.execute("CHECKPOINT")?;
    let size = path.metadata()?.len();
    db.execute_batch("CREATE TABLE t(k INT PRIMARY KEY,tag TEXT,price FLOAT,n INT NOT NULL); CREATE INDEX ix_tag_price ON t(tag,price); INSERT INTO t VALUES(7,NULL,NULL,0);CHECKPOINT")?;
    assert_eq!(path.metadata()?.len(), size);
    Ok(())
}

#[test]
fn abrupt_exit_preserves_only_committed_index_roots() -> Result<()> {
    const CHILD: &str = "FERRODB_SECONDARY_CRASH_PATH";
    if let Some(path) = std::env::var_os(CHILD) {
        let mut db = setup(Path::new(&path), 100, 6)?;
        db.checkpoint()?;
        db.execute_batch(&format!("BEGIN;{INDEXES};UPDATE t SET k=-9,tag='x',n=91 WHERE k=1;DELETE FROM t WHERE n=5;COMMIT;BEGIN;DROP INDEX ix_n;UPDATE t SET tag=NULL;INSERT INTO t VALUES(123,'x',1,91)"))?;
        assert!(db.in_transaction());
        std::process::exit(73);
    }
    let dir = tempdir()?;
    let path = dir.path().join("crash.db");
    let status = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "abrupt_exit_preserves_only_committed_index_roots",
        ])
        .env(CHILD, &path)
        .status()?;
    assert_eq!(status.code(), Some(73));
    assert!(path.with_extension("db.wal").metadata()?.len() > 0);
    for _ in 0..2 {
        let mut db = Database::open(&path, 2, 4)?;
        assert_eq!(compare(&mut db, "n=91", "ORDER BY k")?, 1);
        assert_eq!(compare(&mut db, "tag='x'", "ORDER BY k")?, 1);
        assert_eq!(compare(&mut db, "n=5", "ORDER BY k")?, 0);
        assert_eq!(
            db.execute("SELECT k FROM t WHERE tag='x'")?.rows,
            vec![vec![json!(-9)]]
        );
        db.inspect_index("t", "ix_tag_price")?;
        db.inspect_index("t", "ix_n")?;
    }
    Ok(())
}

#[test]
fn binary_text_extreme_ids_and_nullable_sorts() -> Result<()> {
    let dir = tempdir()?;
    let mut db = setup(&dir.path().join("bounds.db"), 45, 6)?;
    db.execute("INSERT INTO t VALUES (-9223372036854775808,'x',-0.0,0),(9223372036854775807,'x\0',0,0),(-3,'x\0y',NULL,0)")?;
    db.execute_batch(INDEXES)?;
    for filter in [
        "tag='x' AND price=0",
        "tag='x\0'",
        "tag>'x' AND tag<='x\0y'",
    ] {
        compare(&mut db, filter, "ORDER BY k")?;
    }
    let asc = db.execute("SELECT price FROM t ORDER BY price ASC LIMIT 1")?;
    let desc = db.execute("SELECT price FROM t ORDER BY price DESC")?;
    assert!(asc.rows[0][0].is_null() && desc.rows.last().unwrap()[0].is_null());
    Ok(())
}

#[test]
fn v020_payloads_survive_catalog_upgrade_and_reopen() -> Result<()> {
    use ferrodb::{btree::BPlusTree, storage::BufferPool};
    //Bincode payloads captured from v0.2.0, order 6, root page 1.
    //CREATE TABLE old(k INT PRIMARY KEY,v TEXT,amount FLOAT)
    let catalog =
        b"\x01\x03old\x03old\x03\x01k\x00\x01\x01v\x02\x00\x06amount\x01\x00\x00\x06\x01\x02";
    let dir = tempdir()?;
    let path = dir.path().join("legacy.db");
    {
        let mut pool = BufferPool::open(&path, 2)?;
        pool.begin()?;
        let mut tree = BPlusTree::create(&mut pool, 6)?;
        assert_eq!(tree.root.0, 1);
        tree.insert(
            &mut pool,
            -1,
            b"\x03\x00\x01\x02\x06legacy\x01\0\0\0\0\0\x20\x45\x40".to_vec(),
        )?;
        tree.insert(
            &mut pool,
            2,
            b"\x03\x00\x04\x02\x05other\x01\0\0\0\0\0\0\x16\xc0".to_vec(),
        )?;
        pool.save_catalog(catalog)?;
        pool.commit()?;
    }
    let mut db = Database::open(&path, 2, 4)?;
    assert_eq!(db.pool.load_catalog()?, catalog);
    db.execute_batch("BEGIN; CREATE INDEX by_v ON old(v); ROLLBACK")?;
    assert_eq!(db.pool.load_catalog()?, catalog);
    db.execute_batch(
        "BEGIN; CREATE INDEX by_v ON old(v); INSERT INTO old VALUES(4,NULL,NULL); COMMIT",
    )?;
    drop(db);
    let mut db = Database::open(&path, 3, 32)?;
    assert_eq!(
        json!(db.execute("SELECT * FROM old ORDER BY k")?.rows),
        json!([[-1, "legacy", 42.25], [2, "other", -5.5], [4, null, null]])
    );
    assert_eq!(
        db.execute("SELECT * FROM old WHERE v IS NULL")?.plan,
        "SECONDARY_INDEX_SCAN"
    );
    assert_eq!(db.schema()[0]["order"], 6);
    Ok(())
}
