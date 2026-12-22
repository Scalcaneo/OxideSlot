use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::io;

use crate::kv::Entry;

pub(crate) type Source<'a> = Box<dyn Iterator<Item = io::Result<Entry>> + 'a>;

/// Merge sorted streams. The first source wins when multiple streams contain a key.
pub(crate) struct Merge<'a> {
    sources: Vec<Source<'a>>,
    heads: Vec<Option<Entry>>,
    queue: BinaryHeap<Reverse<(u64, usize)>>,
}

impl<'a> Merge<'a> {
    pub(crate) fn new(sources: Vec<Source<'a>>) -> io::Result<Self> {
        let mut merge = Self {
            heads: vec![None; sources.len()],
            sources,
            queue: BinaryHeap::new(),
        };
        for index in 0..merge.sources.len() {
            merge.advance(index)?;
        }
        Ok(merge)
    }

    fn advance(&mut self, source: usize) -> io::Result<()> {
        if let Some(entry) = self.sources[source].next().transpose()? {
            self.queue.push(Reverse((entry.0, source)));
            self.heads[source] = Some(entry);
        }
        Ok(())
    }

    fn take_entry(&mut self, key: u64, source: usize) -> io::Result<Entry> {
        let entry = self.heads[source].take().unwrap();
        self.advance(source)?;
        while let Some(&Reverse((candidate, duplicate))) = self.queue.peek() {
            if candidate != key {
                break;
            }
            self.queue.pop();
            self.heads[duplicate] = None;
            self.advance(duplicate)?;
        }
        Ok(entry)
    }
}

impl Iterator for Merge<'_> {
    type Item = io::Result<Entry>;

    fn next(&mut self) -> Option<Self::Item> {
        let Reverse((key, source)) = self.queue.pop()?;
        let result = self.take_entry(key, source);
        if result.is_err() {
            self.queue.clear();
        }
        Some(result)
    }
}
