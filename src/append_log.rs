use std::io;
use std::path::Path;

use crate::block::{Block, SlotID};
use crate::buffer_cache::BufferPoolManager;
use crate::disk_manager::DiskManager;

const CACHE_PAGES: usize = 8;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecordId {
    pub block_id: u32,
    pub slot_id: SlotID,
}

/// An append-only file of immutable slotted pages.
pub struct AppendLog {
    buffer: BufferPoolManager,
}

impl AppendLog {
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        Ok(Self {
            buffer: BufferPoolManager::new(CACHE_PAGES, DiskManager::new(path)?),
        })
    }

    pub(crate) fn open_wal(path: &Path) -> io::Result<Self> {
        Ok(Self {
            buffer: BufferPoolManager::new(CACHE_PAGES, DiskManager::open_wal(path)?),
        })
    }

    pub fn append(&mut self, row: &[u8]) -> io::Result<RecordId> {
        Ok(RecordId {
            block_id: self.append_page(&[row])?,
            slot_id: 0,
        })
    }

    /// Append a nonempty batch that fits on one page. Slots follow the input order.
    pub fn append_page(&mut self, rows: &[&[u8]]) -> io::Result<u32> {
        if rows.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "empty page batch",
            ));
        }
        let block_id = u32::try_from(self.buffer.block_count()?)
            .map_err(|_| io::Error::other("the log is out of page IDs"))?;
        let mut block = Block::new(block_id);
        for row in rows {
            block.insert_row(row).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "rows do not fit on one page")
            })?;
        }
        self.buffer.append_block(&block)?;
        Ok(block_id)
    }

    /// Read a row by its stable page and slot ID.
    pub fn get(&mut self, id: RecordId) -> io::Result<Option<Vec<u8>>> {
        match self.with_page(id.block_id, |block| {
            block.get_row(id.slot_id).map(<[u8]>::to_vec)
        }) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            result => result,
        }
    }

    /// Stream pages in append order. Iterate each page's rows in slot order.
    pub fn scan_pages(&mut self) -> io::Result<impl Iterator<Item = io::Result<Block>> + '_> {
        let count = self.buffer.block_count()?;
        Ok((0..count).map(|id| self.with_page(id as u32, Block::clone)))
    }

    pub(crate) fn newest_pages(
        &mut self,
    ) -> io::Result<impl Iterator<Item = io::Result<Block>> + '_> {
        let count = self.buffer.block_count()?;
        Ok((0..count)
            .rev()
            .map(|id| self.with_page(id as u32, Block::clone)))
    }

    fn with_page<T>(&mut self, id: u32, read: impl FnOnce(&Block) -> T) -> io::Result<T> {
        let block = self
            .buffer
            .fetch_page(id)?
            .ok_or_else(|| io::Error::other("no available buffer frame"))?;
        let result = read(block);
        self.buffer.unpin_page(id, false);
        Ok(result)
    }
}
