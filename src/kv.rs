use std::io;

use crate::append_log::AppendLog;
use crate::block::{BLOCK_SIZE, HEADER_SIZE, MAX_ROW_BYTES, SLOT_SIZE};

const RECORD_HEADER: usize = 9;

pub const MAX_VALUE_BYTES: usize = MAX_ROW_BYTES - RECORD_HEADER;
pub(crate) type Entry = (u64, Option<Vec<u8>>);

/// A batch stores mutations in input order. A later mutation for a key wins.
#[derive(Clone, Copy, Debug)]
pub enum Mutation<'a> {
    Put(u64, &'a [u8]),
    Delete(u64),
}

impl Mutation<'_> {
    pub(crate) fn encode(self) -> io::Result<Vec<u8>> {
        let (key, value) = match self {
            Self::Put(key, value) => (key, Some(value)),
            Self::Delete(key) => (key, None),
        };
        encode_record(key, value)
    }
}

pub(crate) fn encode_record(key: u64, value: Option<&[u8]>) -> io::Result<Vec<u8>> {
    let len = value.map_or(0, <[u8]>::len);
    if len > MAX_VALUE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "value exceeds one page",
        ));
    }
    let mut record = Vec::with_capacity(RECORD_HEADER + len);
    record.extend(key.to_le_bytes());
    record.push(u8::from(value.is_some()));
    if let Some(value) = value {
        record.extend(value);
    }
    Ok(record)
}

pub(crate) fn decode_record(record: &[u8]) -> io::Result<(u64, Option<&[u8]>)> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid key-value record");
    let (key, rest) = record.split_first_chunk::<8>().ok_or_else(invalid)?;
    let value = match rest {
        [1, value @ ..] => Some(value),
        [0] => None,
        _ => return Err(invalid()),
    };
    Ok((u64::from_le_bytes(*key), value))
}

pub(crate) fn append_records(log: &mut AppendLog, records: &[Vec<u8>]) -> io::Result<u32> {
    let rows: Vec<_> = records.iter().map(Vec::as_slice).collect();
    log.append_page(&rows)
}

pub(crate) fn encode_batch(mutations: &[Mutation<'_>]) -> io::Result<Vec<Vec<u8>>> {
    let mut space = BLOCK_SIZE - HEADER_SIZE;
    let mut rows = Vec::new();
    for mutation in mutations {
        let record = mutation.encode()?;
        space = space.checked_sub(record.len() + SLOT_SIZE).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "batch does not fit on one page",
            )
        })?;
        rows.push(record);
    }
    if rows.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty mutation batch",
        ));
    }
    Ok(rows)
}
