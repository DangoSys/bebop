use bebop_bemu_ilp::Rocket;
use generic::{
    ddr::{Ddr, DRAM_BASE},
    riscv::{
        bus::{Bus, BusError, HartBus, Width},
        input::Environment,
        mmu::Mmu,
        registers::{Pace, Registers, Step},
    },
};
use mlp::DirectMapped;
use std::cell::Cell;
struct Ram(Ddr);

impl Bus for Ram {
    fn direct_ram(&self) -> Option<(&Ddr, Option<&generic::timing::CpuCache>)> {
        Some((&self.0, None))
    }
    fn read(&mut self, address: u64, width: Width) -> Result<u64, BusError> {
        self.0.read(address, width)
    }
    fn write(&mut self, address: u64, width: Width, value: u64) -> Result<(), BusError> {
        self.0.write(address, width, value)
    }
    fn peripheral(&mut self) -> bool {
        false
    }
    fn compare_exchange(&mut self, address: u64, width: Width, old: u64, new: u64) -> Result<u64, BusError> {
        self.0.compare_exchange(address, width, old, new)
    }
}
impl HartBus for Ram {
    fn load_reserved(&mut self, hart: u64, address: u64, width: Width) -> Result<u64, BusError> {
        self.0.load_reserved(hart, address, width)
    }
    fn store_conditional(&mut self, hart: u64, address: u64, width: Width, value: u64) -> Result<bool, BusError> {
        self.0.store_conditional(hart, address, width, value)
    }
}

struct Events {
    accelerated: bool,
    pending: u64,
}
impl Environment for Events {
    fn time(&self) -> u64 {
        0
    }
    fn events(&self) -> u64 {
        0
    }
    fn interrupts(&self) -> u64 {
        self.pending
    }
    fn memory_wait_cycles(&self) -> u64 {
        0
    }
    fn allow_native_blocks(&self) -> bool {
        self.accelerated
    }
}
#[test]
fn status_poll_matches_each_slice_up_to_the_first_changed_read_and_interrupt() {
    for offset in [0, 2, 40, 54, 56, 62] {
        for alias in [false, true] {
            let run = |accelerated| {
                let start = DRAM_BASE + offset;
                let mut ram = Ram(Ddr::new(4096));
                let mut mmu = Mmu::default();
                let mut regs = Registers::new(0, start);
                let mut timing = Rocket::new(DirectMapped::new(64, 40), DirectMapped::new(64, 40));
                // Custom-0 read to a3, andi t6/a3,a3,1, beqz t6/a3,-8, jal x0,-12.
                let words: [u32; 4] = [
                    0x0200468b,
                    if alias { 0x0016f693 } else { 0x0016ff93 },
                    if alias { 0xfe068ce3 } else { 0xfe0f8ce3 },
                    0xff5ff06f,
                ];
                for (i, word) in words.iter().enumerate() {
                    for (j, byte) in word.to_le_bytes().iter().enumerate() {
                        ram.0
                            .write(start + 4 * i as u64 + j as u64, Width::Byte, *byte as u64)
                            .unwrap();
                    }
                }
                let mut observations = Vec::new();
                let mut accepted = 0;
                let mut reads = 0;
                let mut latency = 1;
                let clock = Cell::new(1u64);
                for i in 0..160 {
                    let deadline = clock.get() + 1 + (i * 37) % 151;
                    let mut pace = Pace {
                        clock: &clock,
                        instruction_cycles: latency,
                        horizon: clock.get() + 2 + (i * 19) % 167,
                        limit: 1 + (i * 13) % 83,
                    };
                    regs.csrs.inhibit = (i / 20) % 2 | 4 * ((i / 40) % 2);
                    if i == 159 {
                        regs.csrs.ie = 1 << 7;
                        regs.csrs.status |= 1 << 3;
                    }
                    let step = regs.run(
                        &mut ram,
                        &mut mmu,
                        &Events {
                            accelerated,
                            pending: if i == 159 { 1 << 7 } else { 0 },
                        },
                        &mut timing,
                        latency,
                        &mut pace,
                        &mut |request, cycle| {
                            assert_eq!(request.pc, start);
                            reads += 1;
                            accepted = cycle;
                            Some((if cycle < deadline { 0 } else { 0x1122_3344_0000_0001 }, deadline))
                        },
                    );
                    if i == 159 {
                        assert!(matches!(step, Step::Trap(_)));
                    }
                    observations.push((
                        step,
                        regs.pc,
                        regs.x,
                        regs.csrs.cycle,
                        regs.csrs.instret,
                        clock.get(),
                        pace.limit,
                        accepted,
                        pace.instruction_cycles,
                    ));
                    latency = pace.instruction_cycles;
                    clock.set(clock.get() + latency);
                }
                (observations, reads)
            };
            let (reference, slow) = run(false);
            let (actual, fast) = run(true);
            assert_eq!(actual, reference, "offset {offset} alias {alias}");
            if offset <= 40 {
                assert!(fast < slow, "offset {offset} reads {fast}/{slow}");
            } else {
                assert_eq!(fast, slow);
            }
        }
    }
}
