use anyhow::Result;
use ferrodb::{
    sql::Database,
    storage::{BufferPool, PageId, Pager, PAGE_SIZE},
};
use std::{fs, io::Write, path::Path, process::Command};
use tempfile::tempdir;

const SETUP: &str = "CREATE TABLE t (id INT PRIMARY KEY, name TEXT)";
fn open(path: &Path) -> Result<Database> {
    Database::open(path, 1, 4)
}
fn rows(db: &mut Database) -> Result<Vec<i64>> {
    Ok(db
        .execute("SELECT id FROM t")?
        .rows
        .iter()
        .map(|r| r[0].as_i64().unwrap())
        .collect())
}
fn log(path: &Path) -> std::path::PathBuf {
    path.with_extension("db.wal")
}

#[test]
fn multi_statement_commit_and_rollback_across_evictions() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("atomic.db");
    let mut db = open(&path)?;
    db.execute_batch(&format!("BEGIN TRANSACTION;{SETUP};INSERT INTO t VALUES(1,'a'),(2,'b'),(3,'c'),(4,'d');UPDATE t SET id=8 WHERE id=2;COMMIT"))?;
    assert_eq!(rows(&mut db)?, [1, 3, 4, 8]);
    db.execute_batch(
        "BEGIN;DELETE FROM t;DROP TABLE t;CREATE TABLE tmp (pk INT PRIMARY KEY);ROLLBACK",
    )?;
    assert_eq!(rows(&mut db)?, [1, 3, 4, 8]);
    assert!(db.execute("SELECT * FROM tmp").is_err());
    assert!(db.pool.wal_status()["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["kind"] == "ROLLBACK"));
    drop(db);
    assert_eq!(rows(&mut open(&path)?)?, [1, 3, 4, 8]);
    Ok(())
}

//Use a separate process to skip the pool's Drop checkpoint, including on Windows.
#[test]
fn abrupt_exit_recovers_commit_and_discards_open_writer() -> Result<()> {
    const CHILD: &str = "FERRODB_CRASH_TEST_CHILD_PATH";
    if let Some(path) = std::env::var_os(CHILD) {
        let mut db = open(Path::new(&path))?;
        db.execute(SETUP)?;
        db.execute_batch("BEGIN;INSERT INTO t VALUES (1,'A'),(2,'B');UPDATE t SET id=9 WHERE id=2;COMMIT;BEGIN;DELETE FROM t;INSERT INTO t VALUES(42,'lost')")?;
        assert!(db.in_transaction());
        std::process::exit(71);
    }
    let dir = tempdir()?;
    let path = dir.path().join("crash.db");
    let status = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "abrupt_exit_recovers_commit_and_discards_open_writer",
        ])
        .env(CHILD, &path)
        .status()?;
    assert_eq!(status.code(), Some(71));
    assert_eq!(path.metadata()?.len(), PAGE_SIZE as u64);
    assert!(log(&path).metadata()?.len() > 0);
    assert_eq!(rows(&mut open(&path)?)?, [1, 9]);
    assert_eq!(log(&path).metadata()?.len(), 0);
    Ok(())
}

fn two_commits(path: &Path) -> Result<(Vec<u8>, Vec<u8>, usize)> {
    let mut db = open(path)?;
    db.execute(SETUP)?;
    db.execute("CHECKPOINT")?;
    drop(db);
    let base = fs::read(path)?;
    let mut db = open(path)?;
    db.execute("INSERT INTO t VALUES (1,'A')")?;
    let prefix = log(path).metadata()?.len() as usize;
    db.execute_batch("BEGIN;INSERT INTO t VALUES (2,'B');INSERT INTO t VALUES (3,'C');COMMIT")?;
    let wal = fs::read(log(path))?;
    drop(db);
    Ok((base, wal, prefix))
}

#[test]
fn truncated_prefix_payload_and_commit_retain_prior_transaction() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("tail.db");
    let (base, wal, prefix) = two_commits(&path)?;
    //56-byte BEGIN, variable PAGE_WRITE frames, 68-byte COMMIT.
    for cut in [
        prefix,
        prefix + 1,
        prefix + 55,
        prefix + 56,
        prefix + 140,
        wal.len() - 68,
        wal.len() - 67,
        wal.len() - 1,
    ] {
        fs::write(&path, &base)?;
        fs::write(log(&path), &wal[..cut])?;
        let mut db = open(&path)?;
        assert_eq!(rows(&mut db)?, [1], "cut {cut}");
        assert_eq!(log(&path).metadata()?.len(), 0);
        db.execute("INSERT INTO t VALUES(9,'new')")?;
        drop(db);
        assert_eq!(rows(&mut open(&path)?)?, [1, 9]);
    }
    Ok(())
}

