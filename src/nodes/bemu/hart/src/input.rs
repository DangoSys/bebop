use generic::clint::Clint;
use generic::riscv::input::Environment;
use std::cell::Cell;

pub struct Inputs<'a> {
    pub(crate) hart: usize,
    pub(crate) clint: &'a Clint,
    /// The cycle of the instruction the hart is at.
    pub(crate) clock: &'a Cell<u64>,
    pub(crate) memory_ready: u64,
    pub(crate) unobserved: bool,
}

impl Environment for Inputs<'_> {
    fn allow_native_blocks(&self) -> bool {
        self.unobserved && self.memory_ready <= self.clock.get()
    }
    #[inline]
    fn time(&self) -> u64 {
        self.clint.sample(self.hart).0
    }
    #[inline]
    fn interrupts(&self) -> u64 {
        self.clint.sample(self.hart).1
    }
    #[inline]
    fn events(&self) -> u64 {
        self.clint.events()
    }
    #[inline(always)]
    fn memory_wait_cycles(&self) -> u64 {
        if self.memory_ready == 0 || self.memory_ready <= self.clock.get() {
            0
        } else {
            self.drain_memory()
        }
    }
}

impl Inputs<'_> {
    #[inline(never)]
    fn drain_memory(&self) -> u64 {
        let cycles = self.memory_ready - self.clock.get();
        self.clint.advance_to(self.hart, self.memory_ready);
        self.clock.set(self.memory_ready);
        cycles
    }
}
