//! The guest pages translated code reads and writes in host memory itself: a
//! load or store whose page is here, whose line hits the CPU cache and (a store)
//! whose DDR page holds no reservation needs no callback. The callback fills it.
//! An entry holds for the translation context it was made in, and only while the
//! hart's translation of its page does: when that translation leaves the hart's
//! cache, the next access asks the MMU again, as the interpreter's would.
use std::cell::Cell;
use std::sync::atomic::AtomicUsize;

pub(crate) const ENTRIES: usize = 64;

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Entry {
    /// The virtual page, or u64::MAX.
    page: u64,
    /// Host address minus guest virtual address.
    host: u64,
    /// Guest physical address minus guest virtual address.
    physical: u64,
    /// The reservation count of the DDR page.
    reserved: *const AtomicUsize,
}

const EMPTY: Entry = Entry {
    page: u64::MAX,
    host: 0,
    physical: 0,
    reserved: std::ptr::null(),
};

/// Loads, then stores; the generated code indexes both by `page % ENTRIES`.
#[repr(C)]
pub(crate) struct HostTlb {
    entries: [[Cell<Entry>; ENTRIES]; 2],
    context: [u64; 4],
}

// SAFETY: the reservation counters belong to DDR pages, which live as long as the DDR
// and are never freed; the table moves with the block cache of its hart.
unsafe impl Send for HostTlb {}

impl HostTlb {
    pub fn new() -> Self {
        Self {
            entries: [const { [const { Cell::new(EMPTY) }; ENTRIES] }; 2],
            context: [u64::MAX; 4],
        }
    }

    /// The privilege, satp, translation status and PMP and MMU generations the entries hold for.
    pub fn enter(&mut self, context: [u64; 4]) {
        let [a, b, c, d] = self.context;
        if a != context[0] || b != context[1] || c != context[2] || d != context[3] {
            self.entries.iter().flatten().for_each(|entry| entry.set(EMPTY));
            self.context = context;
        }
    }

    pub fn fill(&mut self, store: bool, address: u64, physical: u64, host: *mut u8, reserved: *const AtomicUsize) {
        let page = address >> 12;
        self.entries[usize::from(store)][page as usize % ENTRIES].set(Entry {
            page,
            host: (host as u64).wrapping_sub(address),
            physical: physical.wrapping_sub(address),
            reserved,
        });
    }

    /// The hart's translation of `page` for loads or stores left its cache.
    pub fn evict(&self, store: bool, page: u64) {
        let entry = &self.entries[usize::from(store)][page as usize % ENTRIES];
        if entry.get().page == page {
            entry.set(EMPTY);
        }
    }
}
