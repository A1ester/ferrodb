# FerroDB architecture

Each table has one clustered B+ tree. Its leaves hold complete rows or links to overflow pages, eliminating a separate heap lookup.

```text
CLI / local HTTP studio
          |
       Database
          |
  lexer -> parser -> bound predicate -> executor
                         |                 |
                       catalog       one B+ tree per table
                         |                 |
                         +---- BufferPool -+---- private spill file
                                   |
                                 Pager
                                   |
                         database + redo journal
```

The pager holds an exclusive file lock until close. A second open fails while that lock is held. The studio shares a single database behind a mutex.

## File format version 1

Pages are 4,096 bytes. A `PageId(u32)` maps to byte offset `u64::from(id) * 4096`. The pager owns page zero. Other pages use zero as the end of a chain or an absent link. Fixed-width fields use little-endian byte order.

| Header byte offset | Type | Meaning |
| ---: | --- | --- |
| 0 | 8 bytes | ASCII `FERRODB` followed by a zero byte |
| 8 | u32 | Format version, currently 1 |
| 12 | u32 | Page size, currently 4,096 |
| 16 | u32 | First catalog page |
| 20 | u32 | Total page count, including the header and free pages |
| 24 | u32 | Head of the free list |

After recovery, the [pager](../src/storage/pager.rs) validates the header and file length.

| Page tag at offset 0 | Offset 4 | Offset 8 | Payload from offset 12 |
| --- | --- | --- | --- |
| `CAT1` | Next catalog page | Byte count | Catalog fragment |
| `BPI1` | Separator count | Leftmost child | Repeated i64 separator and u32 right child |
| `BPL1` | Entry count | Next leaf | Repeated i64 key, u32 encoded length and value |
| `BPO1` | Byte count | Next overflow page | Up to 4,084 bytes |
| `FREE` | Next free page | Unused | Unused |

Tree pages use a u16 count followed by two reserved zero bytes at offset 4. All other link and count fields in the table are u32. Allocation pops the free-list head first, then extends the page count if needed. Freeing a page pushes it onto the list. Deleting data makes space reusable without shrinking the file.

[Catalog pages](../src/storage/catalog.rs) form a chain. Its concatenated payload holds a map from ASCII-folded table names to schemas, primary-key positions, tree orders, root IDs and row counts. Both metadata and typed rows use bincode 1.3 `DefaultOptions` with variable-length integers. The [row decoder](../src/sql/catalog.rs) checks the column count, types, finite floats and agreement between the stored primary key and the index key.

The [tree codec](../src/btree/page.rs) stores up to 1,000 encoded bytes inline. Larger entries store a u32 pointer to a private overflow chain. The length field always describes the complete encoded row, capped at 16 MiB. Every overflow page except the last must be full.

## Tree navigation and balancing

Each table retains its original order `m` in the catalog. The supported range is 4–128. An internal node has at most `m` children. A leaf holds at most `m − 1` entries and must also fit in 4,084 payload bytes.

Every separator equals the minimum key of its right subtree. A search follows the child after all separators less than or equal to the requested key. A range scan descends once to its lower bound, then follows the forward leaf links through the inclusive upper bound.

```text
Order 4, inserting 30 into a full leaf

       [10 20 40]                  [30]
                                  /    \
                          [10 20] ---> [30 40]
```

The [balancer](../src/btree/balance.rs) considers every feasible leaf split. It measures each half by the larger of its entry-count fraction and byte-usage fraction, then minimizes the difference. The right leaf inherits the previous successor. Its first key stays in the leaf and is copied into the parent. Internal splits divide the child array at its midpoint and promote the intervening separator. A split can propagate up the saved search path and allocate a new root.

Deletion and shrinking updates repair a leaf when both occupancy fractions fall below half. An internal node needs repair when it has fewer than half the maximum children. The balancer combines adjacent siblings, merging into the left page if they fit or redistributing over the pair otherwise. It repairs separator minima and leaf links, frees surplus pages and replaces a single-child root with its child. An empty table keeps one leaf. The inspector walks levels breadth-first, checking key bounds, repeated page IDs and leaf links as it emits JSON.

## Buffer pool and recovery

The [buffer pool](../src/storage/mod.rs) defaults to 64 frames. A hash map locates resident pages. Each access advances a logical clock and stamps the frame. A miss first uses an empty slot, then scans for the oldest stamp. Hits take expected constant time. Victim selection is linear in frame capacity.

Dirty victims spill to a private temporary file. Reloads prefer spilled versions over the main file. Pool counters include spill traffic and writes during journal publication and checkpoint. They represent engine page transfers, so the operating system may serve a counted read from its own cache. A full-page overwrite can miss without reading the previous bytes.

### From a statement to a durable image

1. **Statement commit.** A write saves the catalog, header and first before-image of each modified existing page. Failure restores them and discards new page IDs. Success saves the updated catalog and releases undo state. Scripts parse in full but commit statement by statement.
2. **Publication.** `BufferPool::persist()` writes the complete outstanding set of dirty pages to a temporary file, syncs it, then replaces `<database>.journal`. The journal contains the eight bytes `FRDLOG01`, a u32 record count, the new header page and repeated pairs of a u32 page ID and a full page image. Dirty frames remain visible in the monitor.
3. **Checkpoint.** `Database::checkpoint()` publishes pending changes and applies the journal. Replay writes page images, sets the file length, writes the header, syncs the database and removes the journal. Reopening with a complete journal repeats this operation. Reapplying the same page images is safe.

The pool attempts a checkpoint on drop. Embedded callers should checkpoint explicitly to catch I/O errors. Copy a closed, checkpointed file for backup. Omitting a pending journal can lose changes. Recovery assumes an intact journal and does not protect against arbitrary media corruption.

## Query execution

The [parser](../src/sql/parser.rs) uses recursive descent. Parentheses precede `AND`, which precedes `OR`. The [planner](../src/sql/plan.rs) resolves columns and coerces literals before deriving inclusive integer intervals.

- Equality and ordered primary-key comparisons generate bounds. `AND` intersects available bounds. `OR` requires a bound in every branch and merges overlapping or adjacent intervals.
- `INDEX_SCAN` performs a point lookup for a singleton and a linked-leaf scan for a wider interval. Contradictory bounds produce no candidates.
- `SEQ_SCAN` traverses the entire leaf chain when no bound is available, including a lone `!=` predicate. Both paths recheck the complete predicate on each candidate.

`EXPLAIN` estimates logical work without executing the scan. A sequential scan costs the row count. An index scan costs one estimated descent per interval plus estimated candidates. For `n` rows, descent costs `max(1, ceil(log_m(max(n, 1))))`. Each interval contributes `min(width, ceil(n / 3))` candidates, capped at `n` overall. Execution reports elapsed time, candidate rows visited and page reads separately.

The [executor](../src/sql/executor.rs) collects matches before an update or delete so moving keys cannot cause repeat visits. It also materializes matches for sorting and limiting. Result sets, undo images and decoded rows can exceed the buffer pool's memory footprint. The current engine supports single-table statements with one integer primary key. It has no secondary indexes, joins, MVCC or user-managed multi-statement transactions.
