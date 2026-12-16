//! Exercise the wire boundary through real, separate loopback connections.
#[path = "pgwire/client.rs"]
mod client;

use anyhow::Result;
use client::Client;
use ferrodb::{
    pgwire::{listen, Server},
    sql::{Database, Engine},
};
use std::{
    io::{ErrorKind, Read, Write},
    net::Shutdown,
    path::Path,
    process::Command,
    sync::{Arc, Barrier, Mutex},
    thread,
    time::{Duration, Instant},
};
use tempfile::{tempdir, TempDir};

fn open(path: &Path) -> Result<(Server, Engine)> {
    let engine = Engine::new(Arc::new(Mutex::new(Database::open(path, 3, 5)?)));
    let server = listen(engine.clone(), 0)?;
    Ok((server, engine))
}

struct Fixture {
    server: Server,
    engine: Engine,
    _dir: TempDir,
}

impl Fixture {
    fn new() -> Result<Self> {
        let dir = tempdir()?;
        let (server, engine) = open(&dir.path().join("pg.db"))?;
        Ok(Self {
            server,
            engine,
            _dir: dir,
        })
    }

    fn client(&self) -> Result<Client> {
        Client::open(self.server.port())
    }

    fn released(&self, remaining: usize) {
        let start = Instant::now();
        while self.server.connections() != remaining
            || self.engine.status()["active"] != serde_json::json!([])
        {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "sessions retained: {:?}",
                self.engine.status()
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
}

const DDL: &str = "CREATE TABLE items(id INT PRIMARY KEY,label TEXT,price FLOAT)";
const SEED: &str = "INSERT INTO items VALUES(1,'A',2.5),(2,'B',NULL),(3,'C',-4.5)";

#[test]
fn ssl_refusal_startup_simple_batch_and_terminate() -> Result<()> {
    let db = Fixture::new()?;
    let mut c = Client::connect(db.server.port())?;
    c.0.write_all(&8u32.to_be_bytes())?;
    c.0.write_all(&80877103u32.to_be_bytes())?;
    let mut answer = [0];
    c.0.read_exact(&mut answer)?;
    assert_eq!(answer, *b"N");
    assert_eq!(c.startup()?.tags().chars().next(), Some('R'));
    assert_eq!(c.ok("", b'I')?.tags(), "IZ");
    let r = c.ok(
        &format!("{DDL}; {SEED}; SELECT id,label,price FROM items WHERE id<=2 ORDER BY id;"),
        b'I',
    )?;
    assert_eq!(r.tags(), "CCTDDCZ");
    assert_eq!(
        r.bodies(b'C').collect::<Vec<_>>(),
        [b"CREATE TABLE\0".as_slice(), b"INSERT 0 3\0", b"SELECT 2\0"]
    );
    assert_eq!(
        r.columns(),
        [("id", 20, 0), ("label", 25, 0), ("price", 701, 0)]
    );
    assert_eq!(
        r.rows(),
        [
            [Some("1"), Some("A"), Some("2.5")],
            [Some("2"), Some("B"), None]
        ]
    );
    c.frame(b'X', &[])?;
    //A peer close can surface as a reset on Windows. No response is expected.
    match c.0.read(&mut answer) {
        Ok(0) => {}
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
            ) => {}
        other => panic!("socket remained open after Terminate: {other:?}"),
    }
    db.released(0);
    Ok(())
}

#[test]
fn simple_batch_failure_and_failed_transaction_recovery() -> Result<()> {
    let db = Fixture::new()?;
    let mut c = db.client()?;
    c.ok(DDL, b'I')?;
    let r = c.query(&format!("{SEED}; {SEED}; DELETE FROM items"), b'I')?;
    assert!(r.tags().ends_with("EZ"));
    r.sqlstate();
    assert_eq!(
        c.ok("SELECT COUNT(*) FROM items", b'I')?.rows(),
        [[Some("0")]]
    );
    c.ok("BEGIN", b'T')?;
    c.ok(SEED, b'T')?;
    c.query(SEED, b'E')?.sqlstate();
    assert_eq!(c.query("SELECT id FROM items", b'E')?.sqlstate(), "25P02");
    c.ok("ROLLBACK", b'I')?;
    assert_eq!(c.ok("SELECT id FROM items", b'I')?.tags(), "TCZ");
    Ok(())
}

#[test]
fn catalog_reflects_the_session_snapshot_and_ddl_rollback() -> Result<()> {
    let db = Fixture::new()?;
    let (mut a, mut b) = (db.client()?, db.client()?);
    let info = "SELECT table_name FROM information_schema.tables \
                WHERE table_schema='public' ORDER BY table_name";
    let names = "SELECT current_database(),current_user,current_schema()";
    assert_eq!(
        a.ok(names, b'I')?.rows(),
        [[Some("warehouse"), Some("analyst"), Some("public")]]
    );
    a.ok("BEGIN", b'T')?;
    a.ok(DDL, b'T')?;
    a.ok("CREATE INDEX by_label ON items(label)", b'T')?;
    assert_eq!(a.ok(info, b'T')?.rows(), [[Some("items")]]);
    assert!(b.ok(info, b'I')?.rows().is_empty());
    a.ok("COMMIT", b'I')?;
    assert_eq!(b.ok(info, b'I')?.rows(), [[Some("items")]]);
    let cols = "SELECT column_name,data_type,is_nullable FROM information_schema.columns \
                WHERE table_name='items' ORDER BY ordinal_position";
    assert_eq!(
        b.ok(cols, b'I')?.rows(),
        [
            [Some("id"), Some("bigint"), Some("NO")],
            [Some("label"), Some("text"), Some("YES")],
            [Some("price"), Some("double precision"), Some("YES")]
        ]
    );
    let indexes =
        "SELECT indexname FROM pg_catalog.pg_indexes WHERE tablename='items' ORDER BY indexname";
    assert_eq!(
        a.ok(indexes, b'I')?.rows(),
        [[Some("by_label")], [Some("items_pkey")]]
    );
    a.ok("BEGIN; DROP TABLE items", b'T')?;
    assert!(a.ok(info, b'T')?.rows().is_empty());
    a.ok("ROLLBACK", b'I')?;
    assert_eq!(a.ok(info, b'I')?.rows(), [[Some("items")]]);
    Ok(())
}

#[test]
fn extended_describe_bind_binary_text_null_and_close() -> Result<()> {
    let db = Fixture::new()?;
    let mut c = db.client()?;
    c.ok(DDL, b'I')?;
    c.parse("add", "INSERT INTO items VALUES($1,$2,$3)", &[20, 25, 701])?;
    c.frame(b'D', b"Sadd\0")?;
    let r = c.sync(b'I')?;
    assert_eq!(r.tags(), "1tnZ");
    assert_eq!(
        r.first(b't'),
        [0, 3, 0, 0, 0, 20, 0, 0, 0, 25, 0, 0, 2, 189]
    );
    let key = (-4_000_000_000i64).to_be_bytes();
    let price = (-3.125f64).to_be_bytes();
    let label = "O'Brien; $3 雨";
    c.bind(
        "",
        "add",
        &[Some(&key), Some(label.as_bytes()), Some(&price)],
        true,
        false,
    )?;
    c.execute("", 0)?;
    assert_eq!(c.sync(b'I')?.tags(), "2CZ");
    c.bind("", "add", &[Some(b"42"), Some(b""), None], false, false)?;
    c.execute("", 0)?;
    assert_eq!(c.sync(b'I')?.tags(), "2CZ");
    c.parse(
        "read",
        "SELECT id,label,price FROM items WHERE id=$1",
        &[20],
    )?;
    c.bind("p", "read", &[Some(&key)], true, true)?;
    c.frame(b'D', b"Pp\0")?;
    c.execute("p", 0)?;
    c.frame(b'C', b"Pp\0")?;
    c.frame(b'C', b"Sread\0")?;
    let r = c.sync(b'I')?;
    assert_eq!(r.tags(), "12TDC33Z");
    assert_eq!(
        r.columns(),
        [("id", 20, 1), ("label", 25, 1), ("price", 701, 1)]
    );
    let mut expected = vec![0, 3];
    for bytes in [key.as_slice(), label.as_bytes(), price.as_slice()] {
        expected.extend((bytes.len() as i32).to_be_bytes());
        expected.extend(bytes);
    }
    assert_eq!(r.first(b'D'), expected);
    assert_eq!(
        c.ok("SELECT label,price FROM items WHERE id=42", b'I')?
            .rows(),
        [[Some(""), None]]
    );
    Ok(())
}

#[test]
fn named_portal_fetches_in_chunks_and_flush_does_not_end_a_cycle() -> Result<()> {
    let db = Fixture::new()?;
    let mut c = db.client()?;
    c.ok(&format!("{DDL}; {SEED}"), b'I')?;
    c.parse("ids", "SELECT id FROM items WHERE id>$1 ORDER BY id", &[20])?;
    c.frame(b'H', &[])?;
    assert_eq!(c.receive()?, (b'1', vec![]));
    c.frame(b'D', b"Sids\0")?;
    c.bind("cur", "ids", &[Some(b"0")], false, false)?;
    c.execute("cur", 1)?;
    c.execute("cur", 0)?;
    let r = c.sync(b'I')?;
    assert_eq!(r.tags(), "tT2DsDDCZ");
    assert_eq!(r.columns(), [("id", 20, 0)]);
    assert_eq!(r.rows(), [[Some("1")], [Some("2")], [Some("3")]]);
    Ok(())
}

#[test]
fn bind_error_ignores_messages_until_sync_then_reuses_socket() -> Result<()> {
    let db = Fixture::new()?;
    let mut c = db.client()?;
    c.ok(DDL, b'I')?;
    c.parse("one", "INSERT INTO items VALUES($1,'$2',NULL)", &[20])?;
    c.bind("bad", "one", &[], false, false)?;
    c.bind("skip", "one", &[Some(b"3")], false, false)?;
    c.execute("skip", 0)?;
    let r = c.sync(b'I')?;
    assert_eq!(r.tags(), "1EZ");
    r.sqlstate();
    c.bind("ok", "one", &[Some(b"4")], false, false)?;
    c.execute("ok", 0)?;
    assert_eq!(c.sync(b'I')?.tags(), "2CZ");
    assert_eq!(
        c.ok("SELECT id,label FROM items", b'I')?.rows(),
        [[Some("4"), Some("$2")]]
    );
    Ok(())
}

#[test]
fn concurrent_commits_and_a_pinned_index_reader() -> Result<()> {
    let db = Fixture::new()?;
    let mut reader = db.client()?;
    reader.ok(
        &format!("{DDL}; {SEED}; CREATE INDEX names ON items(label)"),
        b'I',
    )?;
    let snapshot = "SELECT id FROM items WHERE label='A'";
    reader.ok("BEGIN", b'T')?;
    let (mut a, mut b) = (db.client()?, db.client()?);
    a.ok("BEGIN; UPDATE items SET label='left' WHERE id=1", b'T')?;
    b.ok("BEGIN; UPDATE items SET label='right' WHERE id=1", b'T')?;
    assert_eq!(reader.ok(snapshot, b'T')?.rows(), [[Some("1")]]);
    let go = Arc::new(Barrier::new(2));
    let handles = [a, b].map(|mut session| {
        let go = go.clone();
        thread::spawn(move || {
            go.wait();
            session.query("COMMIT", b'I')
        })
    });
    let [a, b] = handles.map(|h| h.join().unwrap().unwrap());
    let (winner, loser, label) = if a.tags() == "CZ" {
        (a, b, "left")
    } else {
        (b, a, "right")
    };
    assert_eq!(winner.first(b'C'), b"COMMIT\0");
    assert_eq!(loser.sqlstate(), "40001");
    assert_eq!(reader.ok(snapshot, b'T')?.rows(), [[Some("1")]]);
    reader.ok("COMMIT", b'I')?;
    assert!(reader.ok(snapshot, b'I')?.rows().is_empty());
    assert_eq!(
        reader
            .ok("SELECT label FROM items WHERE id=1", b'I')?
            .rows(),
        [[Some(label)]]
    );
    Ok(())
}

#[test]
fn disconnect_mid_frame_drops_the_transaction_and_snapshot() -> Result<()> {
    let db = Fixture::new()?;
    let (mut writer, mut reader) = (db.client()?, db.client()?);
    writer.ok(DDL, b'I')?;
    writer.ok("BEGIN", b'T')?;
    writer.ok(SEED, b'T')?;
    assert_eq!(db.engine.status()["active"].as_array().unwrap().len(), 1);
    writer.0.write_all(b"Q\0\0\0\x0bCOM")?;
    writer.0.shutdown(Shutdown::Both)?;
    drop(writer);
    db.released(1);
    assert_eq!(
        reader.ok("SELECT COUNT(*) FROM items", b'I')?.rows(),
        [[Some("0")]]
    );
    reader.ok(SEED, b'I')?;
    Ok(())
}

#[test]
fn invalid_message_lengths_leave_other_clients_usable() -> Result<()> {
    let db = Fixture::new()?;
    let mut healthy = db.client()?;
    healthy.ok(DDL, b'I')?;
    for length in [0i32, 3, -1, i32::MAX] {
        let mut c = db.client()?;
        c.0.write_all(b"Q")?;
        c.0.write_all(&length.to_be_bytes())?;
        let mut byte = [0; 1];
        let read = c.0.read(&mut byte);
        match read {
            Ok(0) => {}
            Ok(1) => assert_eq!(byte[0], b'E'),
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
                ) => {}
            other => panic!("length {length}: {other:?}"),
        }
    }
    db.released(1);
    healthy.ok(SEED, b'I')?;
    assert_eq!(
        healthy.ok("SELECT COUNT(*) FROM items", b'I')?.rows(),
        [[Some("3")]]
    );
    Ok(())
}

