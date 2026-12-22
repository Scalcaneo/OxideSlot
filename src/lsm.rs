use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

use crate::append_log::AppendLog;
use crate::block::BLOCK_SIZE;
use crate::checksum::crc32;
use crate::kv::{Mutation, append_records, decode_record, encode_batch};
use crate::merge::{Merge, Source};
use crate::sstable::Run;

const MANIFEST_MAGIC: &[u8; 8] = b"OXIDLSM1";
const DEFAULT_FLUSH_PAGES: NonZeroUsize = NonZeroUsize::new(32).unwrap();

#[derive(Clone, Copy, Debug, Default)]
pub struct LsmStats {
    pub wal_bytes_written: u64,
    pub sst_bytes_written: u64,
    pub flushes: u64,
    pub merged_runs: u64,
}

struct SortedRun {
    generation: u64,
    table: Run,
}

/// A single-owner LSM with a B-tree memtable and size-tiered immutable SSTables.
pub struct LsmTree {
    path: PathBuf,
    dir: File,
    _lock: File,
    wal: AppendLog,
    wal_pages: usize,
    flush_pages: NonZeroUsize,
    flushed: u64,
    memtable: BTreeMap<u64, Option<Vec<u8>>>,
    // A binary carry on each flush keeps at most one run per tier, newest first.
    runs: Vec<SortedRun>,
    stats: LsmStats,
    publication_failed: bool,
}

