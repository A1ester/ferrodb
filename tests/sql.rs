use anyhow::Result;
use ferrodb::sql::Database;
use serde_json::json;
use tempfile::{tempdir, TempDir};

fn database() -> Result<(Database, TempDir)> {
    let dir = tempdir()?;
    let mut db = Database::open(dir.path().join("sample.db"), 4, 4)?;
    db.execute_batch(
        "
        CrEaTe TaBlE Items (id INT PRIMARY KEY, name TEXT, price FLOAT, qty INT);
        INSERT INTO Items VALUES
          (1, 'pear',  3.5, 5), (2, 'apple', 1, 8),
          (3, 'plum', 1.25, 5), (4, 'melon', 2e1, 0),
          (5, 'lime',   .5, 8), (6, 'kiwi', 3.5, 7);
    ",
    )?;
    Ok((db, dir))
}

#[test]
fn catalog_and_ddl_roundtrip() -> Result<()> {
    let (mut db, dir) = database()?;
    db.execute("CREATE TABLE notes (title TEXT, num INT PRIMARY KEY)")?;
    db.execute("INSERT INTO notes VALUES ('spring', -2)")?;
    assert_eq!(
        json!(db.execute("SHOW TABLES")?.rows),
        json!([["Items", 6], ["notes", 1]])
    );
    assert_eq!(
        json!(db.execute("describe NOTES;")?.rows),
        json!([["title", "TEXT", false, false], ["num", "INT", true, true]])
    );
    let schema = db.schema();
    assert_eq!(
        schema[1]["columns"][1],
        json!({"name":"num","kind":"INT","primary":true,"not_null":true})
    );
    let first_tree = db.inspect("items")?;
    assert!(first_tree["levels"].as_array().unwrap().len() > 1);
    db.checkpoint()?;
    drop(db);
    let mut db = Database::open(dir.path().join("sample.db"), 3, 64)?;
    assert_eq!(db.schema(), schema);
    assert_eq!(db.inspect("Items")?, first_tree);
    let rows = db.execute("SELECT title FROM notes WHERE num = -2;")?;
    assert_eq!(json!(rows.rows), json!([["spring"]]));
    db.execute("DROP TABLE Items;")?;
    assert!(db.inspect("items").is_err());
    drop(db);
    let mut db = Database::open(dir.path().join("sample.db"), 3, 64)?;
    assert_eq!(
        json!(db.execute("SHOW TABLES")?.rows),
        json!([["notes", 1]])
    );
    assert!(db.execute("SELECT * FROM items").is_err());
    Ok(())
}

#[test]
fn unicode_quotes_comments_and_floats() -> Result<()> {
    let dir = tempdir()?;
    let mut db = Database::open(dir.path().join("text.db"), 3, 4)?;
    let results = db.execute_batch(
        "
        -- single line ; comment
        CREATE TABLE café (id INT PRIMARY KEY, note TEXT, value FLOAT);
        /* block ; comment */ INSERT INTO café VALUES
           (-3, 'It''s; 雪 -- /* ok */', -.125e+2), (+2, '', +3.25);;
        SELECT note, value FROM café ORDER BY id ASC; -- end
    ",
    )?;
    assert_eq!(results.len(), 3);
    assert_eq!(results[1].affected, 2);
    assert_eq!(
        json!(results[2].rows),
        json!([["It's; 雪 -- /* ok */", -12.5], ["", 3.25]])
    );
    Ok(())
}

#[test]
fn order_limit_projection_and_stats() -> Result<()> {
    let (mut db, _dir) = database()?;
    let result = db.execute("select NAME, PRICE from items order BY qty desc limit 3")?;
    assert_eq!(result.plan, "SEQ_SCAN");
    assert_eq!(result.scanned_rows, 6);
    assert_eq!(result.table.as_deref(), Some("Items"));
    assert_eq!(result.columns, ["name", "price"]);
    assert_eq!(
        json!(result.rows),
        json!([["apple", 1.0], ["lime", 0.5], ["kiwi", 3.5]])
    );
    assert!((result.elapsed_ms * 1000.0 - result.elapsed_us as f64).abs() <= 1.0);
    assert_eq!(db.execute("select * from items limit 0")?.scanned_rows, 0);
    assert_eq!(
        json!(
            db.execute("select id from items where name < 'kiwi' order by price asc")?
                .rows
        ),
        json!([[2]])
    );
    Ok(())
}

