use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use storage_engine::append_log::{AppendLog, RecordId};
use storage_engine::block::{BLOCK_SIZE, Block};
use storage_engine::buffer_cache::BufferPoolManager;
use storage_engine::disk_manager::DiskManager;

struct TempDb(PathBuf);

impl TempDb {
    fn new() -> io::Result<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let number = NEXT.fetch_add(1, Ordering::Relaxed);
            let directory = std::env::temp_dir()
                .join(format!("oxide-slot-test-{}-{number}", std::process::id()));
            match fs::create_dir(&directory) {
                Ok(()) => return Ok(Self(directory)),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
    }

    fn path(&self) -> PathBuf {
        self.0.join("test.log")
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn seed_pages(path: &Path, count: u32) -> io::Result<DiskManager> {
    let mut disk = DiskManager::new(path)?;
    for id in 0..count {
        disk.append_block(&Block::new(id))?;
    }
    Ok(disk)
}

#[test]
fn append_reopen_and_scan_preserve_earlier_pages() -> io::Result<()> {
    let db = TempDb::new()?;
    let path = db.path();
    {
        let mut log = AppendLog::open(&path)?;
        assert_eq!(log.append_page(&[b"first", b"", b"third"])?, 0);
    }
    let original_page = fs::read(&path)?;

    let mut log = AppendLog::open(&path)?;
    let too_large = [0; BLOCK_SIZE];
    assert_eq!(
        log.append_page(&[b"fits", &too_large]).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(
        log.append_page(&[]).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(fs::read(&path)?, original_page);

    // More pages than the read cache holds.
    for block_id in 1..=12 {
        assert_eq!(
            log.append(b"later")?,
            RecordId {
                block_id,
                slot_id: 0
            }
        );
    }
    assert_eq!(
        log.get(RecordId {
            block_id: 0,
            slot_id: 1
        })?,
        Some(Vec::new())
    );
    assert_eq!(
        log.get(RecordId {
            block_id: 0,
            slot_id: 3
        })?,
        None
    );
    assert_eq!(
        log.get(RecordId {
            block_id: 13,
            slot_id: 0
        })?,
        None
    );

    let pages = log.scan_pages()?.collect::<io::Result<Vec<_>>>()?;
    assert_eq!(
        pages.iter().map(Block::id).collect::<Vec<_>>(),
        (0..=12).collect::<Vec<_>>()
    );
    assert_eq!(
        pages[0].rows().collect::<Vec<_>>(),
        [b"first".as_slice(), b"", b"third"]
    );
    assert_eq!(pages[12].get_row(0), Some(b"later".as_slice()));
    assert_eq!(&fs::read(&path)?[..BLOCK_SIZE], &original_page);
    Ok(())
}

#[test]
fn full_slotted_pages_round_trip_without_overlapping_the_directory() -> io::Result<()> {
    let mut block = Block::new(5);
    let payload = [42; BLOCK_SIZE - 24 - 4];
    assert_eq!(block.insert_row(&payload), Some(0));
    assert_eq!(block.insert_row(b""), None);
    assert_eq!(
        Block::from_bytes(5, *block.as_bytes())?.get_row(0),
        Some(payload.as_slice())
    );

    let mut blocks_of_empty_rows = Block::new(6);
    for slot in 0..((BLOCK_SIZE - 24) / 4) as u16 {
        assert_eq!(blocks_of_empty_rows.insert_row(b""), Some(slot));
    }
    assert_eq!(blocks_of_empty_rows.insert_row(b""), None);
    assert_eq!(
        Block::from_bytes(6, *blocks_of_empty_rows.as_bytes())?
            .rows()
            .count(),
        (BLOCK_SIZE - 24) / 4
    );
    Ok(())
}

#[test]
fn malformed_pages_fail_without_modifying_the_file() -> io::Result<()> {
    let db = TempDb::new()?;
    let path = db.path();
    fs::write(&path, [1, 2, 3])?;
    assert_eq!(
        AppendLog::open(&path).err().unwrap().kind(),
        ErrorKind::InvalidData
    );
    assert_eq!(fs::read(&path)?, [1, 2, 3]);

    let mut block = Block::new(0);
    block.insert_row(b"payload").unwrap();
    let mut bytes = *block.as_bytes();
    bytes[24..26].copy_from_slice(&u16::MAX.to_le_bytes());
    fs::write(&path, bytes)?;
    let mut log = AppendLog::open(&path)?;
    assert_eq!(
        log.get(RecordId {
            block_id: 0,
            slot_id: 0
        })
        .unwrap_err()
        .kind(),
        ErrorKind::InvalidData
    );
    assert_eq!(fs::read(&path)?, bytes);
    Ok(())
}

#[test]
fn disk_manager_rejects_competing_owners_and_nonsequential_appends() -> io::Result<()> {
    let db = TempDb::new()?;
    let path = db.path();
    let mut disk = DiskManager::new(&path)?;
    assert_eq!(
        DiskManager::new(&path).err().unwrap().kind(),
        ErrorKind::WouldBlock
    );
    assert_eq!(
        disk.append_block(&Block::new(1)).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(disk.block_count()?, 0);
    disk.append_block(&Block::new(0))?;
    drop(disk);
    assert_eq!(DiskManager::new(&path)?.block_count()?, 1);
    Ok(())
}

#[test]
fn buffer_pool_retains_pinned_pages_and_reuses_lru_frames() -> io::Result<()> {
    let db = TempDb::new()?;
    let mut pool = BufferPoolManager::new(2, seed_pages(&db.path(), 3)?);
    assert_eq!(pool.fetch_page(0)?.unwrap().id(), 0);
    assert_eq!(pool.fetch_page(1)?.unwrap().id(), 1);
    assert_eq!(pool.fetch_page(0)?.unwrap().id(), 0);
    assert!(pool.unpin_page(0, false));
    assert!(pool.fetch_page(2)?.is_none());
    assert!(pool.unpin_page(0, false));
    assert!(!pool.unpin_page(0, false));
    assert!(pool.unpin_page(1, false));

    // Page zero was the first to become evictable. Pin both survivors to
    // verify that a fetch for page zero now requires an unavailable frame.
    assert_eq!(pool.fetch_page(2)?.unwrap().id(), 2);
    assert_eq!(pool.fetch_page(1)?.unwrap().id(), 1);
    assert!(pool.fetch_page(0)?.is_none());
    assert!(pool.unpin_page(1, false));
    assert!(pool.unpin_page(2, false));

    for id in (0..3).cycle().take(30) {
        assert_eq!(pool.fetch_page(id)?.unwrap().id(), id);
        assert!(pool.unpin_page(id, false));
    }
    Ok(())
}

#[test]
fn buffer_pool_keeps_dirty_pages_after_failed_fetch_and_writes_them_back() -> io::Result<()> {
    let db = TempDb::new()?;
    let path = db.path();
    let mut pool = BufferPoolManager::new(1, seed_pages(&path, 2)?);
    pool.fetch_page(0)?.unwrap().insert_row(b"dirty").unwrap();
    assert!(pool.unpin_page(0, true));
    assert_eq!(
        pool.fetch_page(2).err().unwrap().kind(),
        ErrorKind::NotFound
    );
    assert_eq!(
        pool.fetch_page(0)?.unwrap().get_row(0),
        Some(b"dirty".as_slice())
    );
    assert!(pool.unpin_page(0, false));

    pool.fetch_page(1)?.unwrap().insert_row(b"flushed").unwrap();
    assert!(pool.unpin_page(1, true));
    pool.flush_all()?;
    drop(pool);

    let mut disk = DiskManager::new(&path)?;
    assert_eq!(disk.read_block(0)?.get_row(0), Some(b"dirty".as_slice()));
    assert_eq!(disk.read_block(1)?.get_row(0), Some(b"flushed".as_slice()));
    Ok(())
}
