use anyhow::Result;
use ferrodb::sql::{Database, Engine};
use serde_json::{json, Value};
use std::{
    process::Command,
    sync::{Arc, Mutex},
};
use tempfile::tempdir;

fn rows(db: &mut Database, sql: &str) -> Result<Value> {
    Ok(json!(db.execute(sql)?.rows))
}

#[test]
fn defaults_checks_and_failed_statements_restore_every_index() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("rules.db");
    let mut db = Database::open(&path, 1, 4)?;
    db.execute_batch(
        "CREATE TABLE t(id INT PRIMARY KEY, tag TEXT UNIQUE, low INT DEFAULT -2,
        high INT DEFAULT 12 NOT NULL, label TEXT DEFAULT 'it''s ok',
        CHECK (high>0 AND high>=low));
        INSERT INTO t(id,tag) VALUES(1,'A'),(2,NULL),(3,NULL);
        INSERT INTO t VALUES (4,'B',NULL,DEFAULT,DEFAULT)",
    )?;
    assert_eq!(
        rows(&mut db, "SELECT * FROM t WHERE id=1 OR id=4 ORDER BY id")?,
        json!([[1, "A", -2, 12, "it's ok"], [4, "B", null, 12, "it's ok"]])
    );
    let original = rows(&mut db, "SELECT * FROM t ORDER BY id")?;
    let idx = db.schema()[0]["indexes"][0]["name"]
        .as_str()
        .unwrap()
        .to_owned();
    let tree = db.inspect_index("t", &idx)?;
    for invalid in [
        "INSERT INTO t(id,tag) VALUES (5,'X'),(6,'A')",
        "INSERT INTO t(id,high) VALUES(6,NULL)",
        "INSERT INTO t(id,high) VALUES(6,0)",
        "INSERT INTO t(id,ID) VALUES(6,7)",
        "INSERT INTO t(id,w) VALUES(6,7)",
        "UPDATE t SET tag='B' WHERE id=1",
        "UPDATE t SET low=99 WHERE id=2",
        "UPDATE t SET high=-4 WHERE tag='B'",
        "CREATE TABLE broken(id INT PRIMARY KEY,CHECK(missing>0))",
        "CREATE TABLE bad(id INT PRIMARY KEY, num INT DEFAULT 'oops')",
        "CREATE TABLE bad(id INT PRIMARY KEY, num INT CHECK())",
        &format!("DROP INDEX {idx}"),
    ] {
        assert!(db.execute(invalid).is_err(), "{invalid}");
        assert_eq!(db.inspect_index("t", &idx)?, tree);
        assert_eq!(rows(&mut db, "SELECT * FROM t ORDER BY id")?, original);
    }
    db.execute("UPDATE t SET tag='A',id=9 WHERE id=1")?;
    assert!(db
        .execute_batch("BEGIN; DELETE FROM t; INSERT INTO t(id,low) VALUES(1,100)")
        .is_err());
    assert!(!db.in_transaction());
    drop(db);
    let mut db = Database::open(&path, 2, 6)?;
    assert_eq!(
        rows(&mut db, "SELECT id FROM t WHERE tag='A'")?,
        json!([[9]])
    );
    assert!(db.execute("INSERT INTO t(id,tag) VALUES(5,'A')").is_err());
    assert!(db.execute("UPDATE t SET high=-2 WHERE id=4").is_err());
    Ok(())
}

