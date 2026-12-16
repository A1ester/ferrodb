use anyhow::Result;
use ferrodb::btree::{BPlusTree, MAX_ORDER};
use ferrodb::storage::{BufferPool, Page, PageId, PAGE_SIZE};
use std::io::Write;
use tempfile::tempdir;

fn half(page: &Page, offset: usize) -> usize {
    u16::from_le_bytes(page[offset..offset + 2].try_into().unwrap()) as usize
}

fn legacy(rows: &[(i64, Vec<u8>)], next: PageId) -> Result<Page> {
    let mut page = [0; PAGE_SIZE];
    let mut out = &mut page[..];
    out.write_all(b"BPL1")?;
    out.write_all(&(rows.len() as u16).to_le_bytes())?;
    out.write_all(&[0, 0])?;
    out.write_all(&next.0.to_le_bytes())?;
    for (key, bytes) in rows {
        out.write_all(&key.to_le_bytes())?;
        out.write_all(&(bytes.len() as u32).to_le_bytes())?;
        out.write_all(bytes)?;
    }
    Ok(page)
}

#[test]
fn byte_full_legacy_leaf_upgrades_in_place_and_compacts() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("legacy.db");
    let mut pool = BufferPool::open(&path, 1)?;
    let root = pool.allocate()?;
    //Four full-size inline values and three empty rows take exactly 4096 bytes.
    let mut rows: Vec<_> = (0..7)
        .map(|k| (k, vec![k as u8 + 1; if k < 4 { 1000 } else { 0 }]))
        .collect();
    let old = legacy(&rows, PageId(0))?;
    pool.write(root, old)?;
    pool.checkpoint()?;
    drop(pool);

    let mut pool = BufferPool::open(&path, 1)?;
    let mut tree = BPlusTree::open(root, MAX_ORDER);
    assert_eq!(tree.range_scan(&mut pool, None, None)?, rows);
    assert_eq!(pool.peek(root)?, old);
    pool.begin()?;
    tree.update(&mut pool, 1, vec![77; 1000])?;
    let raw = pool.peek(root)?;
    assert_eq!(&raw[..4], b"BPL2");
    assert_eq!(half(&raw, 6), 12 + 7 * 12);
    assert_eq!(tree.root, root);
    pool.rollback()?;
    assert_eq!(pool.peek(root)?, old);

    tree.update(&mut pool, 1, vec![2; 1000])?;
    tree.delete(&mut pool, 2)?;
    rows.remove(2);
    let raw = pool.read(root)?;
    assert_eq!(half(&raw, 6), PAGE_SIZE - 3000);
    assert!(raw[12 + 6 * 12..half(&raw, 6)].iter().all(|&v| v == 0));
    assert_eq!(half(&raw, 12 + 2 * 12 + 8), PAGE_SIZE - 1000);
    tree.insert(&mut pool, 2, vec![5; 1000])?;
    rows.insert(2, (2, vec![5; 1000]));
    assert_eq!(tree.root, root);
    tree.insert(&mut pool, 7, vec![8])?;
    rows.push((7, vec![8]));
    assert_ne!(tree.root, root);
    pool.checkpoint()?;
    drop(pool);
    let mut pool = BufferPool::open(path, 1)?;
    assert_eq!(tree.range_scan(&mut pool, None, None)?, rows);
    tree.inspect(&mut pool)?;
    Ok(())
}

#[test]
fn leaf_chain_can_mix_both_formats_until_last_touch() -> Result<()> {
    let dir = tempdir()?;
    let mut pool = BufferPool::open(dir.path().join("mixed.db"), 2)?;
    let mut tree = BPlusTree::create(&mut pool, 4)?;
    for key in 0..4 {
        tree.insert(&mut pool, key, vec![key as u8])?;
    }
    let layout = tree.inspect(&mut pool)?;
    let leaves = layout["levels"][1].as_array().unwrap();
    let id = |i: usize| PageId(leaves[i]["id"].as_u64().unwrap() as u32);
    let mut rows = tree.range_scan(&mut pool, None, None)?;
    pool.write(id(0), legacy(&rows[..2], id(1))?)?;
    pool.write(id(1), legacy(&rows[2..], PageId(0))?)?;
    pool.checkpoint()?;
    tree.update(&mut pool, 0, vec![7; 2048])?;
    rows[0].1 = vec![7; 2048];
    assert_eq!(&pool.peek(id(0))?[..4], b"BPL2");
    assert_eq!(&pool.peek(id(1))?[..4], b"BPL1");
    assert_eq!(tree.range_scan(&mut pool, None, None)?, rows);
    assert_eq!(tree.get(&mut pool, 3)?, Some(vec![3]));
    tree.update(&mut pool, 3, vec![])?;
    assert_eq!(&pool.peek(id(1))?[..4], b"BPL2");
    tree.inspect(&mut pool)?;
    Ok(())
}