#[test]
fn wire_acknowledgement_survives_process_exit() -> Result<()> {
    const CHILD: &str = "FERRODB_PG_CRASH_PATH";
    if let Some(path) = std::env::var_os(CHILD) {
        let (server, _engine) = open(Path::new(&path))?;
        let (mut w, mut uncommitted) = (Client::open(server.port())?, Client::open(server.port())?);
        w.ok(DDL, b'I')?;
        w.ok("BEGIN", b'T')?;
        w.ok(SEED, b'T')?;
        assert_eq!(w.ok("COMMIT", b'I')?.first(b'C'), b"COMMIT\0");
        uncommitted.ok("BEGIN; DELETE FROM items", b'T')?;
        std::process::exit(86);
    }
    let dir = tempdir()?;
    let path = dir.path().join("wire.db");
    let child = Command::new(std::env::current_exe()?)
        .args(["--exact", "wire_acknowledgement_survives_process_exit"])
        .env(CHILD, &path)
        .env("TMPDIR", dir.path())
        .env("TEMP", dir.path())
        .env("TMP", dir.path())
        .status()?;
    assert_eq!(child.code(), Some(86));
    assert!(path.with_extension("db.wal").metadata()?.len() > 0);
    let (server, _engine) = open(&path)?;
    let mut reader = Client::open(server.port())?;
    assert_eq!(
        reader.ok("SELECT id FROM items ORDER BY id", b'I')?.rows(),
        [[Some("1")], [Some("2")], [Some("3")]]
    );
    Ok(())
}