impl LsmTree {
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        Self::open_with_flush_pages(path, DEFAULT_FLUSH_PAGES)
    }

    pub fn open_with_flush_pages(path: impl AsRef<Path>, pages: NonZeroUsize) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        fs::create_dir_all(&path)?;
        let dir = File::open(&path)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.join("LOCK"))?;
        lock.try_lock().map_err(io::Error::from)?;

        let manifest = path.join("MANIFEST");
        let flushed = match fs::read(&manifest) {
            Ok(bytes) => parse_manifest(&bytes)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                for entry in fs::read_dir(&path)? {
                    if generation_file(&entry?.file_name().to_string_lossy()).is_some() {
                        return Err(invalid(
                            "cannot initialize a missing manifest beside LSM data files",
                        ));
                    }
                }
                publish_manifest(&path, &dir, 0)?;
                0
            }
            Err(error) => return Err(error),
        };

        let active_generation = next_generation(flushed)?;
        let active_path = wal_path(&path, active_generation);
        if flushed > 0 && !active_path.try_exists()? {
            return Err(invalid("manifest references a missing WAL"));
        }
        let mut wal = AppendLog::open_wal(&active_path)?;
        dir.sync_all()?;
        let mut runs = Vec::new();
        let mut end = flushed;
        for tier in 0..u64::BITS {
            let width = 1u64 << tier;
            if flushed & width != 0 {
                let table = Run::open(&sst_path(&path, end))?;
                runs.push(SortedRun {
                    generation: end,
                    table,
                });
                end -= width;
            }
        }

        let mut memtable = BTreeMap::new();
        let mut wal_pages = 0;
        for page in wal.scan_pages()? {
            for row in page?.rows() {
                let (key, value) = decode_record(row)?;
                memtable.insert(key, value.map(<[u8]>::to_vec));
            }
            wal_pages += 1;
        }

        let tree = Self {
            path,
            dir,
            _lock: lock,
            wal,
            wal_pages,
            flush_pages: pages,
            flushed,
            memtable,
            runs,
            stats: LsmStats::default(),
            publication_failed: false,
        };
        tree.cleanup()?;
        Ok(tree)
    }

    /// Commit a nonempty batch that fits on one WAL page.
    pub fn write_batch(&mut self, mutations: &[Mutation<'_>]) -> io::Result<()> {
        self.check_ready()?;
        let records = encode_batch(mutations)?;
        if self.wal_pages >= self.flush_pages.get() {
            self.flush()?;
        }

        append_records(&mut self.wal, &records)?;
        self.wal_pages += 1;
        self.stats.wal_bytes_written += BLOCK_SIZE as u64;
        for &mutation in mutations {
            match mutation {
                Mutation::Put(key, value) => {
                    self.memtable.insert(key, Some(value.to_vec()));
                }
                Mutation::Delete(key) => {
                    self.memtable.insert(key, None);
                }
            }
        }
        Ok(())
    }

    pub fn get(&self, key: u64) -> io::Result<Option<Vec<u8>>> {
        self.check_ready()?;
        if let Some(value) = self.memtable.get(&key) {
            return Ok(value.clone());
        }
        for run in &self.runs {
            if let Some(value) = run.table.get(key)? {
                return Ok(value);
            }
        }
        Ok(None)
    }

    pub fn scan(&self, range: RangeInclusive<u64>) -> io::Result<Vec<(u64, Vec<u8>)>> {
        self.check_ready()?;
        let mut rows = Vec::new();
        if !range.is_empty() {
            for entry in self.merge(*range.start(), self.runs.len())? {
                let (key, value) = entry?;
                if key > *range.end() {
                    break;
                }
                if let Some(value) = value {
                    rows.push((key, value));
                }
            }
        }
        Ok(rows)
    }

    /// Checkpoint the WAL and compact every occupied lower tier in one sorted merge.
    pub fn flush(&mut self) -> io::Result<()> {
        self.check_ready()?;
        if self.memtable.is_empty() {
            return Ok(());
        }
        let generation = next_generation(self.flushed)?;
        let next_wal_path = wal_path(&self.path, next_generation(generation)?);
        let merged = self.flushed.trailing_ones() as usize;
        let temp_table = self.path.join("sst.tmp");
        let bytes = Run::build(&temp_table, self.merge(0, merged)?)?;

        let path = sst_path(&self.path, generation);
        fs::rename(&temp_table, &path)?;
        let new_table = Run::open(&path)?;
        let new_wal = AppendLog::open_wal(&next_wal_path)?;
        if fs::metadata(&next_wal_path)?.len() != 0 {
            return Err(invalid("unexpected entries in next WAL"));
        }
        self.dir.sync_all()?;

        // Keep the old WAL and SSTs until the replacement manifest is durable.
        if let Err(error) = publish_manifest(&self.path, &self.dir, generation) {
            self.publication_failed = true;
            return Err(error);
        }

        self.flushed = generation;
        self.wal = new_wal;
        self.wal_pages = 0;
        self.memtable.clear();
        self.runs.splice(
            ..merged,
            [SortedRun {
                generation,
                table: new_table,
            }],
        );
        self.stats.flushes += 1;
        self.stats.merged_runs += merged as u64;
        self.stats.sst_bytes_written += bytes;
        self.cleanup()
    }

    pub fn stats(&self) -> LsmStats {
        self.stats
    }

    fn merge(&self, start: u64, count: usize) -> io::Result<Merge<'_>> {
        let memtable = self
            .memtable
            .range(start..)
            .map(|(&key, value)| Ok((key, value.clone())));
        let mut sources: Vec<Source<'_>> = Vec::with_capacity(count + 1);
        sources.push(Box::new(memtable));
        for run in &self.runs[..count] {
            sources.push(Box::new(run.table.iter_from(start)?));
        }
        Merge::new(sources)
    }

    fn check_ready(&self) -> io::Result<()> {
        if self.publication_failed {
            return Err(io::Error::other(
                "reopen after an uncertain manifest publication",
            ));
        }
        Ok(())
    }

    fn cleanup(&self) -> io::Result<()> {
        let active = self.flushed + 1;
        for entry in fs::read_dir(&self.path)? {
            let entry = entry?;
            let name = entry.file_name();
            let obsolete = match generation_file(&name.to_string_lossy()) {
                Some((true, generation)) => generation != active,
                Some((false, generation)) => {
                    !self.runs.iter().any(|run| run.generation == generation)
                }
                None => false,
            };
            if obsolete {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }
}

fn generation_file(name: &str) -> Option<(bool, u64)> {
    let (generation, wal) = match name.split_once('-')? {
        ("wal", rest) => (rest.strip_suffix(".log")?, true),
        ("sst", rest) => (rest.strip_suffix(".sst")?, false),
        _ => return None,
    };
    let id = generation.parse::<u64>().ok()?;
    (id.to_string() == generation).then_some((wal, id))
}

fn wal_path(dir: &Path, generation: u64) -> PathBuf {
    dir.join(format!("wal-{generation}.log"))
}

fn sst_path(dir: &Path, generation: u64) -> PathBuf {
    dir.join(format!("sst-{generation}.sst"))
}

fn next_generation(generation: u64) -> io::Result<u64> {
    generation
        .checked_add(1)
        .ok_or_else(|| io::Error::other("LSM generations exhausted"))
}

fn publish_manifest(path: &Path, dir: &File, generation: u64) -> io::Result<()> {
    let temp = path.join("manifest.tmp");
    let mut bytes = [0; 20];
    bytes[..8].copy_from_slice(MANIFEST_MAGIC);
    bytes[8..16].copy_from_slice(&generation.to_le_bytes());
    let crc = crc32(&bytes[..16]);
    bytes[16..].copy_from_slice(&crc.to_le_bytes());
    let mut file = File::create(&temp)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    fs::rename(&temp, path.join("MANIFEST"))?;
    dir.sync_all()
}

fn parse_manifest(bytes: &[u8]) -> io::Result<u64> {
    if bytes.len() != 20
        || &bytes[..8] != MANIFEST_MAGIC
        || u32::from_le_bytes(bytes[16..].try_into().unwrap()) != crc32(&bytes[..16])
    {
        return Err(invalid("invalid LSM manifest"));
    }
    Ok(u64::from_le_bytes(bytes[8..16].try_into().unwrap()))
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
