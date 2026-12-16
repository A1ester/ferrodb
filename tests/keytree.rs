use anyhow::Result;
use ferrodb::btree::{
    key::{decode, encode, successor},
    SecondaryTree,
};
use ferrodb::sql::Scalar::{Float, Int, Null, Text};
use ferrodb::storage::{BufferPool, PageId};
use serde_json::to_value;
use std::collections::BTreeMap;

#[test]
fn sortable_fields_and_exact_prefix_ranges() -> Result<()> {
    let sets = [
        vec![
            Null,
            Int(i64::MIN),
            Int(-100),
            Int(-1),
            Int(0),
            Int(1),
            Int(i64::MAX),
        ],
        vec![
            Null,
            Float(-f64::MAX),
            Float(-1.5),
            Float(-f64::from_bits(1)),
            Float(-0.0),
            Float(f64::from_bits(1)),
            Float(1.25),
            Float(f64::MAX),
        ],
        vec![
            Null,
            Text("".into()),
            Text("\0".into()),
            Text("a".into()),
            Text("a\0".into()),
            Text("a\0b".into()),
            Text("aa".into()),
            Text("é".into()),
            Text("汉".into()),
        ],
    ];
    assert_eq!(encode(&[Float(-0.0)]), encode(&[Float(0.0)]));
    for values in sets {
        let mut keys: Vec<Vec<u8>> = vec![];
        for value in values {
            let prefix = encode(std::slice::from_ref(&value));
            let end = successor(&prefix).unwrap();
            for id in [i64::MIN, -1, 0, i64::MAX] {
                let tuple = [value.clone(), Float(-0.25), Int(id)];
                let bytes = encode(&tuple);
                assert_eq!(decode(&bytes)?, tuple);
                assert!(bytes.starts_with(&prefix) && bytes < end);
                keys.push(bytes);
            }
        }
        assert!(keys.windows(2).all(|w| w[0] < w[1]));
    }
    assert_eq!(successor(&[2, 255, 255]), Some(vec![3]));
    assert_eq!(successor(&[]), None);
    assert_eq!(successor(&[255]), None);
    for bad in [
        &[255][..],
        &[1, 0],
        &[2],
        &[3],
        &[3, 0],
        &[3, 0, 1],
        &[3, 255, 0, 0],
    ] {
        assert!(decode(bad).is_err());
    }
    Ok(())
}

fn row(id: i64) -> Vec<u8> {
    let status = match id.rem_euclid(3) {
        0 => Null,
        1 => Text("Paid".into()),
        _ => Text("O'Neil".into()),
    };
    encode(&[status, Float((id % 11) as f64 / 2.0), Int(id)])
}

fn assert_bypass(tree: &SecondaryTree, pool: &mut BufferPool) -> Result<()> {
    let before = to_value(pool.stats())?;
    let visits = pool.page_visits();
    let view = tree.inspect(pool)?;
    assert_eq!(view["root"], tree.root.0);
    assert_eq!(to_value(pool.stats())?, before);
    assert_eq!(pool.page_visits(), visits);
    Ok(())
}

