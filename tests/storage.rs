use anyhow::Result;
use ferrodb::storage::{BufferPool, PageId, PAGE_SIZE};
use std::fs;
use tempfile::tempdir;

#[test]
fn fixed_pages_lru_and_dirty_eviction() -> Result<()> {
    let dir = tempdir()?;
    let file = dir.path().join("lru.db");
    let mut pool = BufferPool::open(&file, 2)?;
    let a = pool.allocate()?;
    let b = pool.allocate()?;
    pool.write(a, [1; PAGE_SIZE])?;
    pool.write(b, [2; PAGE_SIZE])?;
    assert_eq!(pool.read(a)?, [1; PAGE_SIZE]);
    let c = pool.allocate()?;
    let stats = pool.stats();
    assert_eq!(stats.evictions, 1);
    assert_eq!(stats.disk_writes, 1);
    assert_eq!((stats.hits, stats.misses), (3, 3));
    assert_eq!(stats.hit_rate, 0.5);
    assert!(stats.frames.iter().all(|f| f.dirty && f.id != Some(b)));
    assert_eq!(pool.read(b)?, [2; PAGE_SIZE]);
    pool.checkpoint()?;
    assert!(pool.stats().frames.iter().all(|f| !f.dirty));
    assert_eq!(fs::metadata(&file)?.len(), 4 * PAGE_SIZE as u64);
    drop(pool);
    let mut pool = BufferPool::open(file, 1)?;
    assert_eq!(pool.read(a)?, [1; PAGE_SIZE]);
    assert_eq!(pool.read(b)?, [2; PAGE_SIZE]);
    assert_eq!(pool.read(c)?, [0; PAGE_SIZE]);
    assert_eq!(pool.stats().disk_reads, 3);
    Ok(())
}

#[test]
fn persistent_free_list_and_catalog_chain() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("catalog.db");
    let mut pool = BufferPool::open(&path, 1)?;
    let bytes = vec![42; PAGE_SIZE * 3];
    pool.save_catalog(&bytes)?;
    assert_eq!(pool.load_catalog()?, bytes);
    pool.save_catalog(b"small")?;
    let pages = pool.header().pages;
    let head = pool.header().free;
    drop(pool);
    let mut pool = BufferPool::open(&path, 1)?;
    assert_eq!(pool.load_catalog()?, b"small");
    assert_eq!(pool.allocate()?, head);
    assert_eq!(pool.read(head)?, [0; PAGE_SIZE]);
    assert_eq!(pool.header().pages, pages);
    pool.free(head)?;
    assert!(pool.free(head).is_err());
    Ok(())
}

#[test]
fn restore_before_images_after_evictions_and_free_list_changes() -> Result<()> {
    let dir = tempdir()?;
    let file = dir.path().join("undo.db");
    let mut p = BufferPool::open(&file, 1)?;
    let a = p.allocate()?;
    let b = p.allocate()?;
    p.free(b)?;
    let header = p.header();
    p.begin()?;
    p.write(a, [9; PAGE_SIZE])?;
    assert_eq!(p.allocate()?, b);
    let c = p.allocate()?;
    p.save_catalog(&[1; PAGE_SIZE * 2])?;
    assert!(p.checkpoint().is_err());
    p.rollback()?;
    assert_eq!(header, p.header());
    assert!(p.read(c).is_err());
    assert_eq!(p.read(a)?, [0; PAGE_SIZE]);
    assert!(p.load_catalog()?.is_empty());
    assert_eq!(p.allocate()?, b);
    assert_eq!(p.allocate()?, c);
    assert_eq!(p.read(c)?, [0; PAGE_SIZE]);
    p.checkpoint()?;
    Ok(())
}

#[test]
fn replay_published_snapshot_including_evicted_pages() -> Result<()> {
    let dir = tempdir()?;
    let file = dir.path().join("source.db");
    let snapshot = dir.path().join("snapshot.db");
    let mut p = BufferPool::open(&file, 2)?;
    p.save_catalog(&vec![7; PAGE_SIZE * 4])?;
    p.persist()?;
    let a = p.allocate()?;
    p.write(a, [3; PAGE_SIZE])?;
    p.persist()?;
    drop(BufferPool::open(&snapshot, 1)?);
    fs::copy(
        file.with_extension("db.journal"),
        snapshot.with_extension("db.journal"),
    )?;
    let mut recovered = BufferPool::open(&snapshot, 1)?;
    assert_eq!(recovered.load_catalog()?, vec![7; PAGE_SIZE * 4]);
    assert_eq!(recovered.read(a)?, [3; PAGE_SIZE]);
    assert!(!snapshot.with_extension("db.journal").exists());
    Ok(())
}

#[test]
fn reject_bad_headers_invalid_ids_and_double_open() -> Result<()> {
    let dir = tempdir()?;
    let file = dir.path().join("checks.db");
    assert!(BufferPool::open(&file, 0).is_err());
    let mut p = BufferPool::open(&file, 64)?;
    assert!(BufferPool::open(&file, 2).is_err());
    assert!(p.read(PageId(0)).is_err());
    assert!(p.read(PageId(1)).is_err());
    drop(p);
    let good = fs::read(&file)?;
    for offset in [0, 8, 12, 16, 20, 24] {
        let mut bad = good.clone();
        bad[offset] = 0xFF;
        fs::write(&file, bad)?;
        assert!(BufferPool::open(&file, 2).is_err());
    }
    fs::write(&file, b"short")?;
    assert!(BufferPool::open(&file, 2).is_err());
    Ok(())
}

#[test]
fn invalid_tail_record_leaves_main_image_untouched() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("base.db");
    let snapshot = dir.path().join("broken.db");
    drop(BufferPool::open(&snapshot, 1)?);
    let initial = fs::read(&snapshot)?;
    let mut p = BufferPool::open(&path, 2)?;
    p.save_catalog(&[2; PAGE_SIZE])?;
    p.persist()?;
    let mut log = fs::read(path.with_extension("db.journal"))?;
    let last = log.len() - PAGE_SIZE - 4;
    log[last..last + 4].fill(0);
    fs::write(snapshot.with_extension("db.journal"), log)?;
    assert!(BufferPool::open(&snapshot, 1).is_err());
    assert_eq!(fs::read(&snapshot)?, initial);
    Ok(())
}