#[test]
fn primary_key_range_and_residual_predicates() -> Result<()> {
    let (mut db, _dir) = database()?;
    let single = db.execute("SELECT * FROM Items WHERE id=3")?;
    assert_eq!(single.plan, "INDEX_SCAN");
    assert_eq!(single.scanned_rows, 1);
    assert_eq!(json!(single.rows), json!([[3, "plum", 1.25, 5]]));
    let empty = db.execute("SELECT * FROM Items WHERE id=100")?;
    assert_eq!(empty.scanned_rows, 0);
    let range = db.execute("SELECT id FROM items WHERE id > 1 AND id <= 5 AND qty != 0")?;
    assert_eq!(range.plan, "INDEX_SCAN");
    assert_eq!(range.scanned_rows, 4);
    assert_eq!(json!(range.rows), json!([[2], [3], [5]]));
    let contradiction = db.execute("SELECT id FROM items WHERE id >= 4 AND id < 3")?;
    assert!(contradiction.rows.is_empty());
    assert_eq!(contradiction.scanned_rows, 0);
    assert_eq!(contradiction.page_reads, 0);
    Ok(())
}

#[test]
fn disjunctions_and_precedence_preserve_all_matches() -> Result<()> {
    let (mut db, _dir) = database()?;
    let mixed = db.execute("SELECT id FROM items WHERE id = 1 OR qty >= 7 AND price < 3")?;
    assert_eq!(mixed.plan, "SEQ_SCAN");
    assert_eq!(mixed.scanned_rows, 6);
    assert_eq!(json!(mixed.rows), json!([[1], [2], [5]]));
    let parentheses =
        db.execute("SELECT id FROM items WHERE (id = 1 OR qty >= 7) AND price < 3")?;
    assert_eq!(json!(parentheses.rows), json!([[2], [5]]));
    let combined = db.execute(
        "SELECT id FROM items WHERE (id < 3 OR id >= 5) AND (id <= 2 OR id = 5 OR id = 5)",
    )?;
    assert_eq!(combined.plan, "INDEX_SCAN");
    assert_eq!(combined.scanned_rows, 3);
    assert_eq!(json!(combined.rows), json!([[1], [2], [5]]));
    let overlap = db.execute("SELECT id FROM items WHERE id <= 3 OR id >= 2")?;
    assert_eq!(overlap.scanned_rows, 6);
    assert_eq!(overlap.rows.len(), 6);
    Ok(())
}

#[test]
fn explain_binds_columns_without_visiting_any_pages() -> Result<()> {
    let (mut db, _dir) = database()?;
    let before = db.pool.stats();
    let index =
        db.execute("EXPLAIN SELECT name FROM items WHERE id=6 ORDER BY qty DESC LIMIT 1;")?;
    let seq = db.execute("EXPLAIN SELECT name FROM items WHERE qty=6;")?;
    assert_eq!(index.plan, "INDEX_SCAN");
    assert_eq!(seq.plan, "SEQ_SCAN");
    assert!(index.estimated_cost > 0.0 && index.estimated_cost < seq.estimated_cost);
    assert_eq!(index.rows[0][0], "INDEX_SCAN");
    assert_eq!(seq.rows[0][0], "SEQ_SCAN");
    assert_eq!(index.scanned_rows + seq.scanned_rows, 0);
    assert_eq!(index.page_reads + seq.page_reads, 0);
    assert!(db.execute("EXPLAIN SELECT invalid FROM items").is_err());
    let after = db.pool.stats();
    assert_eq!((before.hits, before.misses), (after.hits, after.misses));
    Ok(())
}

