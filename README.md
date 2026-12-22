# OxideSlot

OxideSlot is an educational Rust storage engine for variable-length records. The first milestone stores records in an append-only file and reads them by page and slot ID or in append order.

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

## Storage layout

- `Block` stores a 24-byte little-endian header with the page ID, slot count, and free-space offset. The rest of the header is reserved. The directory grows forward in four-byte entries, and payloads grow backward from the end of the page.
- `DiskManager` reads and writes 4 KiB pages at offsets derived from their IDs. It takes an exclusive file lock and syncs each append before reporting success. It rejects files with a partial page and validates page headers and slots when it reads them. Files from the original slotted-page demo use the same layout.
- `BufferPoolManager` caches reads, tracks pins, and evicts the least recently released unpinned frame. It also supports explicit dirty-page writeback for page-based storage. The append log treats written pages as immutable.

The format targets single-owner use. Checksums, automated crash recovery, transactions, and concurrent access are future work.

## Next milestone

Build a persistent B+ tree index over the log. Store keys and record IDs in leaf pages and separator keys and child page IDs in internal pages. Persist the root page ID, link leaves for range scans, and test splits, root growth, and reopening. Keeping the log as the record store makes it possible to compare index lookups and range queries against sequential scans.

Once the index works, try a clustered B+ tree with records in the leaves if the tree should become the primary storage layout.
