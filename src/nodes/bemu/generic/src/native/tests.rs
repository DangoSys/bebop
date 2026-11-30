use super::{block::NativeBlock, BlockCache};
use crate::{
    ddr::{Ddr, DRAM_BASE},
    riscv::{
        bus::{Bus, BusError, HartBus, Width},
        csr::FS,
        decoded::Decoded,
        input::Inputs,
        mmu::Mmu,
        registers::{Registers, Step},
    },
};

struct Ram(Ddr);

impl Bus for Ram {
    fn direct_ram(&self) -> Option<(&Ddr, Option<&crate::timing::CpuCache>)> {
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

#[test]
fn translated_prefix_matches_interpreter() {
    let mmu = Mmu::default();
    let mut interp = Registers::for_ant();
    let mut reference = Ram(Ddr::new(4096));
    let native = Ddr::new(4096);
    let mut seed = 0xfeed_1234_5678_4321_u64;
    let mut random = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    // Include an FMA whose rs3 occupies the same instruction bits as FCVT.W.S.
    let sequences: &[&[u32]] = &[
        &[0x00108093, 0x00210113, 0x000000ef], // JAL updates its link.
        &[0x00000097, 0x01008093, 0x00308167], // JALR clears the target low bit.
        &[0xf0008053, 0xe0008fd3, 0x01ff9fbb, 0x41ffdfbb],
        &[0xf2008153, 0xe20101d3, 0x022081d3, 0x122181d3, 0x42200153, 0x401101d3],
        &[0x002081c3, 0x002081c7, 0x022081cb, 0x022081cf, 0xd00081d3],
        &[0x00000f93, 0xffef8f93, 0x03ff8fb3, 0x01ff8fbb, 0x01ffcfb3, 0x000f9463],
        &[0x00108093, 0x0020b023, 0x0000bf83, 0x002f8063],
        &[0x00110113, 0x0000a087, 0x002081d3, 0x002181c3, 0xc02081c3, 0x0030a027],
        &[0x002081d3, 0x082181d3, 0x182181d3, 0x202191d3, 0x282181d3, 0xa02191d3],
        &[0xc00091d3, 0xd00181d3, 0xc031f1d3, 0x00118193],
    ];
    let floats = [
        0,
        0x80000000,
        0x007fffff,
        0x00800000,
        0x7f7fffff,
        0x7f800000,
        0x7fc01234,
        0x7fa00001,
        1.375f32.to_bits(),
    ];
    for words in sequences {
        let instructions = words.iter().map(|&raw| Decoded::new(raw, raw)).collect::<Vec<_>>();
        let block = NativeBlock::compile(arena(), DRAM_BASE + 256, &instructions).unwrap();
        for i in 0..256 {
            let start = DRAM_BASE + 256;
            interp.begin_ant_task(start);
            interp.csrs.status = FS;
            interp.csrs.fcsr = ((i % 5) << 5 | (i & 1)) as u8;
            interp.x = std::array::from_fn(|_| random());
            interp.x[0] = 0;
            interp.x[1] = match i % 4 {
                0 => DRAM_BASE,
                1 => DRAM_BASE + 7,
                2 => DRAM_BASE - 64,
                _ => DRAM_BASE + 4092,
            };
            interp.f = std::array::from_fn(|_| {
                let value = random();
                if value & 7 == 0 {
                    value
                } else {
                    0xffffffff00000000 | u64::from(floats[value as usize % floats.len()])
                }
            });
            let mut x = interp.x;
            let mut f = interp.f;
            let mut fcsr = interp.csrs.fcsr;
            native.write(DRAM_BASE, Width::Double, seed_value(i)).unwrap();
            reference.0.write(DRAM_BASE, Width::Double, seed_value(i)).unwrap();
            let exit = block.execute(&mut x, &mut f, &mut fcsr, &native, None, None, &mut super::tlb::HostTlb::new(), 0).0;
            let retired = retired_of(&exit);
            for &word in words.iter().take(retired) {
                assert!(matches!(
                    interp.step_ant(&mut reference, &mmu, &Inputs::default(), word),
                    Step::Retired { .. }
                ));
            }
            let pc = if retired == 0 {
                start
            } else {
                exit.next_pc
            };
            assert_eq!(
                (x, f, fcsr, pc),
                (interp.x, interp.f, interp.csrs.fcsr, interp.pc),
                "case {i}, words {words:x?}"
            );
            let mut reference_bytes = [0; 4096];
            let mut native_bytes = [0; 4096];
            reference.0.read_buffer(DRAM_BASE, &mut reference_bytes).unwrap();
            native.read_buffer(DRAM_BASE, &mut native_bytes).unwrap();
            assert_eq!(native_bytes, reference_bytes);
        }
    }
}

fn seed_value(i: usize) -> u64 {
    (i as u64).wrapping_mul(0xc2b2ae3d27d4eb4f)
}

#[test]
fn fence_i_keeps_a_block_while_memory_holds_its_instructions() {
    let mut cache = BlockCache::new();
    let memory = Ddr::new(4096);
    let mut addresses = [u64::MAX; 64];
    let mut decoded = [Decoded::NONE; 64];
    for i in (0..64).step_by(2) {
        addresses[i] = DRAM_BASE + 2 * i as u64;
        decoded[i] = Decoded::new(0x00108093, 0x00108093);
        memory.write(DRAM_BASE + 2 * i as u64, Width::Word, 0x00108093).unwrap();
    }
    for _ in 0..32 {
        assert!(cache.at(DRAM_BASE, DRAM_BASE, &addresses, &decoded, &memory, 0).is_none());
    }
    assert_eq!(cache.at(DRAM_BASE, DRAM_BASE, &addresses, &decoded, &memory, 0).unwrap().len(), 32);
    assert_eq!(cache.at(DRAM_BASE, DRAM_BASE, &addresses, &decoded, &memory, 1).unwrap().len(), 32);
    memory.write(DRAM_BASE + 60, Width::Word, 0x00208093).unwrap();
    assert!(cache.at(DRAM_BASE, DRAM_BASE, &addresses, &decoded, &memory, 1).is_some());
    // The changed bytes are decoded again in the new epoch; the old decoding no longer matches its tags.
    assert!(cache.at(DRAM_BASE, DRAM_BASE | 1 << 56, &addresses, &decoded, &memory, 2).is_none());
}

#[test]
fn hot_loop_respects_retirement_limit_timer_fence_and_interrupts() {
    use crate::riscv::{input::Environment, registers::Pace};
    use crate::timing::CpuTiming;
    use std::cell::Cell;
    struct Timer {
        allow: bool,
        interrupts: u64,
    }
    impl Environment for Timer {
        fn time(&self) -> u64 {
            0
        }
        fn events(&self) -> u64 {
            0
        }
        fn memory_wait_cycles(&self) -> u64 {
            0
        }
        fn interrupts(&self) -> u64 {
            self.interrupts
        }
        fn allow_native_blocks(&self) -> bool {
            self.allow
        }
    }
    struct TraceTiming {
        next: u64,
        line: u64,
        native: u64,
    }
    impl CpuTiming for TraceTiming {
        fn instruction(&mut self, pc: u64, raw: u32, _: u32, _: u64) -> u64 {
            let cycles =
                1 + u64::from(self.next != pc) + 3 * u64::from(raw == 0x021080b3) + 5 * u64::from(self.line != pc >> 6);
            self.next = pc + 4;
            self.line = pc >> 6;
            cycles
        }
        fn additional_line_bound(&self) -> Option<u64> {
            Some(5)
        }
        fn supports_blocks(&self) -> bool {
            true
        }
        fn block_entry_cycles(&self, pc: u64) -> Option<u64> {
            Some(5 * u64::from(pc >> 6 != self.line) + u64::from(pc != self.next))
        }
        fn commit_block_fetch(&mut self, pc: u64, end: u64) {
            self.line = pc >> 6;
            self.native += 1;
            self.next = end
        }
    }
    fn run(allow: bool, origin: u64) -> (Vec<(Step, u64, u64, u64, u64, u64, u64, u64)>, u64) {
        let mut ram = Ram(Ddr::new(4096));
        let mut mmu = Mmu::default();
        let mut regs = Registers::new(0, origin);
        regs.csrs.status = FS;
        let clock = Cell::new(0);
        let mut elapsed = 0;
        let mut timing = TraceTiming {
            next: 0,
            line: u64::MAX,
            native: 0,
        };
        let write = |ram: &Ram, at: usize, v: u32| {
            ram.0
                .write(origin + 4 * at as u64, Width::Word, u64::from(v))
                .unwrap()
        };
        // addi x1,x1,1; mul x1,x1,x1; addi x2,x2,2; beq x0,x0,-12.
        for (i, word) in [0x00108093, 0x021080b3, 0x00210113, 0xfe000ae3].into_iter().enumerate() {
            write(&ram, i, word);
        }
        let mut results = Vec::new();
        for i in 0..450u64 {
            if i == 200 {
                // Execute FENCE.I through the normal fetch path before re-entering changed code.
                write(&ram, 0, 0x00708093);
                write(&ram, 4, 0x100f);
                regs.pc = origin + 16;
            } else if i == 201 {
                regs.pc = origin
            }
            if i == 300 {
                regs.csrs.ie = 1 << 7;
            }
            let input = Timer {
                allow,
                interrupts: if i == 449 { 1 << 7 } else { 0 },
            };
            if i == 449 {
                regs.csrs.status |= 1 << 3;
            }
            let mut pace = Pace {
                clock: &clock,
                instruction_cycles: elapsed,
                horizon: clock.get() + 2 + i % 31,
                limit: 1 + i % 17,
            };
            let step = regs.run(
                &mut ram,
                &mut mmu,
                &input,
                &mut timing,
                elapsed,
                &mut pace,
                &mut |_, _| None,
            );
            elapsed = pace.instruction_cycles;
            results.push((
                step,
                regs.pc,
                regs.x[1],
                regs.x[2],
                regs.csrs.cycle,
                regs.csrs.instret,
                clock.get(),
                pace.limit,
            ));
            clock.set(clock.get() + elapsed);
        }
        (results, timing.native)
    }
    for origin in [DRAM_BASE + 54, DRAM_BASE + 56, DRAM_BASE + 58, DRAM_BASE + 62] {
        let (reference, _) = run(false, origin);
        let (actual, blocks) = run(true, origin);
        assert!(blocks > 0);
        assert_eq!(actual, reference, "block start {origin:x}");
    }
}

#[test]
fn native_fused_and_double_ops_match_registers_and_flags() {
    let base = DRAM_BASE + 128;
    let mmu = Mmu::default();
    let mut memory = Ram(Ddr::new(4096));
    let ddr = Ddr::new(4096);
    let mut cpu = Registers::for_ant();
    let singles = [
        0, 0x80000000, 1, 0x007fffff, 0x00800000, 0x00800001, 0x3f800000, 0x40000000, 0x3f800001, 0xbf800000,
        0x7f7fffff, 0x7f800000, 0x7fa00001, 0x7fc00001,
    ];
    let doubles = [
        0,
        1 << 63,
        1,
        0xfffffffffffff,
        1 << 52,
        (1 << 52) + 1,
        0x3ff0000000000000,
        0x4000000000000000,
        0x3ff0000000000001,
        0xbff0000000000000,
        0x7fefffffffffffff,
        0x7ff0000000000000,
        0x7ff0000000000001,
        0x7ff8000000000001,
    ];
    for double in [false, true] {
        let mut groups = vec![];
        for form in [0x43, 0x47, 0x4b, 0x4f] {
            let insn = (3 << 27) | (u32::from(double) << 25) | (2 << 20) | (1 << 15) | (7 << 12) | (4 << 7) | form;
            groups.push([insn, 0x00128293, 0x00528333]);
        }
        for op in [0, 4, 8, 12] {
            let insn = ((op + u32::from(double)) << 25) | (2 << 20) | (1 << 15) | (7 << 12) | (4 << 7) | 0x53;
            groups.push([insn, 0x00128293, 0x00528333]);
        }
        groups.push([0x4010f253, 0x420202d3, 0x00528333]); // Format conversions.
        for group in groups {
            let entries = group.map(|word| Decoded::new(word, word));
            let block = NativeBlock::compile(arena(), base, &entries).unwrap();
            for i in 0..singles.len() * singles.len() * singles.len() {
                cpu.begin_ant_task(base);
                cpu.csrs.status = FS;
                cpu.csrs.fcsr = (if i % 7 == 0 { 3 << 5 } else { 0 }) | u8::from(i % 3 != 0);
                let indexes = [
                    i % singles.len(),
                    (i / singles.len()) % singles.len(),
                    i / singles.len() / singles.len(),
                ];
                for (reg, index) in indexes.into_iter().enumerate() {
                    cpu.f[reg + 1] = if double {
                        doubles[index]
                    } else {
                        0xffffffff00000000 | singles[index]
                    };
                }
                let mut x = cpu.x;
                let mut f = cpu.f;
                let mut fcsr = cpu.csrs.fcsr;
                let n = block.execute(&mut x, &mut f, &mut fcsr, &ddr, None, None, &mut super::tlb::HostTlb::new(), 0).0.retired & !(super::block::TAKEN as usize);
                assert!(n >= 1, "{group:x?}");
                for &word in &group[..n] {
                    assert!(matches!(
                        cpu.step_ant(&mut memory, &mmu, &Inputs::default(), word),
                        Step::Retired { .. }
                    ));
                }
                assert_eq!((f, fcsr, x), (cpu.f, cpu.csrs.fcsr, cpu.x), "{group:x?} case {i}");
            }
        }
    }
}

#[test]
fn user_blocks_follow_virtual_pc_translation_and_store_permissions() {
    use crate::riscv::{input::Environment, registers::Pace, Privilege};
    use crate::timing::CpuTiming;
    use std::cell::Cell;
    struct Timed(bool);
    impl Environment for Timed {
        fn time(&self) -> u64 {
            0
        }
        fn interrupts(&self) -> u64 {
            0
        }
        fn events(&self) -> u64 {
            0
        }
        fn memory_wait_cycles(&self) -> u64 {
            0
        }
        fn allow_native_blocks(&self) -> bool {
            self.0
        }
    }
    #[derive(Default)]
    struct Timing {
        blocks: usize,
    }
    impl CpuTiming for Timing {
        fn instruction(&mut self, _: u64, _: u32, _: u32, _: u64) -> u64 {
            1
        }
        fn supports_blocks(&self) -> bool {
            true
        }
        fn additional_line_bound(&self) -> Option<u64> {
            Some(0)
        }
        fn block_entry_cycles(&self, _: u64) -> Option<u64> {
            Some(0)
        }
        fn commit_block_fetch(&mut self, _: u64, _: u64) {
            self.blocks += 1
        }
    }
    fn run(enabled: bool) -> (Vec<(u64, u64, u64, u64, u64, u64, Option<crate::riscv::Trap>)>, usize) {
        let mut ram = Ram(Ddr::new(0x8000));
        let mut mmu = Mmu::default();
        let mut cpu = Registers::new(0, 0x4000);
        cpu.privilege = Privilege::User;
        cpu.csrs.status = FS;
        cpu.csrs.pmp.set_address(0, (DRAM_BASE + 0x8000) >> 2);
        cpu.csrs.pmp.set_config(0, 0xf);
        cpu.csrs.satp.write((8 << 60) | (DRAM_BASE >> 12));
        let pte = |ram: &Ram, entry: u64, physical: u64, flags: u64| {
            ram.0
                .write(
                    DRAM_BASE + entry,
                    Width::Double,
                    ((DRAM_BASE + physical) >> 12) << 10 | flags,
                )
                .unwrap()
        };
        pte(&ram, 0, 0x1000, 1);
        pte(&ram, 0x1000, 0x2000, 1);
        for vpn in [4, 6] {
            pte(&ram, 0x2000 + 8 * vpn, 0x3000, 0xdb);
        }
        pte(&ram, 0x2000 + 7 * 8, 0x4000, 0xd7);
        for (i, word) in [0x00000317u32, 0x0000b283, 0x00128293, 0x0050b023, 0xfe0008e3]
            .into_iter()
            .enumerate()
        {
            ram.0
                .write(DRAM_BASE + 0x3000 + 4 * i as u64, Width::Word, u64::from(word))
                .unwrap();
        }
        cpu.x[1] = 0x7000;
        let clock = Cell::new(0);
        let mut cost = 0;
        let mut timing = Timing::default();
        let mut observations = vec![];
        for phase in 0..5 {
            cpu.pc = if phase == 0 { 0x4000 } else { 0x6000 };
            if phase >= 2 {
                pte(&ram, 0x2000 + 7 * 8, 0x5000, if phase == 2 { 0xd7 } else { 0xd3 });
                mmu.fence();
            }
            if phase == 4 {
                // Restrict a previously writable page at a subpage boundary.
                cpu.privilege = Privilege::User;
                cpu.csrs.status = FS;
                pte(&ram, 0x2000 + 7 * 8, 0x5000, 0xd7);
                cpu.csrs.pmp.set_address(0, (DRAM_BASE + 0x5008) >> 2);
                cpu.csrs.pmp.set_address(1, (DRAM_BASE + 0x8000) >> 2);
                cpu.csrs.pmp.set_config(1, 0x09);
                cpu.x[1] = 0x7008;
                mmu.fence();
            }
            let mut fault = None;
            for _ in 0..8 {
                let mut pace = Pace {
                    clock: &clock,
                    instruction_cycles: cost,
                    limit: 256,
                    horizon: clock.get() + 300,
                };
                let step = cpu.run(
                    &mut ram,
                    &mut mmu,
                    &Timed(enabled),
                    &mut timing,
                    cost,
                    &mut pace,
                    &mut |_, _| None,
                );
                cost = pace.instruction_cycles;
                clock.set(clock.get() + cost);
                if let Step::Trap(trap) = step {
                    fault = Some(trap);
                    break;
                }
            }
            observations.push((
                cpu.x[6],
                cpu.x[5],
                cpu.csrs.cycle,
                cpu.csrs.instret,
                ram.0.read(DRAM_BASE + 0x4000, Width::Double).unwrap(),
                ram.0.read(DRAM_BASE + 0x5000, Width::Double).unwrap(),
                fault,
            ));
        }
        (observations, timing.blocks)
    }
    let (before, _) = run(false);
    let (after, native) = run(true);
    assert!(native > 0);
    assert_eq!(before, after);
    assert_eq!((after[0].0, after[1].0), (0x4000, 0x6000));
    assert_eq!(
        after[3].6.unwrap(),
        crate::riscv::Trap {
            cause: 15,
            value: 0x7000
        }
    );
    assert_eq!(after[2].5, after[3].5);
    assert_eq!(
        after[4].6.unwrap(),
        crate::riscv::Trap {
            cause: 7,
            value: 0x7008
        }
    );
}

#[test]
fn instruction_fences_invalidate_hot_and_untouched_tags_through_epoch_wrap() {
    let mut ram = Ram(Ddr::new(8192));
    let mut cpu = Registers::for_ant();
    let mut mmu = Mmu::default();
    let input = Inputs::default();
    let pc = DRAM_BASE + 16;
    let other = DRAM_BASE + 130;
    let fence = DRAM_BASE + 266;
    let addi = |value: u32| (value << 20) | (1 << 7) | 0x13;
    let step = |cpu: &mut crate::riscv::registers::AntRegisters, ram: &mut Ram, mmu: &mut Mmu, at: u64| {
        cpu.pc = at;
        assert!(matches!(cpu.step(ram, mmu, &input, 0), Step::Retired { .. }));
    };
    ram.0.write(fence, Width::Word, 0x100f).unwrap();
    ram.0.write(pc, Width::Word, u64::from(addi(1))).unwrap();
    ram.0.write(other, Width::Word, u64::from(addi(17))).unwrap();
    step(&mut cpu, &mut ram, &mut mmu, other);
    assert_eq!(cpu.x[1], 17);
    ram.0.write(other, Width::Word, u64::from(addi(33))).unwrap();
    for i in 1..=512u32 {
        step(&mut cpu, &mut ram, &mut mmu, pc);
        assert_eq!(cpu.x[1], u64::from(i));
        ram.0.write(pc, Width::Word, u64::from(addi(i + 1))).unwrap();
        step(&mut cpu, &mut ram, &mut mmu, pc);
        assert_eq!(cpu.x[1], u64::from(i));
        step(&mut cpu, &mut ram, &mut mmu, fence);
        if i == 256 {
            step(&mut cpu, &mut ram, &mut mmu, other);
            assert_eq!(cpu.x[1], 33);
        }
    }
    step(&mut cpu, &mut ram, &mut mmu, pc);
    assert_eq!(cpu.x[1], 513);
}

#[test]
fn native_exit_preserves_high_pc_and_each_signed_and_unsigned_branch_condition() {
    let pc = 0xffff_ffff_8010_0120;
    let ram = Ddr::new(64);
    let mut f = [0; 32];
    let mut fcsr = 0;
    for (funct, condition) in [
        (0, (|a: u64, b: u64| a == b) as fn(u64, u64) -> bool),
        (1, |a, b| a != b),
        (4, |a, b| (a as i64) < b as i64),
        (5, |a, b| (a as i64) >= b as i64),
        (6, |a, b| a < b),
        (7, |a, b| a >= b),
    ] {
        // Two nops followed by a branch on x1 and x2 back to the first instruction.
        let branch = 0xfe20_8ce3 | (funct << 12);
        let entries = [0x13, 0x13, branch].map(|raw| Decoded::new(raw, raw));
        let block = NativeBlock::compile(arena(), pc, &entries).unwrap();
        for (a, b) in [(0, 0), (0, u64::MAX), (u64::MAX, 0), (3, 2)] {
            let mut x = [0; 32];
            x[1] = a;
            x[2] = b;
            let exit = block.execute(&mut x, &mut f, &mut fcsr, &ram, None, None, &mut super::tlb::HostTlb::new(), 0).0;
            assert_eq!(retired_of(&exit), 3);
            assert_eq!(exit.next_pc, if condition(a, b) { pc } else { pc + 12 });
        }
    }
    for (jump, target) in [(0x008002efu32, pc + 16), (0xfff082e7, 0x1234567840)] {
        let code = [0x13, 0x13, jump].map(|raw| Decoded::new(raw, raw));
        let block = NativeBlock::compile(arena(), pc, &code).unwrap();
        let mut x = [0; 32];
        x[1] = 0x1234567842;
        let exit = block.execute(&mut x, &mut f, &mut fcsr, &ram, None, None, &mut super::tlb::HostTlb::new(), 0).0;
        assert_eq!((retired_of(&exit), exit.next_pc, x[5]), (3, target, pc + 12));
    }
    let code = [0x0000b103, 0x13, 0x13].map(|raw| Decoded::new(raw, raw));
    let block = NativeBlock::compile(arena(), pc, &code).unwrap();
    let exit = block.execute(&mut [0; 32], &mut f, &mut fcsr, &ram, None, None, &mut super::tlb::HostTlb::new(), 0).0;
    assert_eq!((retired_of(&exit), exit.next_pc), (0, pc));
    let words = [0x13, 0x13, 0x0000b103]; // ld x2,0(x1) outside RAM
    let block = NativeBlock::compile(arena(), pc, &words.map(|raw| Decoded::new(raw, raw))).unwrap();
    let exit = block.execute(&mut [0; 32], &mut f, &mut fcsr, &ram, None, None, &mut super::tlb::HostTlb::new(), 0).0;
    assert_eq!((retired_of(&exit), exit.next_pc), (2, pc + 8));
}

#[test]
fn straddling_jalr_uses_its_original_base_and_one_fetch_line() {
    let pc = 0xffff_ffff_8100_0036;
    let ram = Ddr::new(128);
    let mut x = [0; 32];
    let mut f = [0; 32];
    let mut fcsr = 0;
    x[1] = 0x1234500a;
    let words = [0x13, 0x13, 0xfff080e7]; // jalr ra,-1(ra) starts at offset 62.
    let block = NativeBlock::compile(arena(), pc, &words.map(|raw| Decoded::new(raw, raw))).unwrap();
    assert_eq!((block.bytes, block.first_line_span), (12, 12));
    let exit = block.execute(&mut x, &mut f, &mut fcsr, &ram, None, None, &mut super::tlb::HostTlb::new(), 0).0;
    assert_eq!((exit.next_pc, x[1], retired_of(&exit)), (0x12345008, pc + 12, 3));

    let words = [0x13, 0x13, 0x13, 0x13];
    let block = NativeBlock::compile(arena(), pc, &words.map(|raw| Decoded::new(raw, raw))).unwrap();
    assert_eq!((block.bytes, block.first_line_span), (16, 12));
}

// A block runs from the arena it was placed in; a test's blocks keep theirs.
fn arena() -> &'static mut super::code::Arena {
    Box::leak(Box::new(super::code::Arena::new()))
}

// The instructions a block retired, without its taken-branch mark.
fn retired_of(exit: &super::block::BlockExit) -> usize {
    exit.retired & !(super::block::TAKEN as usize)
}
