use std::collections::HashMap;
use std::io;

use crate::block::Block;
use crate::disk_manager::DiskManager;
use crate::lru_replacer::LRUReplacer;

struct Frame {
    block_id: u32,
    block: Block,
    pin_count: usize,
    dirty: bool,
}

/// A fixed-capacity page cache. Callers release each successful fetch with `unpin_page`.
pub struct BufferPoolManager {
    frames: Vec<Frame>,
    blocks_table: HashMap<u32, usize>,
    disk: DiskManager,
    replacer: LRUReplacer,
    capacity: usize,
}

impl BufferPoolManager {
    pub fn new(capacity: usize, disk: DiskManager) -> Self {
        Self {
            frames: Vec::with_capacity(capacity),
            blocks_table: HashMap::with_capacity(capacity),
            disk,
            replacer: LRUReplacer::new(capacity),
            capacity,
        }
    }

    /// Return `Ok(None)` when no frame is available. I/O errors leave the current pages cached.
    pub fn fetch_page(&mut self, block_id: u32) -> io::Result<Option<&mut Block>> {
        if let Some(&index) = self.blocks_table.get(&block_id) {
            let frame = &mut self.frames[index];
            frame.pin_count += 1;
            self.replacer.pin(index);
            return Ok(Some(&mut frame.block));
        }

        let index = if self.frames.len() < self.capacity {
            self.frames.len()
        } else if let Some(index) = self.replacer.least_recent() {
            index
        } else {
            return Ok(None);
        };

        let block = self.disk.read_block(block_id)?;
        let frame = Frame {
            block_id,
            block,
            pin_count: 1,
            dirty: false,
        };

        if index == self.frames.len() {
            self.frames.push(frame);
        } else {
            self.flush_frame(index)?;
            self.blocks_table.remove(&self.frames[index].block_id);
            self.replacer.pin(index);
            self.frames[index] = frame;
        }
        self.blocks_table.insert(block_id, index);
        Ok(Some(&mut self.frames[index].block))
    }

    /// Mark a finished access dirty if it modified the page.
    pub fn unpin_page(&mut self, block_id: u32, dirty: bool) -> bool {
        let Some(&index) = self.blocks_table.get(&block_id) else {
            return false;
        };

        let frame = &mut self.frames[index];
        if frame.pin_count == 0 {
            return false;
        }
        frame.pin_count -= 1;
        frame.dirty |= dirty;
        if frame.pin_count == 0 {
            self.replacer.unpin(index);
        }
        true
    }

    /// Write dirty frames and sync the data file.
    pub fn flush_all(&mut self) -> io::Result<()> {
        for index in 0..self.frames.len() {
            self.flush_frame(index)?;
        }
        self.disk.sync()
    }

    pub(crate) fn block_count(&self) -> io::Result<u64> {
        self.disk.block_count()
    }

    pub(crate) fn append_block(&mut self, block: &Block) -> io::Result<()> {
        self.disk.append_block(block)
    }

    fn flush_frame(&mut self, index: usize) -> io::Result<()> {
        let frame = &mut self.frames[index];
        if frame.dirty {
            self.disk.write_block(frame.block_id, &frame.block)?;
            frame.dirty = false;
        }
        Ok(())
    }
}
