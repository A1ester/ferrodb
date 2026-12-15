# FerroDB

FerroDB is an embedded relational database written in Rust. Run it inside an application, open a terminal shell, or start the offline SQL workbench. The same executor powers all three interfaces.

**v0.2.0** adds multi-statement transactions, incremental write-ahead logging, streaming queries and `EXPLAIN ANALYZE`. Follow a query through the B+ tree, inspect its 4 KiB pages and watch transactions reach the WAL.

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

### Opening a v0.1 database

The file format changed in v0.2. Close the old server after a successful checkpoint. Back up the file and keep any pending `.journal` with it. If a journal remains, use v0.1 to finish recovery first. From a directory containing the new executable and your old database, run the following commands (use `./ferrodb` on Linux).

```powershell
.\ferrodb.exe --upgrade-v1 inventory.db
.\ferrodb.exe --db inventory.db.v2.db
```

The converter validates the v1 header and file length, assigns a fresh database identity and copies pages to a new file. It leaves the original untouched and refuses to overwrite an existing destination. Keep the original until you have checked the copy. A regular open rejects v1 files and foreign WALs.

### Try a query

1. Choose **Load Sample DB** to create the [sample tables](examples/sample.sql). Loading again opens the existing orders without resetting edits. Conflicting table names stop the import.
2. Paste the query below and press **Ctrl+Enter**. The grid shows four orders and the status bar reports `INDEX_SCAN`.
3. Choose **Explain** to see the estimated work. Replace the predicate with `amount > 100` and compare the `SEQ_SCAN` plan.
4. Open **B+Tree Inspector** to see the pages visited. Search for a key or a page such as `P7`. Click a node or an occupied **Buffer Pool** frame to inspect its header, fields, hex and ASCII. Inspection bypasses cache admission and counters.

```sql
SELECT id, amount, status
FROM orders
WHERE id >= 4 AND id <= 7
ORDER BY amount DESC;
```

Run the following statements one at a time. Check **Execution Plan** for actual row counts and cumulative operator timings. In **Transactions / WAL**, observe the active writer and compare the LSN and WAL size before and after a checkpoint.

```sql
EXPLAIN ANALYZE SELECT * FROM orders ORDER BY id ASC LIMIT 10;
BEGIN TRANSACTION;
UPDATE orders SET status = 'Review' WHERE id = 1;
SELECT * FROM orders WHERE id = 1;
ROLLBACK;
CHECKPOINT;
```

Editor tabs keep independent output and error state. Tabs in one Studio window share its transaction. The schema explorer opens table previews. Studio also supports resizable panes and columns, multiple editor tabs, query snippets, result filtering, local history and light or dark themes. Query history is stored in your browser for each database path. Use **History → Clear** to remove it.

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

End SQL with a semicolon. Piped input stops at the first error with a nonzero status. Closing the shell with an active transaction rolls it back. The shell also accepts `.tables`, `.schema stock`, `.checkpoint`, `.help` and `.quit`.

| Flag | Default | Effect |
| --- | --- | --- |
| `--upgrade-v1 FILE` | off | Write a new v2 copy to `FILE.v2.db` and exit |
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

Use `execute_batch` for a script. The parser checks the full script first. Outside an explicit transaction each successful write commits separately. Within a transaction a SQL error aborts the entire transaction. `COMMIT` syncs the WAL. `db.checkpoint()` copies committed changes to the main file.

## SQL support

| Operation | Supported forms |
| --- | --- |
| Schema | `CREATE TABLE`, `DROP TABLE`, `SHOW TABLES`, `DESCRIBE` |
| Types | `INT` (signed 64-bit), `FLOAT` (finite 64-bit), `TEXT` (UTF-8). Exactly one integer primary key |
| Writes | `INSERT INTO … VALUES` with one or more complete rows, `UPDATE … SET` with literal assignments, `DELETE FROM` |
| Reads | `SELECT *` or a column list, optional `WHERE`, single-column `ORDER BY … ASC/DESC`, `LIMIT` |
| Predicates | `=`, `!=`, `<>`, `<`, `<=`, `>`, `>=`, parentheses, `AND`, `OR` |
| Transactions | `BEGIN [TRANSACTION]`, `COMMIT`, `ROLLBACK`, `CHECKPOINT` |
| Plans | `EXPLAIN SELECT` estimates work without executing. `EXPLAIN ANALYZE SELECT` executes and measures the operator tree |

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
    Pager --> WAL[Append and sync WAL]
    WAL --> Checkpoint[Validate and checkpoint]
    Checkpoint --> Files[(Database file)]
```

The planner compares estimated index and sequential costs. A primary-key probe uses direct lookup and ranges follow linked leaves. A pull cursor stops at the requested number of matches when no sort is required. Ascending primary-key order reuses the tree order. Other ordered queries with a limit use a bounded heap. The executor checks residual predicates on every candidate. Each result includes plan type, rows visited, affected rows, page reads and elapsed time. See [architecture](docs/architecture.md) for the page layout, splitting, deletion, cache and recovery algorithms.

### Scope and durability

- A database file has one exclusive owner. Studio serializes operations and reserves an explicit transaction for its session. After ten minutes of inactivity, the next database request rolls back the idle transaction. Monitoring alone does not renew the lease.
- A write transaction appends changed pages once and syncs its commit record. Checkpoints run automatically at 8 MiB of WAL or 1,024 distinct committed dirty pages. Checkpoint and close the database before copying it. During recovery keep `FILE.wal` with its matching `FILE`.
- A rollback or publication failure fences the database. Stop the process, preserve both files, resolve the I/O error and reopen. Check committed state before retrying an uncertain commit. A damaged header or complete WAL frame stops recovery. [Recovery details](docs/architecture.md) describe the failure boundaries.
- Studio binds only to loopback and checks browser origins. Local programs can access the service without credentials. Use it on a trusted machine. The HTTP request limit is 2 MiB.
- SQL supports a single table per query. Secondary indexes, joins, aggregation, NULLs and concurrent writers are outside this release. Rows can occupy up to 16 MiB. Returned results, unrestricted sorts and the key list for a mass update or deletion can consume memory beyond the buffer pool.

## Performance

| Rows | Insert + checkpoint (ms) | INDEX_SCAN (µs) | SEQ_SCAN (µs) | LIMIT 10 (µs) | All IDs (ms) |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1,000 | 32.05 | 22.16 | 513.87 | 39.12 | 0.70 |
| 10,000 | 297.92 | 39.22 | 6,812.61 | 53.70 | 9.07 |
| 50,000 | 1,533.37 | 73.74 | 41,719.70 | 90.06 | 55.63 |

These are medians of three Windows 11 release runs with order 128 and 64 cache frames. Point probes select the same label using the primary key or a regular column. The last two columns compare returning ten IDs to returning every ID. At all three sizes the limited scan visits ten rows. The [benchmark notes](docs/benchmark.md) include P50/P95, raw runs and measurement boundaries.

## Development

```sh
rustup component add rustfmt clippy
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
cargo run --release --locked --example benchmark
```

The tests cover process exit before checkpoint, foreign WALs, partial writes, CRC failures, rollback I/O faults, early scan termination, ordered and shuffled inserts, tree balancing, query planning, CLI scripts and HTTP routes. The HTTP suite sends requests directly to the router without opening a port. A separate test briefly binds two loopback listeners to verify port fallback.

## License

[MIT](LICENSE)
