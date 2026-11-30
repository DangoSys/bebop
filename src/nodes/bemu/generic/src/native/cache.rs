use super::block::NativeBlock;
use super::code::Arena;
use crate::ddr::Ddr;
use crate::riscv::decoded::Decoded;

const SLOTS: usize = 1 << 16;
const HOT: u8 = 32;

struct Slot {
    /// The physical address, without the FENCE.I epoch, and the FENCE.I count it was last checked at.
    address: u64,
    epoch: u64,
    virtual_pc: u64,
    block: Option<Box<NativeBlock>>,
    /// Translated in this epoch and generation without a block: the PC asks no more.
    tried: bool,
}

impl Default for Slot {
    fn default() -> Self {
        Self {
            address: u64::MAX,
            epoch: 0,
            virtual_pc: 0,
            block: None,
            tried: false,
        }
    }
}

pub(crate) struct BlockCache {
    slots: Box<[Slot]>,
    /// How often a PC without the slot has asked for it.
    heat: Box<[u8]>,
    arena: Arena,
}

impl BlockCache {
    pub fn new() -> Self {
        Self {
            slots: (0..SLOTS).map(|_| Slot::default()).collect(),
            heat: vec![0; SLOTS].into_boxed_slice(),
            arena: Arena::new(),
        }
    }

    pub fn at<const N: usize>(
        &mut self,
        pc: u64,
        physical_tag: u64,
        tags: &[u64; N],
        decoded: &[Decoded; N],
        memory: &Ddr,
        epoch: u64,
    ) -> Option<&NativeBlock> {
        let address = physical_tag & ((1 << 56) - 1);
        let generation = self.arena.generation;
        let index = (address as usize >> 1) & (SLOTS - 1);
        let slot = &self.slots[index];
        if slot.address == address
            && slot.virtual_pc == pc
            && slot.epoch == epoch
            && slot.block.as_deref().is_some_and(|block| block.placed(generation))
        {
            return self.slots[index].block.as_deref();
        }
        let slot = &mut self.slots[index];
        let heat = &mut self.heat[index];
        let mine = slot.address == address && slot.virtual_pc == pc;
        if mine && slot.epoch == epoch && slot.tried {
            return None;
        }
        // After a FENCE.I a block holds while memory still has the bytes it was translated from.
        if mine
            && slot.epoch != epoch
            && slot
                .block
                .as_ref()
                .is_some_and(|block| block.placed(generation) && block.translates(memory, address))
        {
            slot.epoch = epoch;
            return slot.block.as_deref();
        }
        let held = slot.block.as_deref().is_some_and(|block| block.placed(generation));
        if !mine && !held {
            // A slot without a block goes to the PC that asks; one with a block only to a hot PC.
            *slot = Slot {
                address,
                epoch,
                virtual_pc: pc,
                block: None,
                tried: false,
            };
            *heat = 0;
        }
        if *heat < HOT {
            *heat += 1;
            return None;
        }
        *heat = 0;
        // The fetch page has execute permission. Tag both addresses since
        // two virtual mappings of these bytes can have different AUIPC/JAL results.
        // Only translate instructions that have been fetched and decoded with execute permission.
        let mut entries = [Decoded::NONE; 32];
        let mut end = 0;
        let mut offset = pc & 63;
        let limit = 128.min(4096 - ((pc & !63) & 4095));
        while offset < limit && end < entries.len() {
            let tag = (physical_tag & !63) + offset;
            let index = (tag as usize >> 1) & (N - 1);
            if tags[index] != tag {
                break;
            }
            let entry = decoded[index];
            offset += if entry.raw & 3 == 3 { 4 } else { 2 };
            if offset > limit {
                break;
            }
            entries[end] = entry;
            end += 1;
        }
        let block = NativeBlock::compile(&mut self.arena, pc, &entries[..end]).map(Box::new);
        *slot = Slot {
            address,
            epoch,
            virtual_pc: pc,
            tried: block.is_none(),
            block,
        };
        slot.block.as_deref()
    }
}
