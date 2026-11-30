use crate::riscv::{bus::Width, Access, Privilege};

use std::sync::atomic::{AtomicU64, Ordering};

static GENERATION: AtomicU64 = AtomicU64::new(1);

const ADDRESS_MASK: u64 = (1 << 54) - 1;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Pmp {
    config: [u8; 16],
    address: [u64; 16],
    regions: [Region; 16],
    count: usize,
    generation: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
/// Addresses are at most 56 bits and a NAPOT region at most 2^57 bytes: u64 holds every bound.
struct Region {
    start: u64,
    limit: u64,
    config: u8,
}

impl Pmp {
    pub fn config(&self, index: usize) -> u8 {
        self.config[index]
    }

    pub fn address(&self, index: usize) -> u64 {
        self.address[index]
    }

    pub fn set_config(&mut self, index: usize, value: u8) {
        if self.config[index] & 0x80 != 0 {
            return;
        }
        let mut value = value & 0x9f;
        // R=0,W=1 is reserved; this implementation makes W read as zero.
        if value & 3 == 2 {
            value &= !2;
        }
        if self.config[index] != value {
            self.config[index] = value;
            self.rebuild();
        }
    }

    pub fn set_address(&mut self, index: usize, value: u64) {
        let locked = self.config[index] & 0x80 != 0;
        let locked_upper_tor = index < 15 && self.config[index + 1] & 0x98 == 0x88;
        if !locked && !locked_upper_tor {
            let value = value & ADDRESS_MASK;
            if self.address[index] != value {
                self.address[index] = value;
                self.rebuild();
            }
        }
    }

    pub fn allows(&self, address: u64, width: Width, access: Access, mode: Privilege) -> bool {
        self.allows_range(address, width as usize, access, mode)
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    fn rebuild(&mut self) {
        self.generation = GENERATION.fetch_add(1, Ordering::Relaxed);
        self.count = 0;
        for index in 0..16 {
            let config = self.config[index];
            let encoded = self.address[index];
            let (start, limit) = match (config >> 3) & 3 {
                0 => continue,
                1 => {
                    let lower = if index == 0 { 0 } else { self.address[index - 1] };
                    (lower << 2, encoded << 2)
                }
                2 => (encoded << 2, (encoded << 2) + 4),
                3 => {
                    let size = 1u64 << (encoded.trailing_ones() + 3);
                    let start = (encoded << 2) & !(size - 1);
                    (start, start + size)
                }
                _ => unreachable!(),
            };
            if start < limit {
                self.regions[self.count] = Region { start, limit, config };
                self.count += 1;
            }
        }
    }

    pub fn allows_range(&self, address: u64, bytes: usize, access: Access, mode: Privilege) -> bool {
        // An access that wraps lies above every region, saturated or not.
        let end = address.saturating_add(bytes as u64);
        for region in &self.regions[..self.count] {
            if address >= region.limit || end <= region.start {
                continue;
            }
            // The first overlapping entry must cover the entire access, even in M mode.
            if address < region.start || end > region.limit {
                return false;
            }
            if mode == Privilege::Machine && region.config & 0x80 == 0 {
                return true;
            }
            let permission = match access {
                Access::Fetch => 4,
                Access::Load => 1,
                Access::Store => 2,
            };
            return region.config & permission != 0;
        }
        mode == Privilege::Machine
    }
}
