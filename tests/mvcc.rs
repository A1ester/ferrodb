//! Deterministic interleavings with page splits, concurrent commits and process exit.
use anyhow::{ensure, Result};
use ferrodb::sql::{Database, Engine, Session};
use serde_json::{json, Value};
use std::{
    path::Path,
    process::Command,
    sync::{Arc, Barrier, Mutex},
    thread,
};
use tempfile::tempdir;

fn open(path: &Path) -> Result<Engine> {
    let db = Database::open(path, 3, 5)?;
    Ok(Engine::new(Arc::new(Mutex::new(db))))
}

fn fixture(path: &Path) -> Result<Engine> {
    let engine = open(path)?;
    let rows = (0..64)
        .map(|i| format!("({i},{},{i})", i % 8))
        .collect::<Vec<_>>()
        .join(",");
    engine.session()?.execute_batch(&format!(
        "BEGIN; CREATE TABLE t(id INT PRIMARY KEY, g INT, val INT NOT NULL);
         INSERT INTO t VALUES {rows}; CREATE INDEX ix ON t(g,val); COMMIT; CHECKPOINT"
    ))?;
    Ok(engine)
}

fn rows(s: &mut Session, sql: &str) -> Result<Value> {
    Ok(json!(s.execute(sql)?.rows))
}

fn bucket(s: &mut Session) -> Result<Value> {
    let r = s.execute("SELECT id,val FROM t WHERE g=0 AND val<30 ORDER BY id")?;
    assert_eq!(r.plan, "SECONDARY_INDEX_SCAN");
    Ok(json!(r.rows))
}

#[test]
fn read_view_covers_primary_secondary_and_catalog_through_checkpoint() -> Result<()> {
    let dir = tempdir()?;
    let db = fixture(&dir.path().join("views.db"))?;
    let (mut writer, mut reader, mut fresh) = (db.session()?, db.session()?, db.session()?);
    writer.execute_batch(
        "BEGIN; UPDATE t SET id=80,g=2 WHERE id=0; DELETE FROM t WHERE id=8;
         INSERT INTO t VALUES (81,0,9); UPDATE t SET val=999 WHERE id=16",
    )?;
    reader.execute("BEGIN")?;
    let before = json!([[0, 0], [8, 8], [16, 16], [24, 24]]);
    let after = json!([[24, 24], [81, 9]]);
    assert_eq!(bucket(&mut writer)?, after);
    assert_eq!(bucket(&mut reader)?, before);
    assert_eq!(bucket(&mut fresh)?, before);
    assert_ne!(writer.tx_id(), reader.tx_id());
    assert_eq!(db.status()["active"].as_array().unwrap().len(), 2);
    let snapshot = reader.snapshot().unwrap();
    writer.execute("COMMIT")?;
    assert_eq!(bucket(&mut fresh)?, after);
    fresh.execute("CHECKPOINT")?;
    assert_eq!(bucket(&mut reader)?, before);
    assert_eq!(
        rows(&mut reader, "SELECT val FROM t WHERE id=16")?,
        json!([[16]])
    );
    assert_eq!(
        rows(&mut fresh, "SELECT val FROM t WHERE id=16")?,
        json!([[999]])
    );
    assert_eq!(db.status()["oldest"], snapshot);
    assert!(db.status()["retained_versions"].as_u64().unwrap() > 0);
    reader.execute("COMMIT")?;
    assert_eq!(bucket(&mut reader)?, after);
    assert!(reader.snapshot().is_none() && reader.tx_id().is_none());
    assert_eq!(db.status()["retained_versions"], 0);
    Ok(())
}