#[test]
fn writes_match_predicates_and_move_primary_key() -> Result<()> {
    let (mut db, dir) = database()?;
    let change = db.execute("UPDATE items SET price = 4, qty = -2 WHERE price >= 3.5")?;
    assert_eq!(change.plan, "SEQ_SCAN");
    assert_eq!(change.affected, 3);
    let moved = db.execute("UPDATE items SET id = 10, name = 'renamed' WHERE id = 2")?;
    assert_eq!(moved.plan, "INDEX_SCAN");
    assert_eq!(moved.affected, 1);
    assert!(db
        .execute("SELECT * FROM items WHERE id=2")?
        .rows
        .is_empty());
    assert_eq!(
        json!(db.execute("SELECT name FROM items WHERE id=10")?.rows),
        json!([["renamed"]])
    );
    let removed = db.execute("DELETE FROM items WHERE id < 6 AND qty < 0")?;
    assert_eq!(removed.affected, 2);
    assert_eq!(removed.scanned_rows, 4);
    assert_eq!(db.schema()[0]["rows"], 4);
    db.checkpoint()?;
    drop(db);
    let mut db = Database::open(dir.path().join("sample.db"), 2, 4)?;
    let data = db.execute("SELECT id FROM items ORDER BY id DESC")?;
    assert_eq!(json!(data.rows), json!([[10], [6], [5], [3]]));
    assert_eq!(db.execute("UPDATE items SET qty=0")?.affected, 4);
    assert_eq!(db.execute("DELETE FROM items")?.affected, 4);
    assert_eq!(db.schema()[0]["rows"], 0);
    assert!(db.execute("SELECT * FROM items")?.rows.is_empty());
    db.execute("INSERT INTO items VALUES (1,'new',0,0)")?;
    assert_eq!(db.inspect("items")?["levels"][0][0]["keys"], json!([1]));
    Ok(())
}

#[test]
fn invalid_types_constraints_and_syntax_leave_state_intact() -> Result<()> {
    let (mut db, _dir) = database()?;
    let original = db.execute("SELECT * FROM items")?.rows;
    let schema = db.schema();
    for invalid in [
        "",
        ";",
        "-- nothing",
        "ROLLBACK",
        "SHOW items",
        "DESCRIBE unknown",
        "CREATE TABLE bad ()",
        "CREATE TABLE bad (a INT)",
        "CREATE TABLE bad (a TEXT PRIMARY KEY)",
        "CREATE TABLE bad (a INT PRIMARY KEY, b INT PRIMARY KEY)",
        "CREATE TABLE bad (a INT PRIMARY KEY, A INT)",
        "CREATE TABLE bad (a INT PRIMARY KEY, b DATE)",
        "CREATE TABLE ITEMS (a INT PRIMARY KEY)",
        "DROP TABLE unknown",
        "INSERT INTO items VALUES (1,'duplicate',0,0)",
        "INSERT INTO items VALUES (9,1,1,1)",
        "INSERT INTO items VALUES (9,'short',0)",
        "INSERT INTO items VALUES (9,'bad float',1e999,0)",
        "INSERT INTO items VALUES (9.25,'bad key',0,1)",
        "INSERT INTO items VALUES (9223372036854775808,'overflow',0,1)",
        "INSERT INTO items VALUES (8,'unterminated,0,0)",
        "/* open",
        "SELECT * FROM missing",
        "SELECT typo FROM items",
        "SELECT * FROM items WHERE qty < 'text'",
        "SELECT * FROM items WHERE unknown = 1",
        "SELECT * FROM items WHERE id == 2",
        "SELECT * FROM items ORDER BY bad",
        "SELECT * FROM items limit -1",
        "SELECT * FROM items WHERE (id=2",
        "SELECT * FROM items @",
        "SELECT * FROM items LIMIT 1.5",
        "SELECT * FROM items WHERE id=1 trailing",
        "UPDATE items SET qty = 'text'",
        "UPDATE items SET price = 3, PRICE=4",
        "UPDATE items SET bad=2",
        "UPDATE items SET id=2 WHERE id=3",
        "UPDATE items SET id=11",
        "DELETE FROM items WHERE id",
        "EXPLAIN DELETE FROM items",
        "DELETE FROM items; DROP TABLE items",
    ] {
        assert!(
            db.execute(invalid).is_err(),
            "unexpected success: {invalid}"
        );
    }
    assert_eq!(db.execute("SELECT * FROM items")?.rows, original);
    assert_eq!(db.schema(), schema);
    Ok(())
}

#[test]
fn batch_syntax_is_checked_before_mutation_and_runtime_is_per_statement() -> Result<()> {
    let (mut db, _dir) = database()?;
    assert!(db.execute_batch("DELETE FROM items; NOT SQL").is_err());
    assert_eq!(db.schema()[0]["rows"], 6);
    assert!(db.execute_batch("DELETE FROM items WHERE id=1; INSERT INTO items VALUES (2,'oops',0,0); DELETE FROM items").is_err());
    assert_eq!(db.schema()[0]["rows"], 5);
    Ok(())
}