#[test]
fn unique_indexes_build_over_existing_data_and_ignore_partial_nulls() -> Result<()> {
    let dir = tempdir()?;
    let mut db = Database::open(dir.path().join("unique.db"), 2, 4)?;
    db.execute_batch("CREATE TABLE t(id INT PRIMARY KEY,a TEXT,b FLOAT);
        INSERT INTO t VALUES (1,'x',1),(2,'x',2),(3,'x',1),(4,NULL,0),(5,NULL,0),(6,'y',NULL),(7,'y',NULL)")?;
    let before = db.pool.header().pages;
    assert!(db.execute("CREATE UNIQUE INDEX uq ON t(a,b)").is_err());
    assert_eq!(db.pool.header().pages, before);
    assert_eq!(db.schema()[0]["indexes"], json!([]));
    db.execute_batch("DELETE FROM t WHERE id=3;CREATE UNIQUE INDEX uq ON t(a,b)")?;
    assert_eq!(
        db.execute("SELECT id FROM t WHERE a='x' AND b=1")?.plan,
        "SECONDARY_INDEX_SCAN"
    );
    assert!(db.execute("UPDATE t SET b=1 WHERE id=2").is_err());
    db.execute_batch("UPDATE t SET b=0 WHERE id=1;INSERT INTO t VALUES(8,'x',1)")?;
    assert!(db.execute("INSERT INTO t VALUES(9,'x',-0.0)").is_err());
    db.execute_batch("DROP INDEX uq;INSERT INTO t VALUES(9,'x',-0.0)")?;
    Ok(())
}

#[test]
fn foreign_keys_match_primary_unique_composite_and_self_references() -> Result<()> {
    let dir = tempdir()?;
    let mut db = Database::open(dir.path().join("links.db"), 1, 4)?;
    db.execute_batch(
        "CREATE TABLE p(id INT PRIMARY KEY,x INT,y TEXT,UNIQUE(x,y));
        CREATE TABLE c(id INT PRIMARY KEY, owner INT REFERENCES p(id), a INT,b TEXT,
            FOREIGN KEY (a,b) REFERENCES p(x,y) ON DELETE RESTRICT);
        INSERT INTO p VALUES (1,8,'A'),(2,8,'B');
        INSERT INTO c VALUES(1,1,8,'A'),(2,2,99,NULL),(3,NULL,8,'A')",
    )?;
    for invalid in [
        "INSERT INTO c VALUES(4,9,8,'A')",
        "INSERT INTO c VALUES(4,1,9,'A')",
        "UPDATE c SET owner=7 WHERE id=2",
        "UPDATE p SET y='C' WHERE id=1",
        "UPDATE p SET id=3 WHERE id=2",
        "DELETE FROM p WHERE id=1",
        "DROP TABLE p",
        "CREATE TABLE invalid(id INT PRIMARY KEY,b TEXT REFERENCES p(x))",
        "CREATE TABLE invalid(id INT PRIMARY KEY,b INT REFERENCES p(x))",
        "CREATE TABLE invalid(id INT PRIMARY KEY,b INT REFERENCES missing(id))",
    ] {
        assert!(db.execute(invalid).is_err(), "{invalid}");
    }
    db.execute_batch(
        "DELETE FROM c; DELETE FROM p;DROP TABLE c;DROP TABLE p;
        CREATE TABLE node(id INT PRIMARY KEY,parent INT REFERENCES node);
        INSERT INTO node VALUES(2,1),(1,NULL)",
    )?;
    assert!(db.execute("DELETE FROM node WHERE id=1").is_err());
    db.execute("DELETE FROM node")?;
    Ok(())
}

#[test]
fn alter_rewrites_retain_dependencies_and_undo_partial_work() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("alter.db");
    let mut db = Database::open(&path, 1, 4)?;
    db.execute_batch(
        "CREATE TABLE parent(junk INT,id INT PRIMARY KEY,code TEXT UNIQUE,
        v INT DEFAULT 7 CHECK(v>0)); CREATE INDEX by_v ON parent(v);
        CREATE TABLE child(id INT PRIMARY KEY,ref TEXT REFERENCES parent(code));
        INSERT INTO parent VALUES (1,1,'A',5),(2,2,'B',8);
        INSERT INTO child VALUES(1,'A')",
    )?;
    let before = db.schema();
    for sql in [
        "ALTER TABLE parent ADD bad INT NOT NULL",
        "ALTER TABLE parent ADD bad INT UNIQUE DEFAULT 7",
        "ALTER TABLE parent ADD b INT CHECK(b>v) DEFAULT 7",
        "ALTER TABLE parent DROP COLUMN id",
        "ALTER TABLE parent DROP COLUMN v",
        "ALTER TABLE parent DROP code",
        "ALTER TABLE parent RENAME COLUMN v TO code",
        "ALTER TABLE parent RENAME TO child",
        "ALTER TABLE child DROP COLUMN ref",
    ] {
        assert!(db.execute(sql).is_err(), "{sql}");
        assert_eq!(db.schema(), before);
    }
    db.execute_batch(
        "BEGIN; ALTER TABLE parent RENAME v TO v2; ALTER TABLE parent DROP junk;
        ALTER TABLE parent ADD b INT DEFAULT 5;ROLLBACK",
    )?;
    assert_eq!(db.schema(), before);
    db.execute_batch(
        "ALTER TABLE parent DROP COLUMN junk;ALTER TABLE parent ADD flag INT NOT NULL DEFAULT 10;
        ALTER TABLE parent RENAME COLUMN code TO label; ALTER TABLE parent RENAME v TO score;
        ALTER TABLE parent RENAME TO person; ALTER TABLE child RENAME ref TO label;
        INSERT INTO person(id,label) VALUES(3,'C');CHECKPOINT",
    )?;
    drop(db);
    let mut db = Database::open(&path, 1, 6)?;
    assert_eq!(
        rows(&mut db, "SELECT * FROM person ORDER BY id")?,
        json!([[1, "A", 5, 10], [2, "B", 8, 10], [3, "C", 7, 10]])
    );
    assert_eq!(
        rows(&mut db, "SELECT id FROM person WHERE score=8")?,
        json!([[2]])
    );
    assert!(db.execute("UPDATE person SET score=0 WHERE id=1").is_err());
    assert!(db.execute("DELETE FROM person WHERE label='A'").is_err());
    db.execute("INSERT INTO child VALUES(2,'C')")?;
    Ok(())
}

