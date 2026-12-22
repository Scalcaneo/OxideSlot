use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::io;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use storage_engine::block::BLOCK_SIZE;
use storage_engine::keyed_log::{KeyedLog, LogIndex};
use storage_engine::kv::Mutation;
use storage_engine::lsm::LsmTree;

const VALUE_BYTES: usize = 128;
const LOAD_BATCH: usize = 16;
const BASE_SEED: u64 = 20261221;

type Value = [u8; VALUE_BYTES];
type Rows = Vec<(u64, Vec<u8>)>;
type WriteBatch = Vec<(u64, Option<Value>)>;

#[derive(Clone, Copy)]
enum Workload {
    BulkInsert,
    ReadHeavy,
    UpdateHeavy,
    ShortRange,
    ShiftingHotRange,
}

impl Workload {
    const ALL: [Self; 5] = [
        Self::BulkInsert,
        Self::ReadHeavy,
        Self::UpdateHeavy,
        Self::ShortRange,
        Self::ShiftingHotRange,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::BulkInsert => "bulk-insert",
            Self::ReadHeavy => "read-heavy",
            Self::UpdateHeavy => "update-heavy",
            Self::ShortRange => "short-range",
            Self::ShiftingHotRange => "shifting-hot-range",
        }
    }
}

enum Step {
    Write(WriteBatch),
    Get(u64, Option<Value>),
    Scan(RangeInclusive<u64>, Rows),
}

struct Rng(u64);

impl Rng {
    // SplitMix64 with a fixed seed to make the experiment reproducible.
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut x = self.0;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
        x ^ (x >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn value(&mut self) -> Value {
        let mut value = [0; VALUE_BYTES];
        for chunk in value.chunks_exact_mut(8) {
            chunk.copy_from_slice(&self.next().to_le_bytes());
        }
        value
    }

    fn zipf(&mut self, cumulative: &[f64]) -> usize {
        let fraction = (self.next() >> 11) as f64 / (1u64 << 53) as f64;
        let draw = fraction * cumulative.last().unwrap();
        cumulative
            .partition_point(|&bound| bound <= draw)
            .min(cumulative.len() - 1)
    }
}

struct Trace {
    preload: Vec<(u64, Value)>,
    steps: Vec<Step>,
    final_rows: Rows,
}

fn make_trace(kind: Workload, records: usize, requests: usize, seed: u64) -> Trace {
    let mut rng = Rng(seed);
    let mut keys: Vec<_> = (0..records as u64).map(|key| key * 2).collect();
    for i in (1..keys.len()).rev() {
        keys.swap(i, rng.below(i + 1));
    }
    let preload: Vec<_> = keys.iter().map(|&key| (key, rng.value())).collect();
    let mut model: BTreeMap<_, _> = preload.iter().copied().collect();
    let mut weights = Vec::with_capacity(records);
    let mut mass = 0.0;
    for rank in 1..=records {
        mass += (rank as f64).powf(-0.9);
        weights.push(mass);
    }

    let mut insert = 0;
    let mut steps = Vec::with_capacity(requests);
    for i in 0..requests {
        let chance = rng.below(100);
        let key = keys[rng.zipf(&weights)];
        let step = match kind {
            Workload::BulkInsert => {
                let mut batch = Vec::with_capacity(LOAD_BATCH);
                for _ in 0..LOAD_BATCH {
                    let key = (records + insert) as u64 * 2;
                    insert += 1;
                    batch.push((key, Some(rng.value())));
                }
                Step::Write(batch)
            }
            Workload::ReadHeavy | Workload::UpdateHeavy => {
                let write_percent = if matches!(kind, Workload::ReadHeavy) {
                    5
                } else {
                    50
                };
                if chance < write_percent {
                    Step::Write(vec![(key, Some(rng.value()))])
                } else {
                    let key = if rng.below(10) == 0 { key + 1 } else { key };
                    Step::Get(key, model.get(&key).copied())
                }
            }
            Workload::ShortRange => {
                if chance < 5 {
                    let key = keys
                        .get(insert)
                        .map_or(insert as u64 * 2 + 1, |key| key + 1);
                    insert += 1;
                    Step::Write(vec![(key, Some(rng.value()))])
                } else {
                    let range = key..=key + (15 + rng.below(49) as u64) * 2;
                    let rows = model
                        .range(range.clone())
                        .map(|(&key, value)| (key, value.to_vec()))
                        .collect();
                    Step::Scan(range, rows)
                }
            }
            Workload::ShiftingHotRange => {
                let region = records.div_ceil(8);
                let start = ((i / 128) * region) % records;
                let key = if rng.below(5) < 4 {
                    ((start + rng.below(region)) % records) as u64 * 2
                } else {
                    rng.below(records) as u64 * 2
                };
                match chance {
                    0..60 => Step::Write(vec![(key, Some(rng.value()))]),
                    60..80 => Step::Write(vec![(key, None)]),
                    _ => Step::Get(key, model.get(&key).copied()),
                }
            }
        };

        if let Step::Write(batch) = &step {
            for &(key, value) in batch {
                match value {
                    Some(value) => {
                        model.insert(key, value);
                    }
                    None => {
                        model.remove(&key);
                    }
                }
            }
        }
        steps.push(step);
    }

    let final_rows = model
        .into_iter()
        .map(|(key, value)| (key, value.to_vec()))
        .collect();
    Trace {
        preload,
        steps,
        final_rows,
    }
}

#[derive(Clone, Copy)]
enum Store {
    LogScan,
    LogHash,
    Lsm,
}

impl Store {
    const ALL: [Self; 3] = [Self::LogScan, Self::LogHash, Self::Lsm];

