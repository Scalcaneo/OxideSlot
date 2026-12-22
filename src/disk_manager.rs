use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::block::{BLOCK_SIZE, Block};
use crate::checksum::{open_page, seal};

const PAGE_BYTES: u64 = BLOCK_SIZE as u64;

/// Fixed-size page I/O with exclusive ownership of the data file.
pub struct DiskManager {
    file: File,
    append_failed: bool,
    wal: bool,
}

impl DiskManager {
    pub fn new(path: impl AsRef<Path>) -> io::Result<Self> {
        Self::open_file(path.as_ref(), false)
    }

    pub(crate) fn open_wal(path: &Path) -> io::Result<Self> {
        Self::open_file(path, true)
    }

    fn open_file(path: &Path, wal: bool) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "database path must point to a regular file",
            ));
        }
        file.try_lock().map_err(io::Error::from)?;

        // WAL commits are synced a full page at a time. Recover a partial final
        // write before decoding any complete, checksummed pages.
        let length = file.metadata()?.len();
        if wal && !length.is_multiple_of(PAGE_BYTES) {
            file.set_len(length - length % PAGE_BYTES)?;
            file.sync_data()?;
        }

        let disk = Self {
            file,
            append_failed: false,
            wal,
        };
        disk.block_count()?;
        Ok(disk)
    }

    pub fn block_count(&self) -> io::Result<u64> {
        let length = self.file.metadata()?.len();
        if !length.is_multiple_of(PAGE_BYTES) || length / PAGE_BYTES > u64::from(u32::MAX) + 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "data file size does not match a whole number of addressable pages",
            ));
        }
        Ok(length / PAGE_BYTES)
    }

    pub fn read_block(&mut self, block_id: u32) -> io::Result<Block> {
        self.seek_to_block(block_id)?;
        let mut bytes = [0; BLOCK_SIZE];
        self.file.read_exact(&mut bytes)?;
        if self.wal {
            open_page(block_id, bytes)
        } else {
            Block::from_bytes(block_id, bytes)
        }
    }

    /// Write an existing page. Call `sync` to persist the write.
    pub fn write_block(&mut self, block_id: u32, block: &Block) -> io::Result<()> {
        if block.id() != block_id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "page ID mismatch",
            ));
        }
        self.seek_to_block(block_id)?;
        self.write_page(block)
    }

    /// Append a page and sync its contents before returning.
    pub fn append_block(&mut self, block: &Block) -> io::Result<()> {
        if self.append_failed {
            return Err(io::Error::other(
                "a previous append could not be rolled back",
            ));
        }
        let count = self.block_count()?;
        if u64::from(block.id()) != count {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "appended page ID must match the end of the file",
            ));
        }

        let length = count * PAGE_BYTES;
        self.file.seek(SeekFrom::Start(length))?;
        if let Err(error) = self.write_page(block).and_then(|()| self.sync()) {
            if let Err(rollback) = self.file.set_len(length).and_then(|()| self.sync()) {
                self.append_failed = true;
                return Err(io::Error::other(format!(
                    "append failed ({error}) and rollback failed ({rollback})"
                )));
            }
            return Err(error);
        }
        Ok(())
    }

    pub fn sync(&self) -> io::Result<()> {
        self.file.sync_data()
    }

    fn write_page(&mut self, block: &Block) -> io::Result<()> {
        if self.wal {
            let mut bytes = *block.as_bytes();
            seal(&mut bytes);
            self.file.write_all(&bytes)
        } else {
            self.file.write_all(block.as_bytes())
        }
    }

    fn seek_to_block(&mut self, block_id: u32) -> io::Result<()> {
        if u64::from(block_id) >= self.block_count()? {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("page {block_id} is outside the data file"),
            ));
        }
        self.file
            .seek(SeekFrom::Start(u64::from(block_id) * PAGE_BYTES))?;
        Ok(())
    }
}
