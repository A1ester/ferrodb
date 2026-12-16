use anyhow::Result;
use ferrodb::sql::Database;
use serde_json::json;
use tempfile::tempdir;

fn dataset(db: &mut Database) -> Result<()> {
    db.execute_batch("CREATE TABLE a(id INT PRIMARY KEY,k INT,s TEXT,n FLOAT);CREATE TABLE b(id INT PRIMARY KEY,k INT)")?;
    let rows = (0..137)
        .map(|id| {
            let k = if id % 7 == 0 {
                "NULL".into()
            } else {
                format!("{}", id % 17)
            };
            let text = "x".repeat((id * 173) % 500);
            format!("({id},{k},'{text}',{})", (id % 19) as f64 - 7.5)
        })
        .collect::<Vec<_>>()
        .join(",");
    db.execute(&format!("INSERT INTO a VALUES {rows}"))?;
    let rows = (0..37)
        .map(|id| format!("({id},{})", id % 11))
        .collect::<Vec<_>>()
        .join(",");
    db.execute(&format!("INSERT INTO b VALUES {rows}"))?;
    Ok(())
}

fn compare(db: &mut Database, sql: &str, budget: usize) -> Result<()> {
    db.set_work_mem(32 * 1024 * 1024)?;
    let expected = db.execute(sql)?;
    assert_eq!(expected.spill_bytes, 0, "{sql}");
    db.set_work_mem(budget)?;
    let actual = db.execute(sql)?;
    assert!(actual.spill_files > 0 && actual.spill_bytes > 0, "{sql}");
    assert_eq!(actual.columns, expected.columns);
    assert_eq!(actual.rows, expected.rows, "{sql}");
    Ok(())
}

#[test]
fn multi_pass_external_sort_is_stable_and_top_n_does_not_drop_ties() -> Result<()> {
    let dir = tempdir()?;
    let mut db = Database::open(dir.path().join("sort.db"), 3, 8)?;
    dataset(&mut db)?;
    assert!(db.set_work_mem(0).is_err());
    for sql in [
        "SELECT id FROM a ORDER BY k DESC",
        "SELECT id FROM a ORDER BY n ASC LIMIT 57",
        "SELECT id FROM a ORDER BY k,n DESC,id",
        "SELECT id FROM a ORDER BY s DESC LIMIT 11",
    ] {
        for cap in [1, 3700, 9000] {
            compare(&mut db, sql, cap)?;
        }
    }
    db.set_work_mem(16000)?;
    let in_memory = db.execute("SELECT id FROM a ORDER BY s DESC LIMIT 11")?;
    assert_eq!(in_memory.rows.len(), 11);
    assert_eq!(in_memory.spill_files, 0);
    db.set_work_mem(1)?;
    let dry = db.execute("EXPLAIN SELECT * FROM a ORDER BY s")?;
    assert_eq!(
        (dry.spill_bytes, dry.spill_files, dry.scanned_rows),
        (0, 0, 0)
    );
    let analyzed = db.execute("EXPLAIN ANALYZE SELECT id FROM a ORDER BY k LIMIT 13")?;
    assert!(analyzed.spill_bytes > 0);
    assert_eq!(analyzed.operator.unwrap().actual_rows, Some(13));
    Ok(())
}

#[test]
fn hash_partitions_and_empty_inputs_match_memory_execution() -> Result<()> {
    let dir = tempdir()?;
    let mut db = Database::open(dir.path().join("partitions.db"), 2, 6)?;
    dataset(&mut db)?;
    for sql in [
        "SELECT a.id,b.id FROM a LEFT JOIN b ON a.k=b.k AND b.id<a.id ORDER BY a.id,b.id",
        "SELECT b.id,a.id FROM b JOIN a ON a.k=b.k ORDER BY b.id,a.id",
        "SELECT k,COUNT(*),COUNT(k),SUM(n),AVG(n),MIN(s),MAX(s) FROM a GROUP BY k ORDER BY k",
        "SELECT a.k,b.k,COUNT(*),SUM(a.id) FROM a LEFT JOIN b ON a.k=b.k GROUP BY a.k,b.k HAVING COUNT(*)>=2 ORDER BY a.k,b.k",
        "SELECT a.id,b.id FROM a LEFT JOIN b ON a.id<b.id WHERE a.id>120 ORDER BY a.id",
    ]{compare(&mut db,sql,4096)?;}
    db.execute("DELETE FROM b")?;
    compare(
        &mut db,
        "SELECT a.id,b.id FROM a LEFT JOIN b ON a.k=b.k ORDER BY a.id",
        1024,
    )?;
    assert_eq!(
        json!(db.execute("SELECT COUNT(*),SUM(id) FROM b")?.rows),
        json!([[0, null]])
    );
    Ok(())
}