#[test]
fn failed_multi_row_write_restores_root_payloads_and_catalog_after_eviction() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("atomic.db");
    let mut db = Database::open(&path, 1, 4)?;
    db.execute("CREATE TABLE logs (k INT PRIMARY KEY, note TEXT)")?;
    db.execute("INSERT INTO logs VALUES (0,'original')")?;
    let initial = db.inspect("logs")?;
    let initial_pages = db.pool.header().pages;
    let payload = "x".repeat(5000);
    let rows = (1..40)
        .map(|k| format!("({k},'{payload}')"))
        .collect::<Vec<_>>()
        .join(",");
    assert!(db
        .execute(&format!("INSERT INTO logs VALUES {rows},(0,'duplicate')"))
        .is_err());
    assert_eq!(db.inspect("logs")?, initial);
    assert_eq!(db.pool.header().pages, initial_pages);
    assert_eq!(db.schema()[0]["rows"], 1);
    db.execute(&format!("INSERT INTO logs VALUES (20,'{payload}')"))?;
    db.checkpoint()?;
    drop(db);
    let mut db = Database::open(&path, 2, 16)?;
    assert_eq!(
        json!(db.execute("SELECT * FROM logs")?.rows),
        json!([[0, "original"], [20, payload]])
    );
    Ok(())
}

#[test]
fn int_extremes_and_float_signed_zero() -> Result<()> {
    let (mut db, _dir) = database()?;
    db.execute("CREATE TABLE edge (k INT PRIMARY KEY, f FLOAT)")?;
    db.execute("INSERT INTO edge VALUES (-9223372036854775808,-0.0),(9223372036854775807,+0.0)")?;
    for term in ["k < -9223372036854775808", "k > 9223372036854775807"] {
        assert_eq!(
            db.execute(&format!("SELECT * FROM edge WHERE {term}"))?
                .scanned_rows,
            0
        );
    }
    let rows = db.execute(
        "SELECT k FROM edge WHERE k >= -9223372036854775808 AND k <= 9223372036854775807 AND f=0",
    )?;
    assert_eq!(json!(rows.rows), json!([[i64::MIN], [i64::MAX]]));
    Ok(())
}

#[test]
fn deep_nesting_is_bounded_and_long_conjunctions_are_flat() -> Result<()> {
    let (mut db, _dir) = database()?;
    let nested = format!(
        "SELECT * FROM items WHERE {}id=2{}",
        "(".repeat(64),
        ")".repeat(64)
    );
    assert!(db.execute(&nested).is_err());
    let clauses = vec!["id>=4"; 3000].join(" AND ");
    assert_eq!(
        db.execute(&format!("SELECT * FROM items WHERE {clauses}"))?
            .rows
            .len(),
        3
    );
    Ok(())
}

#[test]
fn explicit_transaction_errors_restore_ddl_and_rows_even_across_calls() -> Result<()> {
    let (mut db, _dir) = database()?;
    let schema = db.schema();
    let rows = db.execute("SELECT * FROM items")?.rows;
    for invalid in [
        "SELECT FROM",
        "DROP TABLE missing",
        "SELECT unknown FROM items",
        "BEGIN",
        "CHECKPOINT",
        "INSERT INTO items VALUES(1,'duplicate',1,1)",
    ] {
        db.execute_batch(
            "BEGIN; DELETE FROM items WHERE id=6; CREATE TABLE extra(k INT PRIMARY KEY)",
        )?;
        assert!(db.in_transaction());
        assert_eq!(db.execute("SELECT id FROM items")?.rows.len(), 5);
        assert!(db.execute(invalid).is_err(), "{invalid}");
        assert!(!db.in_transaction());
        assert!(db.execute("COMMIT").is_err());
        assert_eq!(db.schema(), schema);
        assert_eq!(db.execute("SELECT * FROM items")?.rows, rows);
    }
    Ok(())
}

#[test]
fn metadata_reads_bypass_the_cache_and_suggest_the_real_next_key() -> Result<()> {
    let (mut db, _dir) = database()?;
    db.execute("DELETE FROM items WHERE id=4")?;
    let visits = db.pool.page_visits();
    assert_eq!(db.next_key("items")?, 7);
    assert_eq!(db.schema()[0]["order"], 4);
    db.inspect("items")?;
    assert_eq!(db.pool.page_visits(), visits);
    db.execute_batch("BEGIN; INSERT INTO items VALUES (9223372036854775807,'max',1,1)")?;
    assert!(db.next_key("items").is_err());
    db.execute("ROLLBACK")?;
    assert_eq!(db.next_key("items")?, 7);
    Ok(())
}
