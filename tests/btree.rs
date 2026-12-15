use anyhow::Result;
use ferrodb::btree::{BPlusTree, MAX_VALUE_SIZE};
use ferrodb::storage::{BufferPool, PageId};
use serde_json::json;
use std::collections::BTreeMap;

fn shuffle(keys: &mut [i64]) {
    let mut state = 0x3ff1_0122_8514_8234u64;
    for i in (1..keys.len()).rev() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        keys.swap(i, state as usize % (i + 1));
    }
}

fn stress(shuffled: bool) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("stress.db");
    let mut pool = BufferPool::open(&file, 24)?;
    let order = if shuffled { 7 } else { 8 };
    let mut tree = BPlusTree::create(&mut pool, order)?;
    let mut keys: Vec<i64> = (-2500..2500).collect();
    if shuffled {
        shuffle(&mut keys);
    }
    let mut expected = BTreeMap::new();
    for &key in &keys {
        let value = key.to_le_bytes().to_vec();
        tree.insert(&mut pool, key, value.clone())?;
        expected.insert(key, value);
    }
    assert!(tree.inspect(&mut pool)?["levels"].as_array().unwrap().len() >= 4);
    for (&key, value) in &expected {
        assert_eq!(tree.get(&mut pool, key)?.as_ref(), Some(value));
    }
    for (low, high) in [
        (-2510, -2490),
        (-10, 10),
        (53, 53),
        (70, 1998),
        (2498, 2500),
    ] {
        assert_eq!(
            tree.range_scan(&mut pool, Some(low), Some(high))?,
            expected
                .range(low..=high)
                .map(|(&k, v)| (k, v.clone()))
                .collect::<Vec<_>>()
        );
    }
    assert!(tree.range_scan(&mut pool, Some(7), Some(6))?.is_empty());
    for &key in keys.iter().step_by(3) {
        let value = format!("changed {key}").into_bytes();
        tree.update(&mut pool, key, value.clone())?;
        expected.insert(key, value);
    }
    for &key in keys.iter().step_by(4) {
        assert!(tree.delete(&mut pool, key)?);
        expected.remove(&key);
        assert_eq!(tree.get(&mut pool, key)?, None);
    }
    let shape = tree.inspect(&mut pool)?;
    let root = tree.root;
    pool.checkpoint()?;
    drop(pool);

    let mut pool = BufferPool::open(&file, 12)?;
    let tree = BPlusTree::open(root, order);
    assert_eq!(tree.inspect(&mut pool)?, shape);
    assert_eq!(
        tree.range_scan(&mut pool, None, None)?,
        expected.into_iter().collect::<Vec<_>>()
    );
    Ok(())
}

#[test]
fn ordered_5000_range_update_delete_restart() -> Result<()> {
    stress(false)
}

#[test]
fn shuffled_5000_range_update_delete_restart() -> Result<()> {
    stress(true)
}

#[test]
fn redistribution_merges_and_root_collapse() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut pool = BufferPool::open(dir.path().join("collapse.db"), 8)?;
    for order in [4, 5, 8, 32, 128] {
        let mut tree = BPlusTree::create(&mut pool, order)?;
        let mut keys: Vec<_> = (0..311).collect();
        shuffle(&mut keys);
        for &key in &keys {
            tree.insert(&mut pool, key, vec![1; key as usize % 6 * 163])?;
        }
        shuffle(&mut keys);
        for (i, &key) in keys.iter().enumerate() {
            assert!(tree.delete(&mut pool, key)?);
            if i % 17 == 0 {
                tree.inspect(&mut pool)?;
                assert_eq!(tree.range_scan(&mut pool, None, None)?.len(), 310 - i);
            }
        }
        assert_eq!(
            tree.inspect(&mut pool)?,
            json!({"root": tree.root.0, "levels":[[{
                "id":tree.root.0, "leaf":true, "keys":[], "children":[], "next":null
            }]]})
        );
        tree.destroy(&mut pool)?;
    }
    Ok(())
}

