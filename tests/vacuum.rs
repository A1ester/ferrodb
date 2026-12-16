use anyhow::Result;
use ferrodb::{
    sql::{Database, Engine},
    storage::{PageId, PAGE_SIZE},
};
use serde_json::json;
use std::{
    path::Path,
    sync::{Arc, Mutex},
};

fn load(path: &Path, order: usize) -> Result<Database> {
    let mut db = Database::open(path, 3, order)?;
    db.execute_batch("CREATE TABLE t(k INT PRIMARY KEY, s TEXT, n INT);CREATE INDEX ix ON t(n,s)")?;
    let rows = (0..300)
        .map(|i| {
            format!(
                "({i},'{}',{})",
                "ab".repeat(if i % 23 == 0 { 2500 } else { 12 }),
                i % 8
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    db.execute(&format!("INSERT INTO t VALUES {rows}"))?;
    db.execute_batch("CHECKPOINT;DELETE FROM t WHERE k>=60 AND k<290;CHECKPOINT")?;
    Ok(db)
}

#[test]
fn vacuum_shrinks_and_rebuilds_both_trees_and_overflow() -> Result<()> {
    for order in [4, 5, 8, 128] {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("compact.db");
        let mut db = load(&path, order)?;
        let before = path.metadata()?.len();
        let rows = db.execute("SELECT * FROM t ORDER BY k")?.rows;
        let matches = db.execute("SELECT * FROM t WHERE n=7 ORDER BY k")?.rows;
        let identity = db.pool.header().db_uuid;
        let report = db.execute("VACUUM")?;
        let after = path.metadata()?.len();
        assert!(after < before);
        assert_eq!(report.rows[0][0], before);
        assert_eq!(report.rows[0][1], after);
        assert_eq!(db.pool.header().free, PageId(0));
        assert_eq!(db.pool.header().db_uuid, identity);
        assert_eq!(after, db.pool.header().pages as u64 * PAGE_SIZE as u64);
        db.inspect("t")?;
        db.inspect_index("t", "ix")?;
        drop(db);
        let mut db = Database::open(&path, 1, 6)?;
        assert_eq!(db.execute("SELECT * FROM t ORDER BY k")?.rows, rows);
        assert_eq!(
            db.execute("SELECT * FROM t WHERE n=7 ORDER BY k")?.rows,
            matches
        );
        db.execute_batch("VACUUM;UPDATE t SET k=777 WHERE k=0; DELETE FROM t WHERE k<20;INSERT INTO t VALUES(0,NULL,7)")?;
        db.inspect_index("t", "ix")?;
        db.execute_batch("DELETE FROM t; VACUUM; INSERT INTO t VALUES(1,'value',4)")?;
        assert_eq!(db.execute("SELECT k FROM t")?.rows, vec![vec![json!(1)]]);
    }
    Ok(())
}

#[test]
fn online_compaction_preserves_reader_and_blocks_stale_writer() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("online.db");
    let engine = Engine::new(Arc::new(Mutex::new(load(&path, 6)?)));
    let mut reader = engine.session()?;
    let mut writer = engine.session()?;
    let mut maintenance = engine.session()?;
    reader.execute("BEGIN")?;
    let old = reader.execute("SELECT * FROM t WHERE n=7 ORDER BY k")?.rows;
    writer.execute_batch("BEGIN;DELETE FROM t WHERE n=7")?;
    let before = path.metadata()?.len();
    maintenance.execute("VACUUM")?;
    assert!(path.metadata()?.len() < before);
    assert!(writer.execute("COMMIT").is_err());
    maintenance.execute("DELETE FROM t WHERE n=7")?;
    assert_eq!(
        reader.execute("SELECT * FROM t WHERE n=7 ORDER BY k")?.rows,
        old
    );
    reader.execute("COMMIT")?;
    assert!(reader.execute("SELECT * FROM t WHERE n=7")?.rows.is_empty());
    assert!(reader.execute_batch("BEGIN;DELETE FROM t;VACUUM").is_err());
    assert!(!reader.in_transaction());
    assert!(!reader.execute("SELECT * FROM t")?.rows.is_empty());
    Ok(())
}

#[test]
fn empty_database_and_dot_command() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = Database::open(dir.path().join("empty.db"), 1, 4)?;
    let mut out = vec![];
    ferrodb::cli::run_with_io(&mut db, &b".vacuum\n"[..], &mut out, false)?;
    assert!(String::from_utf8(out)?.contains("pages_reclaimed"));
    db.execute_batch("CREATE TABLE a(k INT PRIMARY KEY);VACUUM;DROP TABLE a;VACUUM")?;
    assert_eq!(db.pool.header().free, PageId(0));
    Ok(())
}