#[test]
fn staggered_readers_pin_distinct_watermarks_and_release_on_drop() -> Result<()> {
    let dir = tempdir()?;
    let db = fixture(&dir.path().join("watermark.db"))?;
    let (mut early, mut middle, mut writer) = (db.session()?, db.session()?, db.session()?);
    early.execute("BEGIN")?;
    let first = early.snapshot().unwrap();
    writer.execute("UPDATE t SET val=7 WHERE id=0")?;
    middle.execute("BEGIN")?;
    let second = middle.snapshot().unwrap();
    assert!(second > first);
    for n in 10..20 {
        writer.execute(&format!("UPDATE t SET val={n} WHERE id=0"))?;
    }
    //Both read views were pinned at BEGIN, before their first SELECT.
    let query = "SELECT val FROM t WHERE id=0";
    assert_eq!(rows(&mut early, query)?, json!([[0]]));
    assert_eq!(rows(&mut middle, query)?, json!([[7]]));
    assert_eq!(rows(&mut writer, query)?, json!([[19]]));
    assert_eq!(db.status()["oldest"], first);
    drop(early);
    assert_eq!(db.status()["oldest"], second);
    assert_eq!(rows(&mut middle, query)?, json!([[7]]));
    middle.execute("ROLLBACK")?;
    let status = db.status();
    assert_eq!(status["active"], json!([]));
    assert_eq!(status["retained_versions"], 0);
    Ok(())
}

//Move already prepared writers to two threads. No timing or scheduler
//assumptions enter the checks: both snapshots precede either commit.
fn race(sessions: [Session; 2]) -> Vec<(bool, bool)> {
    let start = Arc::new(Barrier::new(2));
    let jobs = sessions.map(|mut session| {
        let start = start.clone();
        thread::spawn(move || {
            start.wait();
            let committed = session.execute("COMMIT").is_ok();
            (committed, session.in_transaction())
        })
    });
    jobs.into_iter().map(|h| h.join().unwrap()).collect()
}

#[test]
fn simultaneous_commits_choose_one_winner_and_discard_all_loser_changes() -> Result<()> {
    let dir = tempdir()?;
    let db = fixture(&dir.path().join("race.db"))?;
    let (mut a, mut b) = (db.session()?, db.session()?);
    a.execute_batch("BEGIN; UPDATE t SET val=111 WHERE id=1; UPDATE t SET val=112 WHERE id=2")?;
    b.execute_batch("BEGIN; UPDATE t SET val=221 WHERE id=1; UPDATE t SET val=223 WHERE id=3")?;
    let commits = race([a, b]);
    assert_eq!(commits.iter().filter(|r| r.0).count(), 1);
    assert!(commits.iter().all(|r| !r.1));
    let expected = if commits[0].0 {
        json!([[111], [112], [3]])
    } else {
        json!([[221], [2], [223]])
    };
    assert_eq!(
        rows(
            &mut db.session()?,
            "SELECT val FROM t WHERE id>=1 AND id<=3"
        )?,
        expected
    );
    assert_eq!(db.status()["conflicts"], 1);
    assert_eq!(db.status()["active"], json!([]));
    Ok(())
}

#[test]
fn disjoint_writers_merge_even_when_sharing_a_leaf() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("disjoint.db");
    let db = fixture(&path)?;
    let (mut a, mut b) = (db.session()?, db.session()?);
    a.execute_batch("BEGIN; UPDATE t SET val=220,g=6 WHERE id=0")?;
    b.execute_batch("BEGIN; UPDATE t SET val=221,g=6 WHERE id=1")?;
    assert_eq!(race([a, b]), [(true, false), (true, false)]);
    assert_eq!(db.status()["conflicts"], 0);
    drop(db);
    let db = open(&path)?;
    assert_eq!(
        rows(
            &mut db.session()?,
            "SELECT id,val FROM t WHERE g=6 AND val>100 ORDER BY id"
        )?,
        json!([[0, 220], [1, 221]])
    );
    Ok(())
}

#[test]
fn concurrent_phantoms_do_not_retarget_a_snapshot_update() -> Result<()> {
    let dir = tempdir()?;
    let db = fixture(&dir.path().join("predicate.db"))?;
    let (mut a, mut b) = (db.session()?, db.session()?);
    a.execute("BEGIN")?;
    assert_eq!(a.execute("UPDATE t SET val=303 WHERE g=1")?.affected, 8);
    b.execute("INSERT INTO t VALUES (101,1,44)")?;
    assert_eq!(
        rows(&mut a, "SELECT COUNT(*) FROM t WHERE g=1")?,
        json!([[8]])
    );
    a.execute("COMMIT")?;
    assert_eq!(
        rows(
            &mut a,
            "SELECT val,COUNT(*) FROM t WHERE g=1 GROUP BY val ORDER BY val"
        )?,
        json!([[44, 1], [303, 8]])
    );
    Ok(())
}

