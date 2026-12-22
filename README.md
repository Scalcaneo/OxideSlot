# OxideSlot

OxideSlot is an educational Rust storage engine for variable-length records. It includes an append-only slotted-page log and a key-value LSM tree with B+ tree indexes inside its immutable sorted-string tables.

## Run it

Build and test with Rust 1.89 or newer. The project has no external dependencies.

```sh
cargo test --locked
```

For a new file, the following commands append two rows to page zero, read its second row, and scan the log.

```sh
cargo run --locked -- append example.log "First record" "Second record"
cargo run --locked -- get example.log 0:1
cargo run --locked -- scan example.log
```

The `append` command prints the IDs of the inserted rows. Each call writes a new page, even when the previous page has free space. Run `cargo run --locked` for a demo that appends to `database.log`, reopens it, and reads a record back.

In Rust, use `AppendLog::append` for one row, `AppendLog::append_page` for a batch, and `AppendLog::get` or `AppendLog::scan_pages` to retrieve data. The library accepts arbitrary bytes. Each batch must fit on one page and a single row can contain at most 4,068 bytes.

## Append-log storage layout

- `Block` stores a 24-byte little-endian header with the page ID, slot count, and free-space offset. The rest of the header is reserved. The directory grows forward in four-byte entries, and payloads grow backward from the end of the page.
- `DiskManager` reads and writes 4 KiB pages at offsets derived from their IDs. It takes an exclusive file lock and syncs each append before reporting success. It rejects files with a partial page and validates page headers and slots when it reads them. Files from the original slotted-page demo use the same layout.
- `BufferPoolManager` caches reads, tracks pins, and evicts the least recently released unpinned frame. It also supports explicit dirty-page writeback for page-based storage. The append log treats written pages as immutable.

The raw append-log format targets single-owner use and rejects files with an incomplete page. The key-value benchmark also uses a keyed view over the append log, with either newest-first reads or an in-memory hash index that it rebuilds on open.

## SSTable storage

Use a dedicated database directory. `write_batch` commits a batch that fits on one 4 KiB WAL page. Keys are `u64`, and a value can hold up to 4,059 bytes. The last mutation for a key wins, and a delete leaves a tombstone that masks older values.

```rust
use storage_engine::kv::Mutation;
use storage_engine::lsm::LsmTree;

fn main() -> std::io::Result<()> {
    let mut tree = LsmTree::open("example-lsm")?;
    tree.write_batch(&[Mutation::Put(42, b"first"), Mutation::Put(43, b"second")])?;
    assert_eq!(tree.get(42)?, Some(b"first".to_vec()));
    assert_eq!(tree.scan(42..=43)?.len(), 2);
    tree.flush()?;
    Ok(())
}
```

The engine syncs its checksummed WAL before updating the B-tree memtable. Flushes bulk-load immutable SSTables with contiguous leaf pages and sparse, multi-level B+ tree separators. A checksummed manifest names the active generation, and reopening reloads its sorted runs and replays the current WAL. The storage layout follows the slotted-page, B-tree bulk-loading, and LSM concepts covered in *Database Internals*. [Alex Petrov, *Database Internals*](https://www.oreilly.com/library/view/database-internals/9781492040330/)

## Benchmarks

The benchmark replays the same synthetic traces through the append log, hash-indexed append log, and SSTable engine. It checks each result against an ordered reference map and verifies the final data after reopening.

```sh
cargo run --locked --release --bin storage_bench -- 8192 640 5 /tmp > results.csv
```

See the [benchmark report](benchmarks/report.md) for the workload definitions, measured trade-offs, and links to the research that informed the design.