#[test]
fn split_redistribute_reopen_and_collapse() -> Result<()> {
    for order in [4, 5, 128] {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("tree.db");
        let mut pool = BufferPool::open(&path, 8)?;
        let mut tree = SecondaryTree::create(&mut pool, order)?;
        let mut expected = BTreeMap::new();
        for i in 0..521 {
            let id = (i * 73) % 521 - 260;
            tree.insert(&mut pool, row(id))?;
            expected.insert(row(id), id);
        }
        assert!(tree.insert(&mut pool, row(0)).is_err());
        assert!(tree.delete(&mut pool, &row(521)).is_err());
        assert_bypass(&tree, &mut pool)?;
        pool.checkpoint()?;
        drop(pool);
        let mut pool = BufferPool::open(&path, 3)?;
        let mut tree = SecondaryTree::open(tree.root, order);
        let prefix = encode(&[Text("Paid".into())]);
        let upper = successor(&prefix).unwrap();
        let expected_range: Vec<_> = expected
            .range(prefix.clone()..upper.clone())
            .map(|(_, id)| *id)
            .collect();
        assert_eq!(
            tree.scan(&mut pool, &prefix, Some(&upper), usize::MAX)?,
            expected_range
        );
        let first = tree
            .cursor(&mut pool, &prefix, Some(&upper), |_, id| Ok(id))
            .take(7)
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(first, expected_range[..7]);
        for i in 0..521 {
            let id = (i * 107) % 521 - 260;
            tree.delete(&mut pool, &row(id))?;
            expected.remove(&row(id));
            if i % 47 == 0 || i == 520 {
                assert_bypass(&tree, &mut pool)?;
                assert_eq!(
                    tree.scan(&mut pool, &[], None, usize::MAX)?,
                    expected.values().copied().collect::<Vec<_>>()
                );
            }
        }
        let view = tree.inspect(&mut pool)?;
        assert_eq!(view["levels"].as_array().unwrap().len(), 1);
        assert_eq!(view["levels"][0][0]["keys"], serde_json::json!([]));
    }
    Ok(())
}

#[test]
fn borrowed_overflow_separators_survive_rollback_and_are_reclaimed_once() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut pool = BufferPool::open(dir.path().join("overflow.db"), 1)?;
    let mut tree = SecondaryTree::create(&mut pool, 4)?;
    let large = Text("a\0b".repeat(2400));
    let key = |id| encode(&[large.clone(), Int(id)]);
    for id in 0..28 {
        tree.insert(&mut pool, key(id))?;
    }
    pool.persist()?;
    let saved = tree.clone();
    let pages = pool.header().pages;
    pool.begin()?;
    for id in 0..22 {
        tree.delete(&mut pool, &key(id))?;
    }
    assert_bypass(&tree, &mut pool)?;
    pool.rollback()?;
    tree = saved;
    assert_bypass(&tree, &mut pool)?;
    assert_eq!(
        tree.scan(&mut pool, &key(2), Some(&key(18)), 100)?,
        (2..18).collect::<Vec<_>>()
    );
    for id in (0..28).step_by(2) {
        tree.delete(&mut pool, &key(id))?;
    }
    assert_bypass(&tree, &mut pool)?;
    tree.destroy(&mut pool)?;
    for id in 1..pages {
        assert_eq!(&pool.peek(PageId(id))?[..4], b"FREE");
    }
    for _ in 1..pages {
        pool.allocate()?;
    }
    assert_eq!(pool.header().pages, pages);
    assert_eq!(pool.header().free, PageId(0));
    Ok(())
}

#[test]
fn lazy_lookup_stops_on_limit_and_on_first_error() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut pool = BufferPool::open(dir.path().join("lazy.db"), 4)?;
    let mut tree = SecondaryTree::create(&mut pool, 4)?;
    for id in 0..100 {
        tree.insert(&mut pool, encode(&[Int(1), Int(id)]))?;
    }
    let visits = pool.page_visits();
    let cursor = tree.cursor(&mut pool, &[], None, |_, id| Ok(id));
    assert_eq!(cursor.take(0).count(), 0);
    assert_eq!(visits, pool.page_visits());
    let depth = tree.inspect(&mut pool)?["levels"].as_array().unwrap().len();
    assert_eq!(tree.scan(&mut pool, &[], None, 1)?, [0]);
    assert_eq!(pool.page_visits() - visits, depth as u64);
    let mut cursor = tree.cursor(&mut pool, &[], None, |_, id| {
        anyhow::ensure!(id != 1, "lookup failed");
        Ok(id)
    });
    assert_eq!(cursor.next().unwrap()?, 0);
    assert!(cursor.next().unwrap().is_err());
    assert!(cursor.next().is_none());
    Ok(())
}