#[test]
fn wal_from_another_database_rejected_before_redo() -> Result<()> {
    let dir = tempdir()?;
    let a = dir.path().join("a.db");
    let b = dir.path().join("b.db");
    let (_, foreign, _) = two_commits(&a)?;
    let (base, _, _) = two_commits(&b)?;
    fs::write(&b, &base)?;
    fs::write(log(&b), &foreign)?;
    let err = open(&b).err().unwrap();
    assert!(err.to_string().contains("UUID"));
    assert_eq!(fs::read(&b)?, base);
    assert_eq!(fs::read(log(&b))?, foreign);
    Ok(())
}

#[test]
fn crc_errors_in_late_frames_leave_main_image_untouched() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("checksum.db");
    let (base, wal, prefix) = two_commits(&path)?;
    for pos in [
        prefix + 24,
        prefix + 44,
        prefix + 56 + 52 + 100,
        wal.len() - 5,
        wal.len() - 1,
    ] {
        let mut damaged = wal.clone();
        damaged[pos] ^= 0x80;
        fs::write(&path, &base)?;
        fs::write(log(&path), &damaged)?;
        let err = open(&path).err().unwrap();
        assert!(err.to_string().contains("CRC32"), "{err}");
        assert_eq!(fs::read(&path)?, base);
        assert_eq!(fs::read(log(&path))?, damaged);
    }
    let mut corrupted = base;
    corrupted[44] ^= 1;
    fs::write(&path, &corrupted)?;
    fs::write(log(&path), wal)?;
    assert!(open(&path)
        .err()
        .unwrap()
        .to_string()
        .contains("header CRC32"));
    assert_eq!(fs::read(&path)?, corrupted);
    Ok(())
}

#[test]
fn repeated_recovery_and_stale_log_never_rewind_database() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("repeat.db");
    let (base, wal, _) = two_commits(&path)?;
    fs::write(&path, base)?;
    fs::write(log(&path), &wal)?;
    assert_eq!(rows(&mut open(&path)?)?, [1, 2, 3]);
    let once = fs::read(&path)?;
    fs::write(log(&path), &wal)?;
    assert_eq!(rows(&mut open(&path)?)?, [1, 2, 3]);
    assert_eq!(fs::read(&path)?, once);
    open(&path)?.execute("DELETE FROM t WHERE id=2")?;
    fs::write(log(&path), &wal)?;
    assert_eq!(rows(&mut open(&path)?)?, [1, 3]);
    Ok(())
}

#[test]
fn rollback_io_failure_fences_every_publication_path() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("fence.db");
    let mut db = open(&path)?;
    db.execute(SETUP)?;
    db.execute("INSERT INTO t VALUES(1,'ok')")?;
    db.execute_batch("BEGIN;DELETE FROM t;INSERT INTO t VALUES(2,'abort')")?;
    //Remove the sidecar name while the handle is open. The failed metadata
    //lookup occurs after private frames have already been discarded.
    let moved = dir.path().join("saved.wal");
    fs::rename(log(&path), &moved)?;
    assert!(db.execute("ROLLBACK").is_err());
    assert!(db.pool.is_faulted());
    assert_eq!(db.pool.wal_status()["state"], "faulted");
    fs::rename(&moved, log(&path))?;
    assert!(db.execute("INSERT INTO t VALUES(7,'bad')").is_err());
    assert!(db.pool.persist().is_err());
    assert!(db.pool.commit().is_err());
    assert!(db.checkpoint().is_err());
    let before = fs::read(log(&path))?;
    drop(db);
    assert_eq!(fs::read(log(&path))?, before);
    assert_eq!(rows(&mut open(&path)?)?, [1]);
    Ok(())
}

#[test]
fn failed_commit_cannot_be_republished_by_later_requests() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("publish.db");
    let mut db = open(&path)?;
    db.execute(SETUP)?;
    db.execute_batch("BEGIN;INSERT INTO t VALUES(2,'bad')")?;
    let moved = dir.path().join("saved.wal");
    fs::rename(log(&path), &moved)?;
    assert!(db.execute("COMMIT").is_err());
    fs::rename(moved, log(&path))?;
    assert!(db.pool.is_faulted());
    assert!(db.execute("SHOW TABLES").is_err());
    assert!(db.checkpoint().is_err());
    drop(db);
    assert!(rows(&mut open(&path)?)?.is_empty());
    Ok(())
}

