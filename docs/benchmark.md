# Benchmark results

Measured on December 15, 2026 with the [release benchmark](../examples/benchmark.rs). The workbench runs the [same engine code](../src/benchmark.rs) in an isolated temporary database.

## Median times over three runs

| Rows | Insert + checkpoint (ms) | INDEX_SCAN (µs) | SEQ_SCAN (µs) | Scan / index |
| ---: | ---: | ---: | ---: | ---: |
| 1,000 | 13.09 | 9.53 | 222.38 | 23.35× |
| 10,000 | 85.45 | 17.62 | 2,879.21 | 163.42× |
| 50,000 | 406.23 | 39.42 | 15,323.21 | 388.73× |

The table takes the median of the three write times and the median of the three per-run means for each query plan. The ratio divides the unrounded median sequential time by the unrounded median indexed time. The Studio panel shows one run at a time.

## Workload

- **Host.** Windows 11 x86-64, build 26300. Intel Core 9 270H, 20 logical processors. Rust 1.99.0, MSVC target, Cargo release profile. Files use the host temporary directory.
- **Storage.** Each size starts with an empty file and one table. The pool has 64 frames of 4,096 bytes. The B+ tree order is 128. The schema creation checkpoint runs before timing begins.
- **Inserts.** IDs increase from 0 through N − 1. Each row stores the ID twice and a short label. Batches contain 500 rows. The timer includes SQL parsing, execution and one final checkpoint. It excludes generating SQL strings and setting up the database.
- **Probes.** Each pair selects the same label using the primary key and its unindexed copy. The key for pair `i` is `(7919 * i + 37) % N`. The order of the two plans alternates. Two warm-up pairs precede 16 timed pairs per size and run.
- **Validation.** Each pair must return one identical row. The harness checks that the primary-key search visits one row and the sequential search visits all N. An unexpected plan, count or result aborts the run.
- **Timing.** Query timings include parsing, planning and producing the result in memory. They exclude HTTP and browser rendering. The OS page cache stays enabled. These are warm, single-client point lookups.

```sql
CREATE TABLE events (id INT PRIMARY KEY, mirror INT, label TEXT);
SELECT label FROM events WHERE id = 37;
SELECT label FROM events WHERE mirror = 37;
```

## Individual runs

| Run | Rows | Insert + checkpoint (ms) | INDEX_SCAN (µs) | SEQ_SCAN (µs) | Scan / index |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 1,000 | 13.0947 | 9.5250 | 222.3813 | 23.35× |
| 1 | 10,000 | 88.1720 | 17.6188 | 2,822.3375 | 160.19× |
| 1 | 50,000 | 408.8757 | 42.5500 | 16,284.0563 | 382.70× |
| 2 | 1,000 | 15.1305 | 11.3312 | 261.5250 | 23.08× |
| 2 | 10,000 | 85.4536 | 16.7250 | 2,879.2063 | 172.15× |
| 2 | 50,000 | 406.2318 | 39.4187 | 15,323.2125 | 388.73× |
| 3 | 1,000 | 12.5143 | 7.1250 | 219.0063 | 30.74× |
| 3 | 10,000 | 77.5081 | 18.6438 | 3,005.2188 | 161.19× |
| 3 | 50,000 | 384.2274 | 35.9938 | 15,200.1125 | 422.30× |

## Reproduce

Run the following command three times from the repository root. Each invocation prints one JSON object per size with timings, the ratio, both scan counts and the number of measured pairs.

```sh
cargo run --locked --release --example benchmark
```

The sequential path walks the leaf chain and decodes every row. Primary-key lookup descends directly to a leaf. The difference grows with this dataset because each query matches just one row. Broad ranges, cold reads, other row sizes and different storage hardware can produce different ratios.
