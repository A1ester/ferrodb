# FerroDB

FerroDB is an embedded relational database written in Rust. Run it inside an application, open a terminal shell, or start the offline SQL workbench. The same executor powers all three interfaces.

Each table stores its rows in a disk-backed B+ tree. Run a range query, inspect the leaves it can traverse, then compare the plan with a filter on a regular column.

![FerroDB Studio showing a three-level order index with linked leaves](docs/studio.png)

## Quick start

FerroDB uses Rust 2021. The repository pins Rust 1.99.0 for reproducible builds. Install Rust with rustup and a native linker for your platform. The first build downloads crate dependencies.

```sh
git clone https://github.com/A1ester/ferrodb.git
cd ferrodb
cargo build --release --locked
```

**Windows 10/11** — Double-click `target\release\ferrodb.exe`. You can also copy just that executable into a writable folder and launch it there.

**Linux** — Run `./target/release/ferrodb` in a terminal. On a machine without a graphical session, use `--cli` or `--no-browser`.

With no arguments, FerroDB opens or creates `ferrodb.db` beside the executable, binds to `127.0.0.1:8080` and opens your default browser. When the port is busy, it tries the next port. The terminal prints the selected URL. Keep the process running while you work. Press **Ctrl+C** in the terminal to checkpoint and exit.

HTML, CSS, JavaScript, icons and charts ship inside the binary. The workbench runs offline without a package manager, CDN or separate web server.

### Try a query

1. Choose **Load Sample DB** to create the [sample tables](examples/sample.sql). Loading again opens the existing orders without resetting edits. Conflicting table names stop the import.
2. Paste the query below and press **Ctrl+Enter**. The grid shows four orders and the status bar reports `INDEX_SCAN`.
3. Choose **Explain** to see the estimated work. Replace the predicate with `amount > 100` and compare the `SEQ_SCAN` plan.
4. Open **B+Tree Inspector** to pan, zoom and trace the dashed leaf links. In **Buffer Pool**, compare dirty frames and page writes before and after **Checkpoint**.

```sql
SELECT id, amount, status
FROM orders
WHERE id >= 4 AND id <= 7
ORDER BY amount DESC;
```

The schema explorer opens table previews. Studio also supports resizable panes and columns, multiple editor tabs, query snippets, result filtering, local history and light or dark themes. Query history is stored in your browser for each database path. Use **History → Clear** to remove it.

### Command line

```sh
cargo run --release -- --cli --db inventory.db --cache 64 --order 8
```

```sql
CREATE TABLE stock (id INT PRIMARY KEY, name TEXT, price FLOAT);
INSERT INTO stock VALUES (1, 'Keyboard', 119.00), (2, 'Stand', 69.50);
EXPLAIN SELECT name FROM stock WHERE id = 2;
SELECT * FROM stock WHERE id >= 1 AND id <= 2 ORDER BY price DESC;
```

End SQL with a semicolon. The shell also accepts `.tables`, `.schema stock`, `.checkpoint`, `.help` and `.quit`.

| Flag | Default | Effect |
| --- | --- | --- |
| `--cli` | off | Start the terminal shell |
| `--db FILE` | `ferrodb.db` beside executable | Use a specific file. Relative arguments start in the current directory |
| `--cache N` | 64 | Allocate 1–65,536 cache frames |
| `--order N` | 6 | Set the maximum child count for new trees, from 4 to 128 |
| `--port PORT` | 8080 | Select the first loopback port to try. Zero asks the OS to choose |
| `--no-browser` | off | Start Studio without opening a browser |

### Embed the engine

Add the repository as a local Cargo dependency, for example `ferrodb = { path = "../ferrodb" }`.

```rust
use ferrodb::sql::Database;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut db = Database::open("inventory.db", 64, 8)?;
    let result = db.execute("SHOW TABLES")?;
    println!("{:?}", result.rows);
    db.checkpoint()?;
    Ok(())
}
```

