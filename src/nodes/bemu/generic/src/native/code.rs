//! The executable memory of a block cache: one mapping, filled in order. A
//! mapping per block made every translation and every invalidation a system
//! call and a TLB shootdown. Starting over (when full, or at FENCE.I) begins a
//! new generation; the blocks of an earlier one are no longer run.

const BYTES: usize = 16 << 20;
/// No block is longer: at most 32 instructions, each a few dozen bytes.
const BLOCK_BOUND: usize = 64 << 10;

pub(crate) struct Arena {
    base: *mut u8,
    used: usize,
    pub generation: u64,
}

// SAFETY: the mapping belongs to the arena alone and moves with it.
unsafe impl Send for Arena {}

impl Arena {
    pub fn new() -> Self {
        // SAFETY: a fresh private anonymous mapping, written and run only through this arena.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                BYTES,
                libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        assert_ne!(base, libc::MAP_FAILED, "native block arena mapping failed");
        Self {
            base: base.cast(),
            used: 0,
            generation: 0,
        }
    }

    pub fn clear(&mut self) {
        self.used = 0;
        self.generation += 1;
    }

    /// The address the next block is placed at.
    pub fn next(&mut self) -> usize {
        if self.used + BLOCK_BOUND > BYTES {
            self.clear();
        }
        self.base as usize + self.used
    }

    /// Places a block assembled for `address`, the last `next`.
    pub fn place(&mut self, address: usize, code: &[u8]) -> *const u8 {
        assert!(address == self.base as usize + self.used && code.len() <= BLOCK_BOUND);
        // SAFETY: [address, address + len) lies inside the mapping and holds no block of this generation.
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), address as *mut u8, code.len()) };
        self.used = (self.used + code.len() + 15) & !15;
        address as *const u8
    }
}

impl Drop for Arena {
    fn drop(&mut self) {
        // SAFETY: the mapping made in `new`; no block of this arena runs after it.
        unsafe { libc::munmap(self.base.cast(), BYTES) };
    }
}