#[test]
fn growing_rows_and_overflow_chain_survive_restart() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("large.db");
    let mut pool = BufferPool::open(&file, 4)?;
    let mut tree = BPlusTree::create(&mut pool, 128)?;
    for key in 0..90 {
        tree.insert(&mut pool, key, vec![0])?;
    }
    for key in 0..90 {
        tree.update(&mut pool, key, vec![key as u8; 1000])?;
    }
    assert!(tree.inspect(&mut pool)?["levels"].as_array().unwrap().len() > 1);
    let data: Vec<u8> = (0..17340).map(|x| (x % 251) as u8).collect();
    tree.update(&mut pool, 51, data.clone())?;
    tree.insert(&mut pool, i64::MIN, vec![1; 1001])?;
    tree.insert(&mut pool, i64::MAX, vec![2; 8168])?;
    let root = tree.root;
    pool.checkpoint()?;
    drop(pool);
    let mut pool = BufferPool::open(&file, 4)?;
    let mut tree = BPlusTree::open(root, 128);
    assert_eq!(tree.get(&mut pool, 51)?, Some(data));
    assert_eq!(
        tree.range_scan(&mut pool, None, Some(-1))?,
        vec![(i64::MIN, vec![1; 1001])]
    );
    assert_eq!(
        tree.range_scan(&mut pool, Some(90), None)?,
        vec![(i64::MAX, vec![2; 8168])]
    );
    assert!(tree.delete(&mut pool, i64::MIN)?);
    for key in 0..90 {
        tree.update(&mut pool, key, vec![])?;
    }
    tree.inspect(&mut pool)?;
    tree.destroy(&mut pool)?;
    pool.checkpoint()?;
    let pages = pool.header().pages;
    drop(pool);
    let mut pool = BufferPool::open(&file, 2)?;
    //All pages except the file header must now be reusable, including
    //overflow slots freed by the earlier updates and the deleted key.
    for _ in 1..pages {
        pool.allocate()?;
    }
    assert_eq!(pool.header().pages, pages);
    assert_eq!(pool.header().free, PageId(0));
    Ok(())
}

#[test]
fn rejects_invalid_orders_duplicate_keys_and_oversize_rows() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut pool = BufferPool::open(dir.path().join("errors.db"), 4)?;
    for bad in [0, 3, 129, usize::MAX] {
        assert!(BPlusTree::create(&mut pool, bad).is_err());
    }
    let mut tree = BPlusTree::create(&mut pool, 4)?;
    tree.insert(&mut pool, 0, vec![1])?;
    assert!(tree.insert(&mut pool, 0, vec![2]).is_err());
    assert!(tree.update(&mut pool, 1, vec![2]).is_err());
    assert!(tree
        .update(&mut pool, 0, vec![0; MAX_VALUE_SIZE + 1])
        .is_err());
    assert_eq!(tree.get(&mut pool, 0)?, Some(vec![1]));
    assert!(!tree.delete(&mut pool, 1)?);
    assert!(BPlusTree::open(PageId(0), 4).inspect(&mut pool).is_err());
    Ok(())
}

#[test]
fn rejects_corrupt_count_and_cycle() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut pool = BufferPool::open(dir.path().join("damaged.db"), 4)?;
    let mut tree = BPlusTree::create(&mut pool, 4)?;
    tree.insert(&mut pool, 10, vec![])?;
    let mut page = pool.read(tree.root)?;
    page[8..12].copy_from_slice(&tree.root.0.to_le_bytes());
    pool.write(tree.root, page)?;
    assert!(tree.range_scan(&mut pool, None, None).is_err());
    assert!(tree.inspect(&mut pool).is_err());
    page[4..6].copy_from_slice(&u16::MAX.to_le_bytes());
    pool.write(tree.root, page)?;
    assert!(tree.get(&mut pool, 10).is_err());
    Ok(())
}
#[test]
fn mixed_workload_in_one_frame_matches_reference_map() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut pool = BufferPool::open(dir.path().join("mixed.db"), 1)?;
    let mut tree = BPlusTree::create(&mut pool, 12)?;
    let mut expected = BTreeMap::new();
    let mut operations = (0..1500).collect::<Vec<_>>();
    shuffle(&mut operations);
    for (i, code) in operations.into_iter().enumerate() {
        let key = code % 137 - 68;
        if code % 3 == 0 {
            assert_eq!(
                tree.delete(&mut pool, key)?,
                expected.remove(&key).is_some()
            );
        } else {
            let size = [0, 9, 700, 1000, 1001, 4101][code as usize % 6];
            let value = vec![i as u8; size];
            if expected.insert(key, value.clone()).is_some() {
                tree.update(&mut pool, key, value)?;
            } else {
                tree.insert(&mut pool, key, value)?;
            }
        }
        if i % 100 == 99 {
            tree.inspect(&mut pool)?;
            let rows = tree.range_scan(&mut pool, None, None)?;
            assert_eq!(rows.into_iter().collect::<BTreeMap<_, _>>(), expected);
        }
    }
    Ok(())
}
