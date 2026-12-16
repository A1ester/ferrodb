use anyhow::Result;
use ferrodb::storage::{BufferPool, PageId, PAGE_SIZE};
use tempfile::tempdir;

#[test]
fn snapshots_keep_prior_catalog_free_list_and_private_spill_pages() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("branch.db");
    let mut master = BufferPool::open(&path, 1)?;
    let a = master.allocate()?;
    master.write(a, [1; PAGE_SIZE])?;
    master.save_catalog(&vec![5; 2 * PAGE_SIZE])?;
    let b = master.allocate()?;
    master.free(b)?;
    master.checkpoint()?;
    let old = master.snapshot(None)?;
    let mut tx = BufferPool::branch(&old, 1)?;
    assert_eq!(master.header(), tx.header());
    assert!(tx.allocate().is_err());
    assert!(tx.write(a, [9; PAGE_SIZE]).is_err());
    tx.begin()?;
    let reused = tx.allocate()?;
    assert_eq!(b, reused);
    tx.write(b, [2; PAGE_SIZE])?;
    tx.write(a, [3; PAGE_SIZE])?;
    let added = tx.allocate()?;
    tx.write(added, [4; PAGE_SIZE])?;
    tx.save_catalog(b"version two")?;
    assert!(tx.stats().disk_writes > 0);
    assert!(tx.commit().is_err());
    assert!(tx.checkpoint().is_err());
    assert!(tx.rebase(&old).is_err());
    assert!(tx.in_transaction());
    assert_eq!(tx.read(a)?, [3; PAGE_SIZE]);
    assert_eq!(master.read(a)?, [1; PAGE_SIZE]);
    assert_eq!(master.wal_status()["wal_bytes"], 0);
    master.begin()?;
    master.install_branch(&mut tx)?;
    let mut current = master.snapshot(Some(&old))?;
    master.commit()?;
    current.refresh(&master);
    tx.rollback()?;
    assert_eq!(tx.read(a)?, [1; PAGE_SIZE]);
    assert!(tx.read(added).is_err());
    assert_eq!(tx.load_catalog()?, vec![5; 2 * PAGE_SIZE]);
    assert_eq!(tx.header().free, b);
    let mut read = BufferPool::branch(&current, 1)?;
    assert_eq!(read.read(a)?, [3; PAGE_SIZE]);
    assert_eq!(read.read(b)?, [2; PAGE_SIZE]);
    assert_eq!(read.read(added)?, [4; PAGE_SIZE]);
    assert_eq!(read.load_catalog()?, b"version two");
    assert!(read.is_dirty(a));
    assert_eq!(read.page_lsn(a), master.page_lsn(a));
    assert_eq!(read.wal_status(), master.wal_status());
    master.checkpoint()?;
    current.refresh(&master);
    read.rebase(&current)?;
    assert!(!read.is_dirty(a));
    assert_eq!(read.page_lsn(a), None);
    assert_eq!(read.peek(PageId(0))?, master.peek(PageId(0))?);
    drop(master);
    let mut reopened = BufferPool::open(path, 1)?;
    assert_eq!(reopened.read(added)?, [4; PAGE_SIZE]);
    assert_eq!(reopened.load_catalog()?, b"version two");
    assert_eq!(tx.read(a)?, [1; PAGE_SIZE]);
    Ok(())
}

#[test]
fn detached_lru_keeps_unchanged_frames_and_rejects_recycled_slots() -> Result<()> {
    let dir = tempdir()?;
    let mut master = BufferPool::open(dir.path().join("lru.db"), 1)?;
    let a = master.allocate()?;
    let b = master.allocate()?;
    master.checkpoint()?;
    let mut head = master.snapshot(None)?;
    let mut branch = BufferPool::branch(&head, 2)?;
    branch.read(a)?;
    branch.read(b)?;
    branch.detach();
    let before = serde_json::to_value(branch.stats())?;
    assert!(branch.read(a).is_err());
    assert!(branch.begin().is_err());
    assert!(branch.peek(b).is_err());
    branch.rebase(&head)?;
    assert_eq!(serde_json::to_value(branch.stats())?, before);
    branch.detach();
    let mut pinned = BufferPool::branch(&head, 1)?;
    for i in 1..=20 {
        master.begin()?;
        master.write(a, [i; PAGE_SIZE])?;
        head = master.snapshot(Some(&head))?;
        master.commit()?;
        head.refresh(&master);
        assert_eq!(pinned.read(a)?, [0; PAGE_SIZE]);
        pinned.read(b)?;
    }
    branch.rebase(&head)?;
    assert_eq!(branch.read(b)?, [0; PAGE_SIZE]);
    assert_eq!(branch.stats().hits, 1);
    assert_eq!(branch.read(a)?, [20; PAGE_SIZE]);
    assert_eq!(branch.stats().misses, 3);
    Ok(())
}

