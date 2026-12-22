use std::collections::{BTreeMap, HashMap};
use std::io;
use std::ops::RangeInclusive;
use std::path::Path;

use crate::append_log::{AppendLog, RecordId};
use crate::kv::{Mutation, append_records, decode_record, encode_batch};

#[derive(Clone, Copy, Debug)]
pub enum LogIndex {
    /// Point reads walk pages newest first.
    None,
    /// An in-memory hash index, rebuilt from the log on every open.
    Hash,
}

/// A keyed view of the append-only log. Updates and deletions append more records.
pub struct KeyedLog {
    log: AppendLog,
    index: Option<HashMap<u64, RecordId>>,
}

impl KeyedLog {
    pub fn open(path: impl AsRef<Path>, index: LogIndex) -> io::Result<Self> {
        let mut log = AppendLog::open(path)?;
        let index = match index {
            LogIndex::None => None,
            LogIndex::Hash => {
                let mut locations = HashMap::new();
                for page in log.scan_pages()? {
                    let page = page?;
                    for (slot, row) in page.rows().enumerate() {
                        let (key, value) = decode_record(row)?;
                        let id = RecordId {
                            block_id: page.id(),
                            slot_id: slot as u16,
                        };
                        update_index(&mut locations, key, value, id);
                    }
                }
                Some(locations)
            }
        };
        Ok(Self { log, index })
    }

    /// Commit a nonempty batch that fits on a single slotted page.
    pub fn write_batch(&mut self, mutations: &[Mutation<'_>]) -> io::Result<()> {
        let records = encode_batch(mutations)?;
        let block_id = append_records(&mut self.log, &records)?;
        if let Some(index) = &mut self.index {
            for (slot, record) in records.iter().enumerate() {
                let (key, value) = decode_record(record)?;
                update_index(
                    index,
                    key,
                    value,
                    RecordId {
                        block_id,
                        slot_id: slot as u16,
                    },
                );
            }
        }
        Ok(())
    }

    pub fn get(&mut self, key: u64) -> io::Result<Option<Vec<u8>>> {
        if let Some(index) = &self.index {
            return match index.get(&key) {
                Some(&id) => self.read_indexed(id, key).map(Some),
                None => Ok(None),
            };
        }

        for page in self.log.newest_pages()? {
            let page = page?;
            for slot in (0..page.slot_count()).rev() {
                let (candidate, value) = decode_record(page.get_row(slot).unwrap())?;
                if candidate == key {
                    return Ok(value.map(<[u8]>::to_vec));
                }
            }
        }
        Ok(None)
    }

    pub fn scan(&mut self, range: RangeInclusive<u64>) -> io::Result<Vec<(u64, Vec<u8>)>> {
        if range.is_empty() {
            return Ok(Vec::new());
        }
        if let Some(index) = &self.index {
            let mut entries: Vec<_> = index
                .iter()
                .filter(|(key, _)| range.contains(key))
                .map(|(&key, &id)| (key, id))
                .collect();
            entries.sort_unstable_by_key(|&(key, _)| key);
            return entries
                .into_iter()
                .map(|(key, id)| Ok((key, self.read_indexed(id, key)?)))
                .collect();
        }

        let mut visible = BTreeMap::new();
        for page in self.log.scan_pages()? {
            for row in page?.rows() {
                let (key, value) = decode_record(row)?;
                if range.contains(&key) {
                    match value {
                        Some(value) => {
                            visible.insert(key, value.to_vec());
                        }
                        None => {
                            visible.remove(&key);
                        }
                    }
                }
            }
        }
        Ok(visible.into_iter().collect())
    }

    fn read_indexed(&mut self, id: RecordId, key: u64) -> io::Result<Vec<u8>> {
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "log index points to an invalid record",
            )
        };
        let row = self.log.get(id)?.ok_or_else(invalid)?;
        let (actual_key, value) = decode_record(&row)?;
        match value {
            Some(value) if key == actual_key => Ok(value.to_vec()),
            _ => Err(invalid()),
        }
    }
}

fn update_index(index: &mut HashMap<u64, RecordId>, key: u64, value: Option<&[u8]>, id: RecordId) {
    if value.is_some() {
        index.insert(key, id);
    } else {
        index.remove(&key);
    }
}
