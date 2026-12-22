# Append log versus a B+ tree-indexed LSM

## Design

The SSTable engine combines the ordered, write-ahead-logged memory component of an LSM tree with a static B+ tree in each immutable run. It uses Rust's `BTreeMap` for the memtable. Leaves hold 4 KiB checksum-protected slotted pages. The writer bulk-loads parent pages with a maximum key and child page ID for each child. A footer identifies the leaf extent and contains the run's key bounds. The page before the footer is the root. Point reads descend the tree, and ordered scans find their first leaf and continue through adjacent leaves. A heap merges streams in key order and gives the newest value or tombstone precedence at each key. [Petrov, *Database Internals*, chapters 4 and 7](https://www.oreilly.com/library/view/database-internals/9781492040330/) · [O'Neil et al., *The Log-Structured Merge-Tree*](https://dsf.berkeley.edu/cs286/papers/lsm-acta1996.pdf) · [LevelDB table format](https://github.com/google/leveldb/blob/main/doc/table_format.md) · [RocksDB index block format](https://github.com/meta/rocksdb/wiki/Index-Block-Format)

Each commit syncs one WAL page. Once the WAL holds 32 committed pages, the next write checkpoints the current generation. Callers can also request a flush. For each flushed generation, the engine merges occupied lower tiers and publishes one replacement run. Tiers are sized by the number of flush generations they cover, so repeated keys can shrink the physical run. It syncs the replacement run and new WAL directory entry before atomically replacing the checksummed manifest. Only then does it remove retired files. Reopening discards an incomplete last WAL page and rejects corruption in a complete page. Recovery tests cover WAL replay and an interrupted checkpoint before manifest publication.

This prototype runs compaction on the caller's thread. RocksDB's leveled compaction selects overlapping key-range files, and vLSM studies how the size and overlap of those files affect write stalls and read and write tail latency. Those implementations motivate measuring p99 and both live and written bytes here. Run partitioning, table filters, background compaction, compression, and a dedicated SST block cache are outside this experiment. Tombstones remain in compacted runs. [RocksDB leveled compaction](https://github.com/meta/rocksdb/wiki/Leveled-Compaction) · [RocksDB compaction output alignment](https://rocksdb.org/blog/2022/10/31/align-compaction-output-file.html) · [vLSM, 2024](https://arxiv.org/abs/2407.15581)

## Method

| Trace | Request mix | Key selection and analogue |
| --- | --- | --- |
| Bulk insert | 100% writes in batches of 16 rows | Ascending new keys, like batched ingestion |
| Read-heavy | 95% point reads, 5% overwrites | Zipf exponent 0.9 over shuffled key ranks, with 10% of reads targeting absent keys |
| Update-heavy | 50% point reads, 50% overwrites | Same key distribution as read-heavy, like session or metadata updates |
| Short range | 95% scans, 5% inserts | Zipfian start, uniform width of 16–64 initial key positions, with inserts into gaps in the starting keyspace |
| Shifting hot range | 60% upserts, 20% deletes, 20% reads | 80% of requests choose one of eight contiguous regions that rotates every 128 requests, like churn in a moving hot partition |

The read, update, and scan mixes are adaptations of YCSB B, A, and E. The moving region adds key-space locality, an effect the FAST production-trace study identified as important. These traces model access patterns, and no production traffic was replayed. [Cooper et al., *Benchmarking Cloud Serving Systems with YCSB*](https://www.cs.albany.edu/~jhh/courses/readings/cooper.socc10.benchmarking.pdf) · [Cao et al., *Characterizing, Modeling, and Benchmarking RocksDB Key-Value Workloads at Facebook*](https://www.usenix.org/conference/fast20/presentation/cao-zhichao)

The three configurations expose the same last-write-wins operations. The scan log does newest-first point reads and scans its full history for ranges. The hash log keeps a key-to-record-ID map in RAM and enumerates that map for ranges. Both logs retain prior versions on disk. The LSM consults its memtable and then its disk runs. Each workload starts with 8,192 shuffled keys and 128-byte values, is reopened after loading, and runs 640 requests. Each configuration receives the same trace for each of five seeds, with engine order rotated between repetitions. Batches use one synced 4 KiB page on all configurations, and mixed traces commit each mutation individually. The runner checks every read and scan as well as the complete final state after reopening.

The run uses one thread on Linux x86-64, ext4, an AMD Ryzen 9 9950X3D, and Rust 1.93.0 in release mode. The datasets fit the OS page cache, which remains enabled. Throughput divides the request count by the sum of timed engine calls plus a final flush. Per-operation p99 includes foreground compaction during that operation and excludes the final flush, which the CSV records separately. Preload, open, correctness checks, and final validation are excluded from throughput. Application write amplification is bytes written to data files, the WAL, SSTs, and flushed manifest contents divided by the encoded mutation bytes. It excludes filesystem and device write amplification. Live bytes include the preloaded data still on disk.

```sh
cargo run --locked --release --bin storage_bench -- 8192 640 5 /tmp > results.csv
```

## Results

The tables show medians over five seeds. Latency entries are medians of each run's p99. The [raw CSV](release-8192x640.csv) contains all 75 runs, request counts, p50 and p99 by operation, reopen and final flush times, and recorded bytes.

| Workload | Scan log, requests/s | Hash log, requests/s | SSTable LSM, requests/s |
| --- | ---: | ---: | ---: |
| Bulk insert | 286 | 287 | 253 |
| Read-heavy | 2,247 | 6,552 | 5,061 |
| Update-heavy | 501 | 556 | 483 |
| Short range | 1,889 | 4,824 | 4,938 |
| Shifting hot range | 349 | 357 | 313 |

| Read path | Scan log p99, µs | Hash log p99, µs | SSTable LSM p99, µs |
| --- | ---: | ---: | ---: |
| Read-heavy point | 672.2 | 17.1 | 44.1 |
| Update-heavy point | 1,050.8 | 19.7 | 104.7 |
| Short-range scan | 737.1 | 140.4 | 78.9 |
| Shifting-hot-range point | 1,181.7 | 20.6 | 133.9 |

The two log variants wrote and retained identical data, so the last table reports their data sizes together.

| Workload | Hash log / LSM write p99, ms | Log / LSM live size, MiB | Log / LSM write amplification |
| --- | ---: | ---: | ---: |
| Bulk insert | 4.41 / 18.21 | 4.50 / 2.61 | 1.87× / 5.88× |
| Read-heavy | 4.28 / 5.36 | 2.11 / 1.17 | 29.90× / 32.62× |
| Update-heavy | 4.42 / 17.09 | 3.30 / 1.22 | 29.90× / 33.90× |
| Short range | 4.49 / 4.27 | 2.11 / 1.17 | 29.90× / 32.62× |
| Shifting hot range | 4.20 / 17.86 | 4.00 / 1.15 | 38.54× / 64.41× |

The hash log had the lowest point-read latency in all three point-read workloads. Its RAM index gives it a direct record ID and costs one entry per live key. The LSM's on-disk index cut read-heavy point p99 from 672.2 µs in the scan log to 44.1 µs. Its short-range p99 was 44% below the hash log, whose range path enumerates the RAM index before fetching rows. The two indexed configurations' short-range throughput ranges overlapped across seeds.

The LSM retained about 71% fewer bytes than the logs in the shifting-hot-range workload. It also wrote about 67% more bytes per logical byte and its p99 commit was over four times the hash log's. Compaction reclaims old versions and packs live rows more densely while rewriting existing data. The bulk-ingest log had about 13% higher throughput, and its commit p99 stayed below 5 ms. The shared 4 KiB commit granularity drives much of the write amplification on single-record mutations, especially on small tombstones.

This is a warm-cache, single-threaded comparison at one dataset size. The short and read-heavy traces have few commits per seed, which makes their write p99 sensitive to single events. The space figures exclude peak temporary compaction storage and the RAM footprint of the hash index. Hardware I/O, background compaction, overlapping requests, and larger working sets could change the rankings.