#[test]
fn full_directory_retains_each_overflow_chain_after_restart() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("maximum.db");
    let mut pool = BufferPool::open(&path, 2)?;
    let mut tree = BPlusTree::create(&mut pool, MAX_ORDER)?;
    let root = tree.root;
    for k in (0..127).rev() {
        tree.insert(&mut pool, k, vec![k as u8; 1001 + k as usize])?;
    }
    assert_eq!(tree.root, root);
    let page = pool.peek(root)?;
    assert_eq!(half(&page, 4), 127);
    assert_eq!(half(&page, 6), PAGE_SIZE - 4 * 127);
    for index in 0..127 {
        let pos = 12 + index * 12 + 8;
        let descriptor = u32::from_le_bytes(page[pos..pos + 4].try_into()?);
        assert_eq!(descriptor >> 24, 128 + index as u32);
        assert_eq!((descriptor & 0xff_ffff) + 1, 1001 + index as u32);
    }
    pool.checkpoint()?;
    drop(pool);
    let mut pool = BufferPool::open(path, 1)?;
    for key in 0..127 {
        assert_eq!(
            tree.get(&mut pool, key)?,
            Some(vec![key as u8; 1001 + key as usize])
        );
    }
    for key in (0..127).step_by(2) {
        tree.update(&mut pool, key, vec![])?;
    }
    tree.inspect(&mut pool)?;
    tree.destroy(&mut pool)?;
    Ok(())
}

#[test]
fn damaged_descriptors_never_escape_the_frame() -> Result<()> {
    let dir = tempdir()?;
    let mut pool = BufferPool::open(dir.path().join("invalid.db"), 1)?;
    let mut tree = BPlusTree::create(&mut pool, 8)?;
    tree.insert(&mut pool, -5, vec![1; 31])?;
    tree.insert(&mut pool, 5, vec![2; 31])?;
    tree.insert(&mut pool, i64::MAX, vec![3; 2000])?;
    let page = pool.read(tree.root)?;
    for (pos, value, key) in [
        (6, 0u16, -5),
        (6, u16::MAX, -5),
        (20, 0, -5),
        (32, 4095, 5),
        (34, 1001, 5),
        (46, 0xff00, i64::MAX),
    ] {
        let mut damaged = page;
        damaged[pos..pos + 2].copy_from_slice(&value.to_le_bytes());
        pool.write(tree.root, damaged)?;
        assert!(tree.get(&mut pool, key).is_err());
        assert!(tree.inspect(&mut pool).is_err());
    }
    let mut overlap = page;
    overlap[32..34].copy_from_slice(&page[20..22]);
    pool.write(tree.root, overlap)?;
    assert!(tree.inspect(&mut pool).is_err());
    assert!(tree.update(&mut pool, 5, vec![7]).is_err());
    pool.write(tree.root, page)?;
    tree.inspect(&mut pool)?;
    Ok(())
}

#[test]
fn mixed_format_wal_survives_process_exit_during_upgrade() -> Result<()> {
    const CHILD: &str = "FERRODB_TEST_PAGE_UPGRADE";
    if let Some(path) = std::env::var_os(CHILD) {
        let mut pool = BufferPool::open(path, 1)?;
        let mut tree = BPlusTree::open(PageId(1), 8);
        pool.begin()?;
        tree.update(&mut pool, 1, vec![7; 5000])?;
        pool.commit()?;
        pool.begin()?;
        tree.update(&mut pool, 1, vec![8; 5000])?;
        std::process::exit(72);
    }
    let dir = tempdir()?;
    let path = dir.path().join("recovery.db");
    let mut pool = BufferPool::open(&path, 1)?;
    let root = pool.allocate()?;
    assert_eq!(root, PageId(1));
    pool.write(root, legacy(&[(1, vec![9])], PageId(0))?)?;
    pool.checkpoint()?;
    drop(pool);
    let child = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "mixed_format_wal_survives_process_exit_during_upgrade",
        ])
        .env(CHILD, &path)
        .status()?;
    assert_eq!(child.code(), Some(72));
    let mut pool = BufferPool::open(&path, 1)?;
    let tree = BPlusTree::open(root, 8);
    assert_eq!(&pool.peek(root)?[..4], b"BPL2");
    assert_eq!(tree.get(&mut pool, 1)?, Some(vec![7; 5000]));
    Ok(())
}