#[test]
fn server_drop_releases_idle_and_incomplete_connections() -> Result<()> {
    let dir = tempdir()?;
    let (server, engine) = open(&dir.path().join("stop.db"))?;
    let mut slow = Client::connect(server.port())?;
    slow.0.write_all(&[0, 0])?;
    let mut idle = Client::open(server.port())?;
    idle.ok("BEGIN", b'T')?;
    assert_eq!(engine.status()["active"].as_array().unwrap().len(), 1);
    //Bound this check even on systems where closing a cloned socket can
    //leave a read pending until the remote peer closes its side.
    let (tx, rx) = std::sync::mpsc::channel();
    let stop = thread::spawn(move || {
        drop(server);
        let _ = tx.send(());
    });
    rx.recv_timeout(Duration::from_secs(5))?;
    stop.join().unwrap();
    assert_eq!(engine.status()["active"], serde_json::json!([]));
    Ok(())
}

#[test]
fn extended_execute_is_not_an_implicit_commit_before_sync() -> Result<()> {
    let db = Fixture::new()?;
    let (mut writer, mut observer) = (db.client()?, db.client()?);
    writer.ok(DDL, b'I')?;
    writer.parse("add", "INSERT INTO items VALUES($1,'x',0)", &[20])?;
    writer.bind("a", "add", &[Some(b"7")], false, false)?;
    writer.execute("a", 0)?;
    writer.frame(b'H', &[])?;
    for expected in b"12C" {
        assert_eq!(writer.receive()?.0, *expected);
    }
    assert!(observer.ok("SELECT id FROM items", b'I')?.rows().is_empty());
    writer.bind("b", "add", &[Some(b"7")], false, false)?;
    writer.execute("b", 0)?;
    let failed = writer.sync(b'I')?;
    assert_eq!(failed.tags(), "2EZ");
    assert_eq!(failed.sqlstate(), "23505");
    assert!(observer.ok("SELECT id FROM items", b'I')?.rows().is_empty());
    writer.bind("c", "add", &[Some(b"8")], false, false)?;
    writer.execute("c", 0)?;
    assert_eq!(writer.sync(b'I')?.tags(), "2CZ");
    assert_eq!(
        observer.ok("SELECT id FROM items", b'I')?.rows(),
        [[Some("8")]]
    );
    Ok(())
}

