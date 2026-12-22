use std::io;

use crate::block::{BLOCK_SIZE, Block};

// IEEE CRC-32 for detecting accidental corruption in on-disk pages and metadata.
const TABLE: [u32; 256] = {
    let mut table = [0; 256];
    let mut index = 0;
    while index < table.len() {
        let mut crc = index as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
            bit += 1;
        }
        table[index] = crc;
        index += 1;
    }
    table
};

pub(crate) fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for &byte in bytes {
        crc = TABLE[((crc as u8) ^ byte) as usize] ^ (crc >> 8);
    }
    !crc
}

pub(crate) fn seal(bytes: &mut [u8; BLOCK_SIZE]) {
    let checksum = crc32(bytes);
    bytes[4..8].copy_from_slice(&checksum.to_le_bytes());
}

pub(crate) fn open_page(id: u32, mut bytes: [u8; BLOCK_SIZE]) -> io::Result<Block> {
    let stored = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    bytes[4..8].fill(0);
    if crc32(&bytes) != stored {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("checksum mismatch on page {id}"),
        ));
    }
    Block::from_bytes(id, bytes)
}