#[test]
fn independent_mvcc_keys_cannot_bypass_unique_or_referential_checks() -> Result<()> {
    let dir = tempdir()?;
    let db = Database::open(dir.path().join("concurrent.db"), 2, 4)?;
    let engine = Engine::new(Arc::new(Mutex::new(db)));
    let mut a = engine.session()?;
    let mut b = engine.session()?;
    a.execute_batch("CREATE TABLE p(id INT PRIMARY KEY, tag TEXT UNIQUE);CREATE TABLE c(id INT PRIMARY KEY,pid INT REFERENCES p);INSERT INTO p VALUES(1,'A')")?;
    a.execute_batch("BEGIN; INSERT INTO p VALUES(2,'B')")?;
    b.execute_batch("BEGIN; INSERT INTO p VALUES(3,'B')")?;
    a.execute("COMMIT")?;
    assert!(b.execute("COMMIT").is_err());
    b.execute_batch("BEGIN; INSERT INTO c VALUES(1,1)")?;
    a.execute("DELETE FROM p WHERE id=1")?;
    assert!(b.execute("COMMIT").is_err());
    a.execute_batch("BEGIN; DELETE FROM p WHERE id=2")?;
    b.execute("INSERT INTO c VALUES(2,2)")?;
    assert!(a.execute("COMMIT").is_err());
    assert_eq!(json!(a.execute("SELECT * FROM p")?.rows), json!([[2, "B"]]));
    assert_eq!(json!(b.execute("SELECT * FROM c")?.rows), json!([[2, 2]]));
    Ok(())
}

#[test]
fn recover_committed_schema_only_after_crash() -> Result<()> {
    const CHILD: &str = "FERRODB_DDL_EXIT_TEST";
    if let Some(path) = std::env::var_os(CHILD) {
        let mut db = Database::open(path, 2, 4)?;
        db.execute_batch(
            "CREATE TABLE t(id INT PRIMARY KEY, tag TEXT UNIQUE);INSERT INTO t VALUES(1,'x');
            BEGIN; ALTER TABLE t ADD COLUMN rate INT DEFAULT 9 CHECK(rate>0);
            ALTER TABLE t RENAME TO scores; COMMIT; BEGIN;",
        )?;
        db.execute("ALTER TABLE scores RENAME rate TO other")?;
        std::process::exit(85);
    }
    let dir = tempdir()?;
    let path = dir.path().join("crash.db");
    let status = Command::new(std::env::current_exe()?)
        .args(["--exact", "recover_committed_schema_only_after_crash"])
        .env(CHILD, &path)
        .status()?;
    assert_eq!(status.code(), Some(85));
    let mut db = Database::open(&path, 1, 4)?;
    assert_eq!(rows(&mut db, "SELECT rate FROM scores")?, json!([[9]]));
    assert!(db
        .execute("INSERT INTO scores(id,tag) VALUES (2,'x')")
        .is_err());
    assert!(db.execute("UPDATE scores SET rate=0").is_err());
    Ok(())
}

#[test]
fn indexed_v04_catalog_upgrades_only_after_committed_write() -> Result<()> {
    use ferrodb::btree::{key, BPlusTree, SecondaryTree};
    use ferrodb::sql::Scalar;
    use ferrodb::storage::BufferPool;
    //Payloads from v0.4.0. CREATE TABLE t(id INT PRIMARY KEY,x TEXT)
    //followed by (1,'A') and CREATE INDEX ix ON t(x).
    let cat=b"\xffFCT4\x01\x01t\x01t\x02\x02id\x00\x01\x01\x01x\x02\x00\x00\x00\x06\x01\x01\x01\x02ix\x01\x01\x03\x03";
    let mut row = b"\xffR4".to_vec();
    row.extend(2u64.to_le_bytes());
    row.extend(0u64.to_le_bytes());
    row.extend(b"\x02\x00\x02\x02\x01A");
    let dir = tempdir()?;
    let path = dir.path().join("v04.db");
    {
        let mut pool = BufferPool::open(&path, 2)?;
        pool.begin()?;
        let mut table = BPlusTree::create(&mut pool, 6)?;
        table.insert(&mut pool, 1, row)?;
        pool.save_catalog(cat)?;
        let mut idx = SecondaryTree::create(&mut pool, 6)?;
        assert_eq!(idx.root.0, 3);
        idx.insert(
            &mut pool,
            key::encode(&[Scalar::Text("A".into()), Scalar::Int(1)]),
        )?;
        pool.commit()?;
    }
    let mut db = Database::open(&path, 2, 4)?;
    assert_eq!(rows(&mut db, "SELECT x FROM t")?, json!([["A"]]));
    db.execute_batch("BEGIN;ALTER TABLE t ADD y INT;ROLLBACK")?;
    assert_eq!(db.pool.load_catalog()?, cat);
    db.execute_batch(
        "ALTER TABLE t ADD y INT DEFAULT 3;
        INSERT INTO t(id,x) VALUES(2,'B'),(3,'A'); CHECKPOINT",
    )?;
    drop(db);
    let mut db = Database::open(&path, 1, 4)?;
    let query = db.execute("SELECT id,y FROM t WHERE x='A' ORDER BY id")?;
    assert_eq!(query.plan, "SECONDARY_INDEX_SCAN");
    assert_eq!(json!(query.rows), json!([[1, 3], [3, 3]]));
    Ok(())
}