#[test]
fn startup_rejects_unknown_protocol_and_missing_user() -> Result<()> {
    let db = Fixture::new()?;
    for payload in [
        b"\0\x02\0\0user\0analyst\0\0".as_slice(),
        b"\0\x03\0\0database\0test\0\0",
    ] {
        let mut c = Client::connect(db.server.port())?;
        c.0.write_all(&(payload.len() as i32 + 4).to_be_bytes())?;
        c.0.write_all(payload)?;
        let (tag, data) = c.receive()?;
        assert_eq!(tag, b'E');
        assert!(data.starts_with(b"SFATAL\0"));
    }
    db.released(0);
    db.client()?.ok(DDL, b'I')?;
    Ok(())
}

#[test]
fn infer_parameter_types_from_insert_columns_and_describe_empty_result() -> Result<()> {
    let db = Fixture::new()?;
    let mut c = db.client()?;
    c.ok(DDL, b'I')?;
    c.parse(
        "ins",
        "INSERT INTO items(label,id,price) VALUES($1,$2,$3)",
        &[],
    )?;
    c.frame(b'D', b"Sins\0")?;
    let r = c.sync(b'I')?;
    assert_eq!(r.tags(), "1tnZ");
    assert_eq!(
        r.first(b't'),
        [0, 3, 0, 0, 0, 25, 0, 0, 0, 20, 0, 0, 2, 189]
    );
    c.parse("read", "SELECT price,label FROM items WHERE id=$1", &[0])?;
    c.frame(b'D', b"Sread\0")?;
    c.bind("", "read", &[Some(b"1")], false, false)?;
    c.execute("", 0)?;
    let r = c.sync(b'I')?;
    assert_eq!(r.tags(), "1tT2CZ");
    assert_eq!(r.first(b't'), [0, 1, 0, 0, 0, 20]);
    assert_eq!(r.columns(), [("price", 701, 0), ("label", 25, 0)]);
    Ok(())
}

#[test]
fn partial_query_survives_a_read_poll_interval() -> Result<()> {
    let db = Fixture::new()?;
    let mut client = db.client()?;
    client.ok(DDL, b'I')?;
    let query = format!("{SEED}\0");
    client.0.write_all(b"Q")?;
    client
        .0
        .write_all(&(4 + query.len() as u32).to_be_bytes())?;
    let (start, rest) = query.as_bytes().split_at(16);
    client.0.write_all(start)?;
    //The same read must resume after the 200 ms shutdown poll.
    thread::sleep(Duration::from_millis(350));
    client.0.write_all(rest)?;
    assert_eq!(client.ready(b'I')?.first(b'C'), b"INSERT 0 3\0");
    Ok(())
}
