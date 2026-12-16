use anyhow::Result;
use ferrodb::{cli::run_with_io, sql::Database};
use tempfile::tempdir;

fn shell(db: &mut Database, text: &str, interactive: bool) -> Result<String> {
    let mut output = Vec::new();
    run_with_io(db, text.as_bytes(), &mut output, interactive)?;
    Ok(String::from_utf8(output)?)
}

#[test]
fn interactive_commands_and_multiline_sql() -> Result<()> {
    let dir = tempdir()?;
    let mut db = Database::open(dir.path().join("shell.db"), 3, 4)?;
    let text = shell(
        &mut db,
        "
.help
-- comment only ;
CREATE TABLE books (
    id INT PRIMARY KEY, title TEXT);
INSERT INTO books VALUES (4,'Alice''s;
.quit
book'); /* comment containing ;
and another line */
.tables
.schema books
SELECT title FROM books WHERE id=4; -- final ;
.checkpoint
.quit
DELETE FROM books;
",
        true,
    )?;
    assert!(text.contains("ferrodb> ") && text.contains("... "));
    assert!(text.contains(".schema TABLE"));
    assert!(text.contains("books | 1"));
    assert!(text.contains("id | INT | true"));
    assert!(text.contains("Alice's;\n.quit\nbook"));
    assert!(text.contains("INDEX_SCAN  rows=1  affected=0  scanned=1  reads="));
    assert!(text.contains("Checkpoint complete"));
    assert!(!text.contains("Error:"));
    assert_eq!(db.schema()[0]["rows"], 1);
    let plan = shell(
        &mut db,
        "EXPLAIN ANALYZE SELECT id FROM books LIMIT 1;",
        false,
    )?;
    assert!(plan.contains("\nLimit  estimated=1  actual=1  pages="));
    assert!(plan.contains("\n  Project  estimated=1"));
    assert!(plan.contains("\n    SEQ_SCAN  estimated=1"));
    Ok(())
}

#[test]
fn pipe_accepts_final_statement_and_stops_at_first_error() -> Result<()> {
    let dir = tempdir()?;
    let mut db = Database::open(dir.path().join("shell.db"), 3, 4)?;
    let text = shell(
        &mut db,
        "
CREATE TABLE tasks (id INT PRIMARY KEY); INSERT INTO tasks VALUES
(7);
SELECT id FROM tasks",
        false,
    )?;
    assert!(text.contains("id\n7\nSEQ_SCAN"));
    assert!(!text.contains("ferrodb>"));
    assert!(shell(&mut db, ".bad\n", false)
        .unwrap_err()
        .to_string()
        .contains("Unknown command"));
    assert!(shell(&mut db, "SELECT malformed ;\nDROP TABLE tasks;", false).is_err());
    assert!(shell(&mut db, "SELECT 'incomplete", false)
        .unwrap_err()
        .to_string()
        .contains("unterminated string"));
    let text = shell(
        &mut db,
        ".bad\nSELECT malformed ;\nSELECT id FROM tasks;",
        true,
    )?;
    assert!(text.contains("Unknown command"));
    assert!(text.contains("Error:"));
    assert!(text.contains("id\n7\nSEQ_SCAN"));
    assert!(shell(&mut db, ".exit\nDROP TABLE tasks;\n", false)?.is_empty());
    assert_eq!(db.schema()[0]["rows"], 1);
    Ok(())
}

#[test]
fn batch_failure_keeps_earlier_autocommits() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("shell.db");
    let mut db = Database::open(&path, 3, 4)?;
    let text=shell(&mut db,"CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (5); INSERT INTO t VALUES (5); DROP TABLE t;\n",false).unwrap_err().to_string();
    assert!(text.contains("duplicate primary key"));
    assert!(!db.in_transaction());
    drop(db);
    let mut db = Database::open(&path, 3, 4)?;
    assert_eq!(db.execute("SELECT id FROM t")?.rows[0][0], 5);
    Ok(())
}

#[test]
fn open_transaction_is_rolled_back_on_eof_or_quit() -> Result<()> {
    let dir = tempdir()?;
    let mut db = Database::open(dir.path().join("shell.db"), 3, 4)?;
    shell(&mut db, "CREATE TABLE t (id INT PRIMARY KEY);", false)?;
    let input = "BEGIN;\nINSERT INTO t VALUES (7);\n";
    assert!(shell(&mut db, input, false).is_err());
    assert!(!db.in_transaction());
    assert!(shell(&mut db, &format!("{input}.quit\n"), true)?.contains("rolled back"));
    assert_eq!(db.schema()[0]["rows"], 0);
    shell(&mut db, &format!("{input}COMMIT;\n"), false)?;
    assert_eq!(db.schema()[0]["rows"], 1);
    Ok(())
}

#[test]
fn script_returns_nonzero_exit_code_and_stops_on_sql_failure() -> Result<()> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let dir = tempdir()?;
    let path = dir.path().join("pipe.db");
    let mut child = Command::new(env!("CARGO_BIN_EXE_ferrodb"))
        .args(["--cli", "--db"])
        .arg(&path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(
        b"CREATE TABLE t (id INT PRIMARY KEY);\nBEGIN;\nINSERT INTO t VALUES (42);\nINSERT INTO t VALUES (42);\nDROP TABLE t;\n"
    )?;
    let output = child.wait_with_output()?;
    assert!(!output.status.success());
    assert!(String::from_utf8(output.stderr)?.contains("duplicate primary key"));
    let mut db = Database::open(path, 3, 4)?;
    assert!(db.execute("SELECT * FROM t")?.rows.is_empty());
    Ok(())
}

#[test]
fn pg_listener_is_opt_in_and_never_moves_to_another_port() -> Result<()> {
    use std::process::Command;
    let dir = tempdir()?;
    let file = dir.path().join("port.db");
    for args in [
        &["--pg-port", "bad"][..],
        &["--pg-port", "65536"],
        &["--cli", "--pg-port", "0"],
        &["--pg-port", "-3"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_ferrodb"))
            .arg("--db")
            .arg(&file)
            .args(args)
            .output()?;
        assert!(!out.status.success());
        assert!(!file.exists());
    }
    let socket = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let out = Command::new(env!("CARGO_BIN_EXE_ferrodb"))
        .arg("--db")
        .arg(&file)
        .args([
            "--no-browser",
            "--pg-port",
            &socket.local_addr()?.port().to_string(),
        ])
        .output()?;
    assert!(!out.status.success());
    assert!(String::from_utf8(out.stderr)?.contains("cannot listen on PostgreSQL port"));
    Ok(())
}
