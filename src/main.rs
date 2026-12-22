use std::{env, io};

use storage_engine::append_log::{AppendLog, RecordId};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [] => {
            let mut log = AppendLog::open("database.log")?;
            let block = log.append_page(&[b"First record", b"Second record"])?;
            drop(log);
            let mut log = AppendLog::open("database.log")?;
            let row = log.get(RecordId {
                block_id: block,
                slot_id: 1,
            })?;
            let row = row.ok_or_else(|| io::Error::other("demo record is missing"))?;
            println!("{block}:1 {}", String::from_utf8_lossy(&row));
        }
        [command, path, rows @ ..] if command == "append" && !rows.is_empty() => {
            let rows: Vec<_> = rows.iter().map(|row| row.as_encoded_bytes()).collect();
            let block = AppendLog::open(path)?.append_page(&rows)?;
            for slot in 0..rows.len() {
                println!("{block}:{slot}");
            }
        }
        [command, path, id] if command == "get" => {
            let (block_id, slot_id) = id
                .to_str()
                .and_then(|id| id.split_once(':'))
                .ok_or("record ID must have the form PAGE:SLOT")?;
            let id = RecordId {
                block_id: block_id.parse()?,
                slot_id: slot_id.parse()?,
            };
            let row = AppendLog::open(path)?.get(id)?;
            let row = row.ok_or("record not found")?;
            println!("{}", String::from_utf8_lossy(&row));
        }
        [command, path] if command == "scan" => {
            for page in AppendLog::open(path)?.scan_pages()? {
                let page = page?;
                for (slot, row) in page.rows().enumerate() {
                    println!("{}:{slot} {}", page.id(), String::from_utf8_lossy(row));
                }
            }
        }
        _ => {
            return Err(
                "usage: storage_engine [append PATH ROW... | get PATH PAGE:SLOT | scan PATH]"
                    .into(),
            );
        }
    }
    Ok(())
}
