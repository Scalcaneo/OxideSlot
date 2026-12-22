use std::cell::RefCell;
use std::fs::File;
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::block::{BLOCK_SIZE, Block, HEADER_SIZE, SLOT_SIZE};
use crate::checksum::{open_page, seal};
use crate::kv::{Entry, decode_record, encode_record};

const MAGIC: &[u8; 8] = b"OXIDSST1";
const CHILD_BYTES: usize = 12;
const FANOUT: usize = (BLOCK_SIZE - HEADER_SIZE) / (SLOT_SIZE + CHILD_BYTES);

pub(crate) struct Run {
    file: RefCell<File>,
    root: u32,
    leaves: u32,
    min: u64,
    max: u64,
}

impl Run {
    pub(crate) fn build(
        path: &Path,
        entries: impl Iterator<Item = io::Result<Entry>>,
    ) -> io::Result<u64> {
        let mut file = BufWriter::new(File::create(path)?);
        let mut page = Block::new(0);
        let mut children = Vec::new();
        let mut min = None;
        let mut max = None;
        for entry in entries {
            let (key, value) = entry?;
            if max.is_some_and(|last| key <= last) {
                return Err(invalid("SST keys must be strictly increasing"));
            }
            min.get_or_insert(key);
            let record = encode_record(key, value.as_deref())?;
            if page.insert_row(&record).is_none() {
                write_page(&mut file, &page)?;
                children.push((max.unwrap(), page.id()));
                page = Block::new(next_page(page.id())?);
                page.insert_row(&record)
                    .expect("encoded record fits an empty page");
            }
            max = Some(key);
        }
        let (Some(min), Some(max)) = (min, max) else {
            return Err(invalid("empty SST"));
        };
        write_page(&mut file, &page)?;
        children.push((max, page.id()));
        let leaves = next_page(page.id())?;
        let mut next = leaves;

        while children.len() > 1 {
            let mut parents = Vec::with_capacity(children.len().div_ceil(FANOUT));
            for chunk in children.chunks(FANOUT) {
                let mut index = Block::new(next);
                for &(upper_bound, child) in chunk {
                    let mut row = [0; CHILD_BYTES];
                    row[..8].copy_from_slice(&upper_bound.to_le_bytes());
                    row[8..].copy_from_slice(&child.to_le_bytes());
                    index.insert_row(&row).expect("index fanout fits one page");
                }
                write_page(&mut file, &index)?;
                parents.push((chunk.last().unwrap().0, next));
                next = next_page(next)?;
            }
            children = parents;
        }

        let mut metadata = [0; 28];
        metadata[..8].copy_from_slice(MAGIC);
        metadata[8..12].copy_from_slice(&leaves.to_le_bytes());
        metadata[12..20].copy_from_slice(&min.to_le_bytes());
        metadata[20..28].copy_from_slice(&max.to_le_bytes());
        let mut footer = Block::new(next);
        footer
            .insert_row(&metadata)
            .expect("metadata fits one page");
        write_page(&mut file, &footer)?;
        file.flush()?;
        file.get_ref().sync_all()?;
        Ok((u64::from(next) + 1) * BLOCK_SIZE as u64)
    }

    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let mut file = File::open(path)?;
        let length = file.metadata()?.len();
        let pages = length / BLOCK_SIZE as u64;
        if pages < 2 || !length.is_multiple_of(BLOCK_SIZE as u64) {
            return Err(invalid("invalid SST file length"));
        }
        let footer_id = u32::try_from(pages - 1).map_err(|_| invalid("SST has too many pages"))?;
        let footer = read_page(&mut file, footer_id)?;
        let metadata = footer
            .get_row(0)
            .ok_or_else(|| invalid("missing SST footer"))?;
        if metadata.len() != 28 || &metadata[..8] != MAGIC || footer.slot_count() != 1 {
            return Err(invalid("invalid SST footer"));
        }
        let leaves = u32::from_le_bytes(metadata[8..12].try_into().unwrap());
        let min = u64::from_le_bytes(metadata[12..20].try_into().unwrap());
        let max = u64::from_le_bytes(metadata[20..28].try_into().unwrap());
        if leaves == 0 || leaves > footer_id || (leaves > 1 && leaves == footer_id) || min > max {
            return Err(invalid("invalid SST page or key bounds"));
        }
        Ok(Self {
            file: RefCell::new(file),
            root: footer_id - 1,
            leaves,
            min,
            max,
        })
    }

    pub(crate) fn get(&self, key: u64) -> io::Result<Option<Option<Vec<u8>>>> {
        if !(self.min..=self.max).contains(&key) {
            return Ok(None);
        }
        let page = self.read(self.find_leaf(key)?)?;
        let Some(record) = page.get_row(lower_bound(&page, key)?) else {
            return Ok(None);
        };
        let (candidate, value) = decode_record(record)?;
        Ok((candidate == key).then(|| value.map(<[u8]>::to_vec)))
    }

    pub(crate) fn iter_from(&self, key: u64) -> io::Result<RunIter<'_>> {
        let next_leaf = if key <= self.min {
            0
        } else if key > self.max {
            self.leaves
        } else {
            self.find_leaf(key)?
        };
        Ok(RunIter {
            run: self,
            next_leaf,
            start: key,
            page: None,
            slot: 0,
        })
    }

    fn find_leaf(&self, key: u64) -> io::Result<u32> {
        let mut id = self.root;
        while id >= self.leaves {
            let page = self.read(id)?;
            let row = page
                .get_row(lower_bound(&page, key)?)
                .ok_or_else(|| invalid("missing SST separator"))?;
            let child = u32::from_le_bytes(
                row.get(8..12)
                    .ok_or_else(|| invalid("invalid SST separator"))?
                    .try_into()
                    .unwrap(),
            );
            if row.len() != CHILD_BYTES || child >= id {
                return Err(invalid("invalid SST child page"));
            }
            id = child;
        }
        Ok(id)
    }

    fn read(&self, id: u32) -> io::Result<Block> {
        read_page(&mut self.file.borrow_mut(), id)
    }
}