#[test]
fn deletes_key_moves_and_aba_reinserts_conflict_on_row_identity() -> Result<()> {
    let dir = tempdir()?;
    let db = fixture(&dir.path().join("collisions.db"))?;
    let (mut a, mut b) = (db.session()?, db.session()?);
    for (first, second) in [
        ("DELETE FROM t WHERE id=1", "UPDATE t SET val=22 WHERE id=1"),
        (
            "INSERT INTO t VALUES (101,2,4)",
            "INSERT INTO t VALUES (101,7,1)",
        ),
        (
            "UPDATE t SET id=102 WHERE id=2",
            "INSERT INTO t VALUES (102,7,2)",
        ),
        (
            "DELETE FROM t WHERE id=3; INSERT INTO t VALUES (3,3,3)",
            "DELETE FROM t WHERE id=3",
        ),
    ] {
        a.execute_batch(&format!("BEGIN;{first}"))?;
        b.execute_batch(&format!("BEGIN;{second}"))?;
        a.execute("COMMIT")?;
        assert!(b.execute("COMMIT").is_err(), "{first} vs {second}");
        assert!(!b.in_transaction());
    }
    assert_eq!(
        rows(
            &mut b,
            "SELECT id,g,val FROM t WHERE id=1 OR id=2 OR id=3 OR id>100 ORDER BY id"
        )?,
        json!([[3, 3, 3], [101, 2, 4], [102, 2, 2]])
    );
    assert_eq!(db.status()["conflicts"], 4);
    Ok(())
}

#[test]
fn rollback_disconnect_and_invalid_statements_release_private_pages() -> Result<()> {
    let dir = tempdir()?;
    let db = fixture(&dir.path().join("abort.db"))?;
    for end in [
        "ROLLBACK",
        "disconnect",
        "UPDATE t SET val=NULL WHERE id=8",
        "SELECT (",
    ] {
        let mut session = db.session()?;
        session.execute_batch("BEGIN; DELETE FROM t WHERE g=0; INSERT INTO t VALUES (200,0,0)")?;
        if end != "disconnect" {
            assert_eq!(session.execute(end).is_ok(), end == "ROLLBACK");
            assert!(!session.in_transaction());
        }
        drop(session);
        assert_eq!(db.status()["active"], json!([]));
        assert_eq!(db.status()["retained_versions"], 0);
        assert_eq!(
            bucket(&mut db.session()?)?,
            json!([[0, 0], [8, 8], [16, 16], [24, 24]])
        );
    }
    Ok(())
}

#[test]
fn concurrent_schema_change_cannot_publish_a_stale_catalog() -> Result<()> {
    let dir = tempdir()?;
    let db = fixture(&dir.path().join("schema.db"))?;
    let (mut stale, mut ddl) = (db.session()?, db.session()?);
    stale.execute_batch("BEGIN; UPDATE t SET g=0 WHERE id=1")?;
    ddl.execute("DROP INDEX ix")?;
    assert_eq!(
        bucket(&mut stale)?,
        json!([[0, 0], [1, 1], [8, 8], [16, 16], [24, 24]])
    );
    assert!(stale.execute("COMMIT").is_err());
    let latest = ddl.execute("SELECT id FROM t WHERE g=0 AND val<30 ORDER BY id")?;
    assert_eq!(latest.plan, "SEQ_SCAN");
    assert_eq!(json!(latest.rows), json!([[0], [8], [16], [24]]));
    ddl.execute("CREATE INDEX ix ON t(g,val)")?;
    assert_eq!(
        bucket(&mut stale)?,
        json!([[0, 0], [8, 8], [16, 16], [24, 24]])
    );
    Ok(())
}

