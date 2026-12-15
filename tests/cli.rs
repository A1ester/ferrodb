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
    Ok(())
}

#[test]
fn pipe_submits_unterminated_final_statement_and_recovers_from_errors() -> Result<()> {
    let dir = tempdir()?;
    let mut db = Database::open(dir.path().join("shell.db"), 3, 4)?;
    let text = shell(
        &mut db,
        "
.bad
CREATE TABLE tasks (id INT PRIMARY KEY); INSERT INTO tasks VALUES
(7);
SELECT malformed ;
SELECT id FROM tasks",
        false,
    )?;
    assert!(text.contains("Unknown command"));
    assert!(text.contains("Error:"));
    assert!(text.contains("id\n7\nSEQ_SCAN"));
    assert!(!text.contains("ferrodb>"));
    assert!(shell(&mut db, "SELECT 'incomplete", false)?.contains("unterminated string"));
    assert!(shell(&mut db, ".exit\nDROP TABLE tasks;\n", false)?.is_empty());
    assert_eq!(db.schema()[0]["rows"], 1);
    Ok(())
}

#[test]
fn batch_failure_checkpoints_earlier_statements() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("shell.db");
    let mut db = Database::open(&path, 3, 4)?;
    let text=shell(&mut db,"CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (5); INSERT INTO t VALUES (5); DROP TABLE t;\n",false)?;
    assert!(text.contains("duplicate primary key"));
    assert!(db.pool.stats().frames.iter().all(|f| !f.dirty));
    drop(db);
    let mut db = Database::open(&path, 3, 4)?;
    assert_eq!(db.execute("SELECT id FROM t")?.rows[0][0], 5);
    Ok(())
}