    fn name(self) -> &'static str {
        match self {
            Self::LogScan => "log-scan",
            Self::LogHash => "log-hash",
            Self::Lsm => "lsm",
        }
    }
}

enum Engine {
    Log(KeyedLog),
    Lsm(Box<LsmTree>),
}

impl Engine {
    fn open(store: Store, path: &Path) -> io::Result<Self> {
        match store {
            Store::LogScan => Ok(Self::Log(KeyedLog::open(path, LogIndex::None)?)),
            Store::LogHash => Ok(Self::Log(KeyedLog::open(path, LogIndex::Hash)?)),
            Store::Lsm => Ok(Self::Lsm(Box::new(LsmTree::open(path)?))),
        }
    }

    fn write(&mut self, batch: &[Mutation<'_>]) -> io::Result<()> {
        match self {
            Self::Log(log) => log.write_batch(batch),
            Self::Lsm(tree) => tree.write_batch(batch),
        }
    }

    fn get(&mut self, key: u64) -> io::Result<Option<Vec<u8>>> {
        match self {
            Self::Log(log) => log.get(key),
            Self::Lsm(tree) => tree.get(key),
        }
    }

    fn scan(&mut self, range: RangeInclusive<u64>) -> io::Result<Rows> {
        match self {
            Self::Log(log) => log.scan(range),
            Self::Lsm(tree) => tree.scan(range),
        }
    }

    fn settle(&mut self) -> io::Result<()> {
        if let Self::Lsm(tree) = self {
            tree.flush()?;
        }
        Ok(())
    }

    fn bytes_written(&self, batches: usize) -> (u64, u64, u64) {
        match self {
            Self::Log(_) => (batches as u64 * BLOCK_SIZE as u64, 0, 0),
            Self::Lsm(tree) => {
                let stats = tree.stats();
                (
                    stats.wal_bytes_written,
                    stats.sst_bytes_written,
                    20 * stats.flushes,
                )
            }
        }
    }
}

fn percentile(samples: &mut [Duration], percent: usize) -> String {
    if samples.is_empty() {
        return String::new();
    }
    samples.sort_unstable();
    let rank = (samples.len() * percent).div_ceil(100);
    format!("{:.3}", samples[rank - 1].as_secs_f64() * 1e6)
}

fn data_bytes(path: &Path) -> io::Result<u64> {
    if path.is_file() {
        return Ok(fs::metadata(path)?.len());
    }
    fs::read_dir(path)?.try_fold(0, |bytes, entry| Ok(bytes + entry?.metadata()?.len()))
}

fn run(store: Store, workload: Workload, path: &Path, trace: &Trace, seed: u64) -> io::Result<()> {
    let mut engine = Engine::open(store, path)?;
    for chunk in trace.preload.chunks(LOAD_BATCH) {
        let batch: Vec<_> = chunk
            .iter()
            .map(|(key, value)| Mutation::Put(*key, value))
            .collect();
        engine.write(&batch)?;
    }
    engine.settle()?;
    drop(engine);

    let start = Instant::now();
    let mut engine = Engine::open(store, path)?;
    let reopen = start.elapsed();
    let mut elapsed = Duration::ZERO;
    let mut writes = Vec::new();
    let mut points = Vec::new();
    let mut scans = Vec::new();
    let mut mutations = 0;
    let mut logical_bytes = 0;
    for step in &trace.steps {
        let duration = match step {
            Step::Write(batch) => {
                let request: Vec<_> = batch
                    .iter()
                    .map(|(key, value)| match value {
                        Some(value) => Mutation::Put(*key, value),
                        None => Mutation::Delete(*key),
                    })
                    .collect();
                let start = Instant::now();
                engine.write(&request)?;
                let time = start.elapsed();
                writes.push(time);
                mutations += batch.len();
                logical_bytes += batch
                    .iter()
                    .map(|(_, value)| 9 + value.map_or(0, |_| VALUE_BYTES))
                    .sum::<usize>();
                time
            }
            Step::Get(key, expected) => {
                let start = Instant::now();
                let actual = engine.get(*key)?;
                let time = start.elapsed();
                assert_eq!(
                    actual.as_deref(),
                    expected.as_ref().map(Value::as_slice),
                    "get({key})"
                );
                points.push(time);
                time
            }
            Step::Scan(range, expected) => {
                let start = Instant::now();
                let actual = engine.scan(range.clone())?;
                let time = start.elapsed();
                assert_eq!(&actual, expected, "scan({range:?})");
                scans.push(time);
                time
            }
        };
        elapsed += duration;
    }

    let start = Instant::now();
    engine.settle()?;
    let settle = start.elapsed();
    let (log_bytes, sst_bytes, manifest_bytes) = engine.bytes_written(writes.len());
    let live_bytes = data_bytes(path)?;
    drop(engine);
    let mut engine = Engine::open(store, path)?;
    assert_eq!(
        engine.scan(0..=u64::MAX)?,
        trace.final_rows,
        "reopened data"
    );

    let latency = [
        percentile(&mut writes, 50),
        percentile(&mut writes, 99),
        percentile(&mut points, 50),
        percentile(&mut points, 99),
        percentile(&mut scans, 50),
        percentile(&mut scans, 99),
    ];
    println!(
        "{},{},{seed},{},{},{},{},{mutations},{:.3},{:.3},{:.3},{:.1},{},{logical_bytes},{log_bytes},{sst_bytes},{manifest_bytes},{live_bytes}",
        store.name(),
        workload.name(),
        trace.steps.len(),
        writes.len(),
        points.len(),
        scans.len(),
        reopen.as_secs_f64() * 1e3,
        elapsed.as_secs_f64() * 1e3,
        settle.as_secs_f64() * 1e3,
        trace.steps.len() as f64 / (elapsed + settle).as_secs_f64(),
        latency.join(","),
    );
    Ok(())
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(parent: &Path) -> Result<Self, Box<dyn Error>> {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let path = parent.join(format!("oxide-slot-bench-{}-{nonce}", std::process::id()));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let number = |index, default| -> Result<usize, std::num::ParseIntError> {
        args.get(index)
            .map_or(Ok(default), |arg: &String| arg.parse())
    };
    let records = number(0, 8192)?;
    let requests = number(1, 2000)?;
    let repetitions = number(2, 5)?;
    if records == 0 || requests == 0 || repetitions == 0 || args.len() > 4 {
        return Err(
            "usage: storage_bench [records] [requests] [repetitions] [scratch-parent]".into(),
        );
    }
    let parent = args.get(3).map_or_else(std::env::temp_dir, PathBuf::from);
    println!(
        "store,workload,seed,requests,write_batches,points,scans,mutations,reopen_ms,request_ms,settle_ms,requests_per_second,write_p50_us,write_p99_us,point_p50_us,point_p99_us,scan_p50_us,scan_p99_us,logical_write_bytes,log_write_bytes,sst_write_bytes,manifest_write_bytes,live_bytes"
    );
    for repetition in 0..repetitions {
        for workload in Workload::ALL {
            let seed = BASE_SEED + repetition as u64;
            let trace = make_trace(workload, records, requests, seed);
            for offset in 0..Store::ALL.len() {
                let store = Store::ALL[(offset + repetition) % Store::ALL.len()];
                let scratch = Scratch::new(&parent)?;
                run(store, workload, &scratch.0.join("database"), &trace, seed)?;
            }
        }
    }
    Ok(())
}
