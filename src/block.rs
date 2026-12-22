use std::io;

pub const BLOCK_SIZE: usize = 4096;
pub(crate) const HEADER_SIZE: usize = 24;
pub(crate) const SLOT_SIZE: usize = 4;
pub(crate) const MAX_ROW_BYTES: usize = BLOCK_SIZE - HEADER_SIZE - SLOT_SIZE;

const OFFSET_BLOCK_ID: usize = 0;
const OFFSET_SLOT_COUNT: usize = 8;
const OFFSET_FREE_SPACE: usize = 10;

pub type SlotID = u16;

/// A 4 KiB slotted page. The directory grows forward and row data grows backward.
/// Header bytes 4–7 and 12–23 are reserved.
#[derive(Clone)]
pub struct Block {
    raw_data: [u8; BLOCK_SIZE],
}

impl Block {
    pub fn new(block_id: u32) -> Self {
        let mut block = Self {
            raw_data: [0; BLOCK_SIZE],
        };
        block.raw_data[OFFSET_BLOCK_ID..OFFSET_BLOCK_ID + 4]
            .copy_from_slice(&block_id.to_le_bytes());
        block.write_u16(OFFSET_FREE_SPACE, BLOCK_SIZE as u16);
        block
    }

    pub fn from_bytes(block_id: u32, raw_data: [u8; BLOCK_SIZE]) -> io::Result<Self> {
        let block = Self { raw_data };
        let free_space = usize::from(block.read_u16(OFFSET_FREE_SPACE));
        let directory_end = Self::slot_offset(block.slot_count());
        if block.id() != block_id || !(directory_end..=BLOCK_SIZE).contains(&free_space) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid header for page {block_id}"),
            ));
        }

        let mut end = BLOCK_SIZE;
        for slot in 0..block.slot_count() {
            let (offset, len) = block.slot(slot);
            if offset < free_space || offset + len != end {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid slot {slot} on page {block_id}"),
                ));
            }
            end = offset;
        }
        if end != free_space {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid free space pointer on page {block_id}"),
            ));
        }
        Ok(block)
    }

    pub fn id(&self) -> u32 {
        u32::from_le_bytes(
            self.raw_data[OFFSET_BLOCK_ID..OFFSET_BLOCK_ID + 4]
                .try_into()
                .unwrap(),
        )
    }

    pub fn as_bytes(&self) -> &[u8; BLOCK_SIZE] {
        &self.raw_data
    }

    pub fn slot_count(&self) -> SlotID {
        self.read_u16(OFFSET_SLOT_COUNT)
    }

    pub fn insert_row(&mut self, payload: &[u8]) -> Option<SlotID> {
        let slot = self.slot_count();
        let slot_offset = Self::slot_offset(slot);
        let free_space = usize::from(self.read_u16(OFFSET_FREE_SPACE));
        if payload.len().checked_add(SLOT_SIZE)? > free_space - slot_offset {
            return None;
        }

        let payload_offset = free_space - payload.len();
        self.raw_data[payload_offset..free_space].copy_from_slice(payload);
        self.write_u16(slot_offset, payload_offset as u16);
        self.write_u16(slot_offset + 2, payload.len() as u16);
        self.write_u16(OFFSET_FREE_SPACE, payload_offset as u16);
        self.write_u16(OFFSET_SLOT_COUNT, slot + 1);
        Some(slot)
    }

    pub fn get_row(&self, slot: SlotID) -> Option<&[u8]> {
        (slot < self.slot_count()).then(|| self.row(slot))
    }

    pub fn rows(&self) -> impl Iterator<Item = &[u8]> + '_ {
        (0..self.slot_count()).map(|slot| self.row(slot))
    }

    fn row(&self, slot: SlotID) -> &[u8] {
        let (offset, len) = self.slot(slot);
        &self.raw_data[offset..offset + len]
    }

    fn slot_offset(slot: SlotID) -> usize {
        HEADER_SIZE + usize::from(slot) * SLOT_SIZE
    }

    fn slot(&self, slot: SlotID) -> (usize, usize) {
        let offset = Self::slot_offset(slot);
        (
            usize::from(self.read_u16(offset)),
            usize::from(self.read_u16(offset + 2)),
        )
    }

    fn read_u16(&self, offset: usize) -> u16 {
        u16::from_le_bytes(self.raw_data[offset..offset + 2].try_into().unwrap())
    }

    fn write_u16(&mut self, offset: usize, value: u16) {
        self.raw_data[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }
}