#[test]
fn random_long_key_churn_replaces_borrowed_root_separators() -> Result<()> {
    //Every record shares a long prefix. Reusing a deleted suffix before
    //fixing all separators would redirect a later search to the wrong leaf.
    let values = ["a".repeat(1020), "a".repeat(1021), "a".repeat(5200)].map(Text);
    let key = |id: i64| encode(&[values[id.rem_euclid(3) as usize].clone(), Int(id)]);
    let mut seed = 17_u64;
    let mut random = |n: usize| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (seed >> 32) as usize % n
    };
    for order in [4, 7] {
        let dir = tempfile::tempdir()?;
        let mut pool = BufferPool::open(dir.path().join("churn.db"), 512)?;
        let mut tree = SecondaryTree::create(&mut pool, order)?;
        let mut reference = BTreeMap::new();
        for id in -80..80 {
            tree.insert(&mut pool, key(id))?;
            reference.insert(key(id), id);
        }
        for step in 0..600 {
            let id = if step % 50 == 0 {
                let topology = tree.inspect(&mut pool)?;
                let levels = topology["levels"].as_array().unwrap();
                assert!(levels.len() >= 3);
                let separators = levels[0][0]["keys"].as_array().unwrap();
                let tuple = separators[random(separators.len())].as_str().unwrap();
                tuple
                    .rsplit_once(", ")
                    .unwrap()
                    .1
                    .trim_end_matches(')')
                    .parse::<i64>()?
            } else {
                random(320) as i64 - 160
            };
            let bytes = key(id);
            if reference.remove(&bytes).is_some() {
                tree.delete(&mut pool, &bytes)?;
                assert!(tree.delete(&mut pool, &bytes).is_err());
            } else {
                tree.insert(&mut pool, bytes.clone())?;
                reference.insert(bytes, id);
            }
            let lo = key(random(320) as i64 - 160);
            let expected: Vec<_> = reference
                .range(lo.clone()..)
                .take(6)
                .map(|(_, v)| *v)
                .collect();
            assert_eq!(tree.scan(&mut pool, &lo, None, 6)?, expected);
            if step % 50 == 0 {
                assert_bypass(&tree, &mut pool)?;
                assert_eq!(
                    tree.scan(&mut pool, &[], None, usize::MAX)?,
                    reference.values().copied().collect::<Vec<_>>()
                );
            }
        }
        while !reference.is_empty() {
            let bytes = reference
                .keys()
                .nth(random(reference.len()))
                .unwrap()
                .clone();
            tree.delete(&mut pool, &bytes)?;
            reference.remove(&bytes);
            if reference.len().is_multiple_of(17) {
                assert_bypass(&tree, &mut pool)?;
            }
        }
        tree.destroy(&mut pool)?;
        for id in 1..pool.header().pages {
            assert_eq!(&pool.peek(PageId(id))?[..4], b"FREE");
        }
    }
    Ok(())
}

#[test]
fn overflow_cycles_and_invalid_lengths_are_rejected() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut pool = BufferPool::open(dir.path().join("corrupted.db"), 2)?;
    let mut tree = SecondaryTree::create(&mut pool, 4)?;
    tree.insert(&mut pool, encode(&[Text("x".repeat(12_000)), Int(5)]))?;
    pool.persist()?;
    let mut root = pool.peek(tree.root)?;
    let prefix = u16::from_le_bytes(root[6..8].try_into()?) as usize;
    let ptr = 16 + prefix;
    let tail = PageId(u32::from_le_bytes(root[ptr..ptr + 4].try_into()?));
    let mut overflow = pool.peek(tail)?;
    overflow[8..12].copy_from_slice(&tail.0.to_le_bytes());
    pool.begin()?;
    pool.write(tail, overflow)?;
    assert!(tree
        .inspect(&mut pool)
        .unwrap_err()
        .to_string()
        .contains("cycle"));
    pool.rollback()?;
    pool.begin()?;
    root[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
    pool.write(tree.root, root)?;
    assert!(tree.scan(&mut pool, &[], None, 1).is_err());
    pool.rollback()?;
    assert_eq!(tree.scan(&mut pool, &[], None, 1)?, [5]);
    Ok(())
}