Use `execute_batch` for a script. Syntax is checked before execution. Each successful write statement commits separately, so a later runtime error preserves earlier successful statements. Embedded callers choose when to call `db.pool.persist()` for a recoverable journal or `db.checkpoint()` for a synchronized main file.

## SQL support

| Operation | Supported forms |
| --- | --- |
| Schema | `CREATE TABLE`, `DROP TABLE`, `SHOW TABLES`, `DESCRIBE` |
| Types | `INT` (signed 64-bit), `FLOAT` (finite 64-bit), `TEXT` (UTF-8). Exactly one integer primary key |
| Writes | `INSERT INTO … VALUES` with one or more complete rows, `UPDATE … SET` with literal assignments, `DELETE FROM` |
| Reads | `SELECT *` or a column list, optional `WHERE`, single-column `ORDER BY … ASC/DESC`, `LIMIT` |
| Predicates | `=`, `!=`, `<>`, `<`, `<=`, `>`, `>=`, parentheses, `AND`, `OR` |
| Plans | `EXPLAIN SELECT` reports estimated rows, cost and access path without running the scan |

Keywords and ASCII identifiers are case-insensitive. Enclose strings in single quotes and escape apostrophes by doubling them. The parser accepts line and block comments.

## Internals

```mermaid
flowchart TD
    Studio[Embedded web assets] --> HTTP[Axum on loopback]
    HTTP --> DB[Database]
    CLI[Terminal shell] --> DB
    API[Rust caller] --> DB
    DB --> SQL[Lexer / Parser / Planner / Executor]
    SQL --> Catalog[Catalog]
    SQL --> Index[Per-table B+ tree]
    Index --> Pool[LRU buffer pool]
    Catalog --> Pool
    Pool --> Pager[4096-byte pager]
    Pager --> Files[(Database and redo journal)]
```

Primary-key equality uses direct lookup. Bounded ranges descend once and follow the leaf chain. The executor checks residual predicates on every candidate. Each result includes plan type, rows visited, affected rows, page reads and elapsed time. See [architecture](docs/architecture.md) for the page layout, splitting, deletion, cache and recovery algorithms.

### Scope and durability

- A database file has one exclusive owner. Studio serializes access and publishes a redo journal before returning successful writes. The shell checkpoints each submitted script. For backup, checkpoint and close the database before copying the file. Keep any pending `.journal` beside its database during recovery.
- Studio binds only to loopback and checks browser origins. Local programs can access the service without credentials. Use it on a trusted machine. The HTTP request limit is 2 MiB.
- The engine supports single-table queries and statement rollback. Joins, secondary indexes, NULLs and multi-statement transactions are outside the current SQL subset. A serialized row may be up to 16 MiB. The executor materializes results in memory.

## Performance

| Rows | Insert + checkpoint (ms) | INDEX_SCAN (µs) | SEQ_SCAN (µs) | Scan / index |
| ---: | ---: | ---: | ---: | ---: |
| 1,000 | 13.09 | 9.53 | 222.38 | 23.35× |
| 10,000 | 85.45 | 17.62 | 2,879.21 | 163.42× |
| 50,000 | 406.23 | 39.42 | 15,323.21 | 388.73× |

Medians of three runs on Windows 11, release build, order 128 and 64 cache frames. Each lookup returns the same row using either its primary key or an unindexed copy. These figures describe the measured workload. [Benchmark methodology and individual runs](docs/benchmark.md) explain how to reproduce them.

## Development

```sh
rustup component add rustfmt clippy
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
cargo run --release --locked --example benchmark
```

The tests cover persistence, rollback, page corruption, ordered and shuffled inserts, tree balancing, query planning, CLI scripts and HTTP routes. The HTTP suite sends requests directly to the router without opening a port. A separate test briefly binds two loopback listeners to verify port fallback.

## License

[MIT](LICENSE)