#[test]
fn incremental_writes_and_both_automatic_checkpoint_triggers() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("delta.db");
    let mut p = BufferPool::open(&path, 1)?;
    let mut sizes = Vec::new();
    for i in 1..=30 {
        let before = p.wal_status()["wal_bytes"].as_u64().unwrap();
        p.begin()?;
        let id = p.allocate()?;
        p.write(id, [i; PAGE_SIZE])?;
        p.commit()?;
        sizes.push(p.wal_status()["wal_bytes"].as_u64().unwrap() - before);
    }
    assert!(sizes.iter().all(|n| *n == sizes[0]));
    assert_eq!(sizes[0], 56 + 4152 + 68);
    p.set_checkpoint_limits(u64::MAX, 31)?;
    p.begin()?;
    p.allocate()?;
    p.commit()?;
    let cp = p.header().checkpoint_lsn;
    assert!(cp > 0);
    assert_eq!(p.wal_status()["wal_bytes"], 0);
    p.set_checkpoint_limits(128, usize::MAX)?;
    p.begin()?;
    p.write(PageId(1), [99; PAGE_SIZE])?;
    p.commit()?;
    assert!(p.header().checkpoint_lsn > cp);
    assert_eq!(p.wal_status()["wal_bytes"], 0);
    assert_eq!(
        p.wal_status()["events"].as_array().unwrap().last().unwrap()["kind"],
        "CHECKPOINT"
    );
    drop(p);
    let mut p = BufferPool::open(&path, 1)?;
    assert_eq!(p.read(PageId(1))?, [99; PAGE_SIZE]);
    assert_eq!(p.read(PageId(29))?, [29; PAGE_SIZE]);
    Ok(())
}

#[test]
fn v1_requires_explicit_non_destructive_upgrade() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("legacy.db");
    let new = dir.path().join("new.db");
    let mut db = open(&path)?;
    db.execute(SETUP)?;
    db.execute("INSERT INTO t VALUES(17,'v1')")?;
    drop(db);
    fs::remove_file(log(&path))?;
    let mut old = fs::read(&path)?;
    old[8] = 1;
    old[28..PAGE_SIZE].fill(0);
    fs::write(&path, &old)?;
    assert!(open(&path)
        .err()
        .unwrap()
        .to_string()
        .contains("--upgrade-v1"));
    Pager::upgrade_v1(&path, &new)?;
    assert_eq!(rows(&mut open(&new)?)?, [17]);
    assert!(Pager::upgrade_v1(&path, &new).is_err());
    assert_eq!(fs::read(&path)?, old);
    fs::File::create(path.with_extension("db.journal"))?.write_all(b"pending")?;
    assert!(Pager::upgrade_v1(&path, &dir.path().join("bad.db")).is_err());
    Ok(())
}

#[test]
fn missing_complete_frame_is_rejected_even_when_remaining_crcs_are_intact() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("gap.db");
    let (base, mut wal, prefix) = two_commits(&path)?;
    //Remove the following transaction's BEGIN without changing the other frames.
    wal.drain(prefix..prefix + 56);
    fs::write(&path, &base)?;
    fs::write(log(&path), &wal)?;
    assert!(open(&path).err().unwrap().to_string().contains("sequence"));
    assert_eq!(fs::read(&path)?, base);
    assert_eq!(fs::read(log(&path))?, wal);
    Ok(())
}

#[test]
fn interrupted_checkpoint_with_partly_extended_main_file_replays_to_completion() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("interrupted.db");
    let mut db = open(&path)?;
    let header = db.pool.peek(PageId(0))?;
    db.execute(SETUP)?;
    db.execute("INSERT INTO t VALUES (7,'one'),(8,'two'),(9,'three'),(10,'four')")?;
    let log_data = fs::read(log(&path))?;
    let expected = db.pool.peek(PageId(1))?;
    drop(db);
    //Some data reached the main file, but the old header is still durable.
    let mut partial = header.to_vec();
    partial.extend_from_slice(&expected);
    partial.extend_from_slice(&[0x1f; 173]);
    fs::write(&path, partial)?;
    fs::write(log(&path), log_data)?;
    let mut db = open(&path)?;
    assert_eq!(rows(&mut db)?, [7, 8, 9, 10]);
    assert_eq!(db.pool.peek(PageId(1))?, expected);
    assert_eq!(log(&path).metadata()?.len(), 0);
    assert_eq!(
        db.pool.path().metadata()?.len(),
        db.pool.header().pages as u64 * PAGE_SIZE as u64
    );
    Ok(())
}