#[test]
fn long_reader_survives_concurrent_commits_and_checkpoint_cycles() -> Result<()> {
    let dir = tempdir()?;
    let db = fixture(&dir.path().join("stress.db"))?;
    let mut reader = db.session()?;
    reader.execute("BEGIN")?;
    let frozen = bucket(&mut reader)?;
    let other = db.clone();
    let barrier = Arc::new(Barrier::new(2));
    let sync = barrier.clone();
    let writer = thread::spawn(move || -> Result<()> {
        sync.wait();
        let mut writer = other.session()?;
        for generation in 1..=12 {
            writer.execute_batch(&format!("BEGIN; UPDATE t SET val={generation} WHERE g=0; INSERT INTO t VALUES ({},0,{generation}); COMMIT",generation+100))?;
            if generation % 3 == 0 {
                writer.execute("CHECKPOINT")?;
            }
        }
        Ok(())
    });
    barrier.wait();
    for _ in 0..24 {
        assert_eq!(bucket(&mut reader)?, frozen);
    }
    writer.join().unwrap()?;
    assert_eq!(bucket(&mut reader)?, frozen);
    reader.execute("COMMIT")?;
    assert_eq!(
        rows(&mut reader, "SELECT COUNT(*),SUM(val) FROM t WHERE g=0")?,
        json!([[20, 240]])
    );
    assert_eq!(db.status()["retained_versions"], 0);
    Ok(())
}

#[test]
fn abrupt_exit_recovers_only_published_versions_and_indexes() -> Result<()> {
    const CHILD: &str = "FERRODB_MVCC_CRASH_PATH";
    if let Some(path) = std::env::var_os(CHILD) {
        let db = fixture(Path::new(&path))?;
        let (mut a, mut reader, mut lost) = (db.session()?, db.session()?, db.session()?);
        reader.execute("BEGIN")?;
        lost.execute_batch("BEGIN; DELETE FROM t WHERE g=0; INSERT INTO t VALUES (900,0,1)")?;
        a.execute_batch("BEGIN; UPDATE t SET val=21 WHERE id=16; DELETE FROM t WHERE id=0; INSERT INTO t VALUES (101,0,5); COMMIT")?;
        ensure!(
            reader.in_transaction() && lost.in_transaction(),
            "lost active transactions"
        );
        std::process::exit(77);
    }
    let dir = tempdir()?;
    let path = dir.path().join("crash.db");
    let status = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "abrupt_exit_recovers_only_published_versions_and_indexes",
        ])
        .env(CHILD, &path)
        .env("TMPDIR", dir.path())
        .env("TEMP", dir.path())
        .env("TMP", dir.path())
        .status()?;
    assert_eq!(status.code(), Some(77));
    assert!(path.with_extension("db.wal").metadata()?.len() > 0);
    for _ in 0..2 {
        let db = open(&path)?;
        assert_eq!(db.status()["active"], json!([]));
        assert_eq!(
            bucket(&mut db.session()?)?,
            json!([[8, 8], [16, 21], [24, 24], [101, 5]])
        );
        assert_eq!(
            rows(&mut db.session()?, "SELECT COUNT(*) FROM t")?,
            json!([[64]])
        );
    }
    Ok(())
}

#[test]
fn version_interval_uses_creator_and_expirer_even_after_reopen() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("interval.db");
    let creator = {
        let db = fixture(&path)?;
        let mut w = db.session()?;
        w.execute("BEGIN")?;
        let id = w.tx_id().unwrap();
        w.execute_batch("UPDATE t SET val=82 WHERE id=8; COMMIT")?;
        id
    };
    let db = open(&path)?;
    let (mut reader, mut writer) = (db.session()?, db.session()?);
    reader.execute("BEGIN")?;
    writer.execute("BEGIN")?;
    let expirer = writer.tx_id().unwrap();
    assert!(expirer > creator);
    writer
        .execute_batch("UPDATE t SET val=83 WHERE id=8; UPDATE t SET val=84 WHERE id=8; COMMIT")?;
    let status = db.status();
    assert_eq!(status["retained_versions"], 1);
    assert_eq!(status["intervals"][0]["xmin"], creator);
    assert_eq!(status["intervals"][0]["xmax"], expirer);
    assert_eq!(
        rows(&mut reader, "SELECT val FROM t WHERE id=8")?,
        json!([[82]])
    );
    reader.execute("COMMIT")?;
    assert_eq!(db.status()["intervals"], json!([]));
    assert_eq!(
        rows(&mut reader, "SELECT val FROM t WHERE id=8")?,
        json!([[84]])
    );
    Ok(())
}