#[test]
fn hot_key_crosses_many_blocks_with_null_extension_and_long_payloads() -> Result<()> {
    let dir = tempdir()?;
    let mut db = Database::open(dir.path().join("skew.db"), 2, 6)?;
    dataset(&mut db)?;
    db.execute_batch("UPDATE a SET k=1; UPDATE b SET k=1")?;
    db.execute(&format!(
        "UPDATE a SET s='{}' WHERE id=1",
        "Z".repeat(27_000)
    ))?;
    compare(
        &mut db,
        "SELECT a.id,b.id FROM a LEFT JOIN b ON a.k=b.k AND a.id=b.id ORDER BY a.id,b.id",
        512,
    )?;
    db.set_work_mem(16 * 1024)?;
    let stats =
        db.execute("SELECT a.k,COUNT(*),SUM(b.id) FROM a JOIN b ON a.k=b.k GROUP BY a.k")?;
    assert_eq!(json!(stats.rows), json!([[1, 137 * 37, 137 * 666]]));
    assert!(stats.spill_bytes > 0);
    Ok(())
}

#[test]
fn spill_error_aborts_private_changes_and_reopen_is_clean() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("overflow.db");
    let mut db = Database::open(&path, 1, 4)?;
    db.execute_batch(
        "CREATE TABLE t(k INT PRIMARY KEY,n INT);INSERT INTO t VALUES(1,9223372036854775807),(2,1)",
    )?;
    db.set_work_mem(1)?;
    db.execute_batch("BEGIN; INSERT INTO t VALUES (3,30)")?;
    let err = db.execute("SELECT SUM(n) FROM t").unwrap_err();
    assert!(err.to_string().contains("overflow"));
    assert!(!db.in_transaction());
    assert_eq!(
        json!(db.execute("SELECT k FROM t ORDER BY n")?.rows),
        json!([[2], [1]])
    );
    drop(db);
    let mut reopened = Database::open(path, 1, 4)?;
    assert_eq!(
        json!(reopened.execute("SELECT COUNT(*) FROM t")?.rows),
        json!([[2]])
    );
    Ok(())
}

#[test]
fn process_exit_after_private_spilled_query_keeps_only_committed_rows() -> Result<()> {
    const CHILD: &str = "FERRODB_SPILL_CHILD";
    if let Some(path) = std::env::var_os(CHILD) {
        let mut db = Database::open(path, 1, 4)?;
        db.set_work_mem(1)?;
        db.execute_batch("CREATE TABLE t(id INT PRIMARY KEY,k INT);INSERT INTO t VALUES (1,7),(2,NULL),(3,7);BEGIN;INSERT INTO t VALUES (4,8)")?;
        let q = db.execute("SELECT k,COUNT(*) FROM t GROUP BY k ORDER BY k")?;
        assert!(q.spill_bytes > 0);
        assert_eq!(json!(q.rows), json!([[null, 1], [7, 2], [8, 1]]));
        std::process::exit(76);
    }
    let dir = tempdir()?;
    let path = dir.path().join("replay.db");
    let status = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "process_exit_after_private_spilled_query_keeps_only_committed_rows",
        ])
        .env(CHILD, &path)
        .status()?;
    assert_eq!(status.code(), Some(76));
    let mut db = Database::open(path, 2, 4)?;
    db.set_work_mem(1)?;
    let q = db.execute("SELECT k,COUNT(*) FROM t GROUP BY k ORDER BY k")?;
    assert!(q.spill_bytes > 0);
    assert_eq!(json!(q.rows), json!([[null, 1], [7, 2]]));
    Ok(())
}
