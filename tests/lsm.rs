use std::collections::BTreeMap;
use std::fs;
use std::io::{self, ErrorKind, Seek, SeekFrom, Write};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use storage_engine::block::BLOCK_SIZE;
use storage_engine::keyed_log::{KeyedLog, LogIndex};
use storage_engine::kv::{MAX_VALUE_BYTES, Mutation};
use storage_engine::lsm::LsmTree;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> io::Result<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let number = NEXT.fetch_add(1, Ordering::Relaxed);
            let directory = std::env::temp_dir()
                .join(format!("oxide-lsm-test-{}-{number}", std::process::id()));
            match fs::create_dir(&directory) {
                Ok(()) => return Ok(Self(directory)),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn engines_match_an_ordered_model_through_compactions_and_reopens() -> io::Result<()> {
    let root = TempDir::new()?;
    let lsm_path = root.0.join("tree");
    let log_path = root.0.join("keyed.log");
    let threshold = NonZeroUsize::new(3).unwrap();
    let mut tree = LsmTree::open_with_flush_pages(&lsm_path, threshold)?;
    let mut log = KeyedLog::open(&log_path, LogIndex::Hash)?;
    let mut model = BTreeMap::new();

    for i in 0..120u64 {
        let value = i.to_le_bytes();
        let key = (i * 29) % 37;
        let mutations = [
            Mutation::Put(key, b"old"),
            Mutation::Put(key, &value),
            Mutation::Delete((key + 8) % 37),
        ];
        tree.write_batch(&mutations)?;
        log.write_batch(&mutations)?;
        model.insert(key, value.to_vec());
        model.remove(&((key + 8) % 37));

        let start = i % 31;
        let expected = model
            .range(start..=start + 7)
            .map(|(&key, value)| (key, value.clone()))
            .collect::<Vec<_>>();
        assert_eq!(tree.scan(start..=start + 7)?, expected);
        assert_eq!(log.scan(start..=start + 7)?, expected);
        assert_eq!(tree.get(start)?, model.get(&start).cloned());
        assert_eq!(log.get(start)?, model.get(&start).cloned());

        if i % 17 == 5 {
            drop(tree);
            drop(log);
            tree = LsmTree::open_with_flush_pages(&lsm_path, threshold)?;
            log = KeyedLog::open(&log_path, LogIndex::Hash)?;
        }
    }

    let edge = [
        Mutation::Put(u64::MAX, b""),
        Mutation::Put(0, b"zero"),
        Mutation::Delete(0),
    ];
    tree.write_batch(&edge)?;
    log.write_batch(&edge)?;
    model.insert(u64::MAX, Vec::new());
    model.remove(&0);
    tree.flush()?;
    drop(tree);
    drop(log);

    let tree = LsmTree::open(&lsm_path)?;
    let mut log = KeyedLog::open(&log_path, LogIndex::None)?;
    for key in (0..37).chain([u64::MAX]) {
        assert_eq!(tree.get(key)?, model.get(&key).cloned());
        assert_eq!(log.get(key)?, model.get(&key).cloned());
    }
    let expected: Vec<_> = model.into_iter().collect();
    assert_eq!(tree.scan(0..=u64::MAX)?, expected);
    assert_eq!(log.scan(0..=u64::MAX)?, expected);
    Ok(())
}

#[test]
fn bplus_index_searches_past_one_internal_page() -> io::Result<()> {
    let root = TempDir::new()?;
    let threshold = NonZeroUsize::new(300).unwrap();
    let mut tree = LsmTree::open_with_flush_pages(&root.0, threshold)?;
    // Each record fills a leaf. More than 254 leaves require two internal levels.
    let payload = [42; MAX_VALUE_BYTES];
    for n in 0..262 {
        tree.write_batch(&[Mutation::Put(n * 2, &payload)])?;
    }
    tree.flush()?;
    drop(tree);

    let tree = LsmTree::open(&root.0)?;
    for key in [0, 500, 506, 508, 510, 522] {
        assert_eq!(tree.get(key)?.as_deref(), Some(payload.as_slice()));
    }
    for missing in [1, 505, 509, 523] {
        assert_eq!(tree.get(missing)?, None);
    }
    let keys = tree
        .scan(505..=510)?
        .into_iter()
        .map(|(key, _)| key)
        .collect::<Vec<_>>();
    assert_eq!(keys, [506, 508, 510]);
    Ok(())
}

#[test]
fn recovery_replays_wal_and_respects_manifest_before_removing_orphans() -> io::Result<()> {
    let root = TempDir::new()?;
    let mut tree = LsmTree::open(&root.0)?;
    assert_eq!(
        LsmTree::open(&root.0).err().unwrap().kind(),
        ErrorKind::WouldBlock
    );
    tree.write_batch(&[Mutation::Put(3, b"first"), Mutation::Put(7, b"deleted")])?;
    tree.flush()?;
    tree.write_batch(&[Mutation::Put(3, b"newest"), Mutation::Delete(7)])?;
    drop(tree);

    // Simulate an interrupted checkpoint just before publication and a short WAL append.
    fs::copy(root.0.join("sst-1.sst"), root.0.join("sst-2.sst"))?;
    fs::write(root.0.join("wal-3.log"), [])?;
    let active = root.0.join("wal-2.log");
    fs::OpenOptions::new()
        .append(true)
        .open(&active)?
        .write_all(&[99; 17])?;

    let mut tree = LsmTree::open(&root.0)?;
    assert_eq!(tree.get(3)?, Some(b"newest".to_vec()));
    assert_eq!(tree.get(7)?, None);
    assert_eq!(fs::metadata(&active)?.len(), BLOCK_SIZE as u64);
    assert!(!root.0.join("sst-2.sst").exists());
    assert!(!root.0.join("wal-3.log").exists());
    tree.flush()?;
    assert!(!active.exists());
    assert!(!root.0.join("sst-1.sst").exists());
    assert!(root.0.join("sst-2.sst").exists());
    drop(tree);

    let tree = LsmTree::open(&root.0)?;
    assert_eq!(tree.scan(0..=10)?, vec![(3, b"newest".to_vec())]);
    Ok(())
}

#[test]
fn rejects_a_complete_corrupt_wal_page_and_an_invalid_batch() -> io::Result<()> {
    let root = TempDir::new()?;
    let mut tree = LsmTree::open(&root.0)?;
    let payload = [42; MAX_VALUE_BYTES];
    let error = tree
        .write_batch(&[Mutation::Put(1, &payload), Mutation::Put(2, b"")])
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidInput);
    assert_eq!(tree.stats().wal_bytes_written, 0);
    assert_eq!(tree.get(1)?, None);

    tree.write_batch(&[Mutation::Put(3, b"durable")])?;
    drop(tree);
    let active = root.0.join("wal-1.log");
    let mut file = fs::OpenOptions::new().write(true).open(&active)?;
    file.seek(SeekFrom::End(-1))?;
    file.write_all(b"!")?;
    drop(file);

    assert_eq!(
        LsmTree::open(&root.0).err().unwrap().kind(),
        ErrorKind::InvalidData
    );
    assert_eq!(fs::metadata(&active)?.len(), BLOCK_SIZE as u64);
    Ok(())
}

#[test]
fn detects_corruption_in_an_sst_data_page() -> io::Result<()> {
    let root = TempDir::new()?;
    let mut tree = LsmTree::open(&root.0)?;
    tree.write_batch(&[Mutation::Put(1, b"data")])?;
    tree.flush()?;
    drop(tree);

    let mut file = fs::OpenOptions::new()
        .write(true)
        .open(root.0.join("sst-1.sst"))?;
    file.seek(SeekFrom::Start(BLOCK_SIZE as u64 - 1))?;
    file.write_all(b"!")?;
    drop(file);
    let tree = LsmTree::open(&root.0)?;
    assert_eq!(tree.get(1).unwrap_err().kind(), ErrorKind::InvalidData);
    Ok(())
}