#[test]
fn stale_rolled_back_and_foreign_generations_are_fenced() -> Result<()> {
    let dir = tempdir()?;
    let mut master = BufferPool::open(dir.path().join("one.db"), 1)?;
    let mut other = BufferPool::open(dir.path().join("two.db"), 1)?;
    let a = master.allocate()?;
    master.checkpoint()?;
    let head = master.snapshot(None)?;
    let mut stale = BufferPool::branch(&head, 1)?;
    let foreign = other.snapshot(None)?;
    assert!(stale.rebase(&foreign).is_err());
    assert!(master.snapshot(Some(&foreign)).is_err());
    assert!(BufferPool::branch(&head, 0).is_err());
    stale.begin()?;
    stale.write(a, [1; PAGE_SIZE])?;
    master.begin()?;
    master.install_branch(&mut stale)?;
    let aborted = master.snapshot(Some(&head))?;
    master.rollback()?;
    assert!(master.snapshot(Some(&aborted)).is_err());
    master.begin()?;
    master.write(a, [3; PAGE_SIZE])?;
    let superseded = master.snapshot(Some(&head))?;
    master.write(a, [4; PAGE_SIZE])?;
    let latest = master.snapshot(Some(&head))?;
    master.commit()?;
    assert!(master.snapshot(Some(&superseded)).is_err());
    assert!(master.snapshot(Some(&head)).is_err());
    master.begin()?;
    assert!(master.install_branch(&mut stale).is_err());
    master.rollback()?;
    let mut reader = BufferPool::branch(&latest, 1)?;
    assert_eq!(reader.read(a)?, [4; PAGE_SIZE]);
    assert_eq!(stale.read(a)?, [1; PAGE_SIZE]);
    Ok(())
}

#[test]
fn multi_block_generation_changes_only_selected_pages_across_threads() -> Result<()> {
    let dir = tempdir()?;
    let mut master = BufferPool::open(dir.path().join("parallel.db"), 5)?;
    master.begin()?;
    for i in 1..=513u32 {
        let id = master.allocate()?;
        master.write(id, [i as u8; PAGE_SIZE])?;
    }
    let mut original = master.snapshot(None)?;
    master.commit()?;
    original.refresh(&master);
    let mut fresh = original.clone();
    std::thread::scope(|scope| -> Result<()> {
        let mut threads = vec![];
        for _ in 0..3 {
            let mut branch = BufferPool::branch(&original, 2)?;
            threads.push(scope.spawn(move || -> Result<()> {
                for n in (1..=513u32).rev() {
                    assert_eq!(branch.read(PageId(n))?, [n as u8; PAGE_SIZE]);
                }
                Ok(())
            }));
        }
        for n in [1, 256, 257, 511, 513] {
            master.begin()?;
            master.write(PageId(n), [77; PAGE_SIZE])?;
            fresh = master.snapshot(Some(&fresh))?;
            master.commit()?;
            fresh.refresh(&master);
            master.checkpoint()?;
        }
        for thread in threads {
            thread.join().unwrap()?;
        }
        Ok(())
    })?;
    let mut tx = BufferPool::branch(&fresh, 3)?;
    for n in 1..=513u32 {
        let value = if [1, 256, 257, 511, 513].contains(&n) {
            77
        } else {
            n as u8
        };
        assert_eq!(tx.read(PageId(n))?, [value; PAGE_SIZE]);
    }
    Ok(())
}