pub(crate) struct RunIter<'a> {
    run: &'a Run,
    next_leaf: u32,
    start: u64,
    page: Option<Block>,
    slot: u16,
}

impl Iterator for RunIter<'_> {
    type Item = io::Result<Entry>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(row) = self.page.as_ref().and_then(|page| page.get_row(self.slot)) {
            self.slot += 1;
            return Some(decode_record(row).map(|(key, value)| (key, value.map(<[u8]>::to_vec))));
        }
        if self.next_leaf == self.run.leaves {
            return None;
        }

        match self.run.read(self.next_leaf).and_then(|page| {
            let slot = lower_bound(&page, self.start)?;
            let row = page
                .get_row(slot)
                .ok_or_else(|| invalid("SST leaf has no qualifying entry"))?;
            let (key, value) = decode_record(row)?;
            let entry = (key, value.map(<[u8]>::to_vec));
            self.page = Some(page);
            self.slot = slot + 1;
            self.next_leaf += 1;
            Ok(entry)
        }) {
            Ok(entry) => Some(Ok(entry)),
            Err(error) => {
                self.next_leaf = self.run.leaves;
                self.page = None;
                Some(Err(error))
            }
        }
    }
}

fn lower_bound(page: &Block, key: u64) -> io::Result<u16> {
    let mut lo = 0;
    let mut hi = page.slot_count();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let row = page.get_row(mid).unwrap();
        let candidate = u64::from_le_bytes(
            *row.first_chunk::<8>()
                .ok_or_else(|| invalid("missing SST key"))?,
        );
        if candidate < key {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    Ok(lo)
}

fn next_page(id: u32) -> io::Result<u32> {
    id.checked_add(1)
        .ok_or_else(|| io::Error::other("SST page IDs exhausted"))
}

fn write_page(file: &mut impl Write, block: &Block) -> io::Result<()> {
    let mut bytes = *block.as_bytes();
    seal(&mut bytes);
    file.write_all(&bytes)
}

fn read_page(file: &mut File, id: u32) -> io::Result<Block> {
    let mut bytes = [0; BLOCK_SIZE];
    file.seek(SeekFrom::Start(u64::from(id) * BLOCK_SIZE as u64))?;
    file.read_exact(&mut bytes)?;
    open_page(id, bytes)
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
