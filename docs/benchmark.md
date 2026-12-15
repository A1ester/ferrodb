# FerroDB v0.2.0 benchmark

Measured on December 15, 2026. [The release example](../examples/benchmark.rs) and the Studio endpoint both use [the same harness](../src/benchmark.rs). The tables report engine timings on one machine.

## Three-run medians

| Rows | Insert + checkpoint (ms) | INDEX_SCAN (µs) | SEQ_SCAN (µs) | LIMIT 10 (µs) | All IDs (ms) |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1,000 | 32.05 | 22.16 | 513.87 | 39.12 | 0.70 |
| 10,000 | 297.92 | 39.22 | 6,812.61 | 53.70 | 9.07 |
| 50,000 | 1,533.37 | 73.74 | 41,719.70 | 90.06 | 55.63 |

The first pair of reads retrieves exactly one label by either the primary key or a copy of it in a regular column. The second pair requests different numbers of output rows. The limited query visits and returns 10 IDs at every size. The unrestricted one visits and returns N IDs. Its time includes building the larger result in memory.

| Rows | Index P50 / P95 (µs) | Sequential P50 / P95 (µs) | Sequential / index mean latency |
| ---: | ---: | ---: | ---: |
| 1,000 | 18.80 / 48.10 | 511.00 / 613.50 | 23.19× |
| 10,000 | 37.60 / 58.30 | 6,578.40 / 8,201.90 | 173.71× |
| 50,000 | 63.90 / 169.50 | 39,597.10 / 56,639.60 | 565.74× |

Each timing column is the median of three independent run summaries. The ratio divides the unrounded median of the sequential means by the unrounded median of the index means. Percentiles use nearest ranks 16 and 31 of 32 samples per run, then take the median of each statistic across runs. Studio reports one run.

## Workload

- Windows 11 x86-64 build 26300, Intel Core 9 270H with 20 logical processors, Rust 1.99.0 MSVC release profile. Each run uses a fresh database on the host temporary volume, a 64-frame buffer pool, 4,096-byte pages and order 128. Studio defaults to order 6 for newly created user tables.
- The write timer starts after schema creation, its checkpoint and generation of SQL strings. Ascending keys run from 0 through N − 1. Each 500-row statement commits separately and synchronizes the WAL. The timer covers parsing, execution, automatic maintenance and a final manual checkpoint.
- Each read pair has two warm-ups and 32 measured repetitions, alternating which query comes first. Point keys use `(7919 * i + 37) % N` for zero-based pair index i including warm-ups. The harness checks the actual plan, the expected label, identical rows, and scan counts of 1 and N. The LIMIT pair also checks output length, boundary values and scan counts.
- Read timers cover `Database::execute`, including parsing, planning, execution and result construction. They exclude transport, browser work and assertions. The process and OS caches stay enabled with no cache reset between probes. The input distribution is deterministic and there is a single client.
- These are warm-workload measurements. Large ratios reflect a selective query on a clustered primary key. Cold reads, concurrent clients, random writes, broad ranges and larger records need separate measurements. Earlier versions used different commit and measurement policies.

```sql
CREATE TABLE events (id INT PRIMARY KEY, mirror INT, label TEXT);
SELECT label FROM events WHERE id = 37;
SELECT label FROM events WHERE mirror = 37;
SELECT id FROM events LIMIT 10;
SELECT id FROM events;
```

## Individual runs

Write times are in milliseconds. Every other time in this table is in microseconds. I and S denote the primary-key and sequential probes.

| Run | Rows | Write | I mean | S mean | I P50 | I P95 | S P50 | S P95 | LIMIT 10 | All IDs |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 1,000 | 32.0460 | 22.1625 | 513.8688 | 18.8000 | 52.0000 | 511.0000 | 579.7000 | 25.8969 | 703.5375 |
| 1 | 10,000 | 279.8439 | 37.9125 | 6,431.5813 | 37.6000 | 57.6000 | 6,268.4000 | 7,287.9000 | 53.6969 | 9,072.1188 |
| 1 | 50,000 | 1,533.3718 | 68.4188 | 41,719.7000 | 59.8000 | 131.8000 | 39,597.1000 | 54,349.8000 | 76.3219 | 54,465.6094 |
| 2 | 1,000 | 32.4353 | 22.4688 | 568.7281 | 20.1000 | 31.9000 | 532.8000 | 718.5000 | 39.1219 | 824.3344 |
| 2 | 10,000 | 306.9717 | 39.2188 | 6,812.6063 | 35.8000 | 58.3000 | 6,578.4000 | 8,201.9000 | 49.3625 | 8,446.1906 |
| 2 | 50,000 | 1,528.9786 | 73.7438 | 41,227.4406 | 68.1000 | 169.5000 | 38,453.9000 | 57,551.3000 | 90.4031 | 55,630.6625 |
| 3 | 1,000 | 31.0493 | 21.5156 | 512.3156 | 17.8000 | 48.1000 | 503.9000 | 613.5000 | 43.2875 | 695.1781 |
| 3 | 10,000 | 297.9189 | 44.7125 | 8,455.1281 | 41.4000 | 83.9000 | 7,734.9000 | 12,619.3000 | 62.6531 | 9,415.9844 |
| 3 | 50,000 | 1,566.9423 | 74.0438 | 43,503.8031 | 63.9000 | 207.9000 | 41,708.9000 | 56,639.6000 | 90.0594 | 59,610.0063 |

## Reproduce

Run the following command three times from the repository root. Each invocation emits one JSON object per size with timings, percentiles, plan ratio and observed scan counts.

```sh
cargo run --release --locked --example benchmark
```
