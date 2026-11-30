use crate::riscv::{
    bus::{Bus, HartBus, Width},
    compressed,
    csr::{Csrs, FS, INTERRUPTS, MIE, MPIE, MPP, MPRV, SIE, SPIE, SPP, TSR, TVM, TW},
    decoded::{Decoded, Op},
    input::Environment,
    mmu::{Mmu, TranslationContext},
    Access, Privilege, Trap,
};
use crate::timing::CpuTiming;
use std::cell::Cell;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CustomInstruction {
    pub instruction: u32,
    pub pc: u64,
    pub rs1: u64,
    pub rs2: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Step {
    Retired {
        pc: u64,
        instruction: u32,
        /// The instruction as its 4-byte form: itself, or what its compressed form stands for.
        decoded: u32,
        /// The register its rs1 field names, before the instruction (the base of a memory access).
        operand: u64,
    },
    Trap(Trap),
    Waiting,
    /// A custom instruction could not issue: the registers stays at it.
    Stalled,
    Custom(CustomInstruction),
}

/// How far a run of instructions goes.
pub struct Pace<'a> {
    /// The cycle of the instruction the run is at.
    pub clock: &'a Cell<u64>,
    /// The cycles from the last retired instruction to the next.
    pub instruction_cycles: u64,
    /// The cycle no instruction after the first is at or beyond.
    pub horizon: u64,
    /// The instructions the run may still take.
    pub limit: u64,
}

/// The decoded instructions the hart keeps, by the physical address they were fetched from: what an instruction is
/// does not depend on the translation that reached it.
const CODE: usize = 1 << 17;

/// The page the hart fetches from, as its translation stood when the hart entered it: a fetch from the page under
/// the same translation needs no other. Only a page the PMP allows whole is kept.
#[derive(Clone, Copy)]
struct FetchPage {
    page: u64,
    privilege: Privilege,
    satp: crate::riscv::mmu::Satp,
    pmp_generation: u64,
    mmu_generation: u64,
    /// Add to the virtual PC to obtain the physical instruction tag in this epoch.
    tag_offset: u64,
}

impl FetchPage {
    const NONE: Self = Self {
        page: u64::MAX,
        privilege: Privilege::Machine,
        satp: crate::riscv::mmu::Satp::BARE,
        pmp_generation: 0,
        mmu_generation: 0,
        tag_offset: 0,
    };
}


#[derive(Clone, Copy)]
struct TranslationPage {
    virtual_page: u64,
    offset: u64,
    mode: u64,
    status: u64,
    pmp_generation: u64,
    mmu_generation: u64,
    pmp_covers_page: bool,
}

impl TranslationPage {
    const EMPTY: Self = Self {
        virtual_page: u64::MAX,
        offset: 0,
        mode: 0,
        status: 0,
        pmp_generation: 0,
        mmu_generation: 0,
        pmp_covers_page: false,
    };
}

#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
/// Data translations observed by the interpreter in this execution context.
/// A warm whole-page read grant and a warm whole-page write grant are distinct.
pub(crate) struct NativeMapping<'a> {
    pages: &'a [Cell<TranslationPage>; 768],
    mode: u64,
    status: u64,
    pmp_generation: u64,
    mmu_generation: u64,
    recent: [Cell<Option<(u64, u64)>>; 2],
}

#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
impl NativeMapping<'_> {
    #[inline]
    pub(crate) fn physical(&self, address: u64, store: bool) -> Option<u64> {
        let page = address >> 12;
        let recent = &self.recent[usize::from(store)];
        if let Some((tag, offset)) = recent.get() {
            if tag == page {
                return Some(address.wrapping_add(offset));
            }
        }
        let access = if store { Access::Store } else { Access::Load };
        let entry = self.pages[Registers::<CODE>::slot(page, access)].get();
        if entry.virtual_page != page
            || entry.mode != self.mode
            || entry.status != self.status
            || entry.pmp_generation != self.pmp_generation
            || entry.mmu_generation != self.mmu_generation
            || !entry.pmp_covers_page
        {
            return None;
        }
        recent.set(Some((page, entry.offset)));
        Some(address.wrapping_add(entry.offset))
    }
}

pub struct Registers<const ENTRIES: usize = CODE> {
    pub id: u64,
    pub pc: u64,
    pub privilege: Privilege,
    pub csrs: Csrs,
    pub x: [u64; 32],
    pub f: [u64; 32],
    /// The hart has half-precision loads, stores, moves and conversions.
    pub half_precision: bool,
    waiting: bool,
    custom: Option<CustomInstruction>,
    code: Box<[Decoded; ENTRIES]>,
    code_tags: Box<[u64; ENTRIES]>,
    /// FENCE.I generation in the eight tag bits above the 56-bit physical address.
    instruction_epoch: u64,
    /// FENCE.I instructions so far: a translated block is checked against memory after one.
    fences: u64,
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    native: Option<crate::native::BlockCache>,
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    host_tlb: Box<crate::native::HostTlb>,
    fetched: FetchPage,
    /// The translations of pages, by access and a hash of the page.
    pages: [Cell<TranslationPage>; 768],
}

pub type AntRegisters = Registers<1024>;

impl Registers {
    pub fn new(id: u64, reset_pc: u64) -> Self {
        Self::allocate(id, reset_pc)
    }
}

impl AntRegisters {
    /// Ant fetches its code locally and can reuse the decode table across tasks.
    pub fn for_ant() -> Self {
        Self::allocate(0, 0)
    }
}

impl<const ENTRIES: usize> Registers<ENTRIES> {
    pub fn begin_ant_task(&mut self, entry: u64) {
        self.pc = entry;
        self.x.fill(0);
        self.csrs = Csrs::default();
        self.custom = None;
    }

    /// Retire a word already fetched from Ant's local code store. Each call sees the current word
    /// even when a new task has replaced the previous program at the same PC.
    pub fn step_ant(&mut self, bus: &mut impl HartBus, mmu: &Mmu, inputs: &impl Environment, raw: u32) -> Step {
        let index = (self.pc as usize >> 2) & (ENTRIES - 1);
        if self.code[index].raw != raw {
            self.code[index] = Decoded::new(raw, raw);
        }
        self.execute_decoded(bus, mmu, inputs, self.code[index])
    }

    fn allocate(id: u64, reset_pc: u64) -> Self {
        Self {
            id,
            pc: reset_pc,
            privilege: Privilege::Machine,
            csrs: Csrs::default(),
            x: [0; 32],
            f: [0; 32],
            half_precision: false,
            waiting: false,
            custom: None,
            code: vec![Decoded::NONE; ENTRIES].into_boxed_slice().try_into().ok().unwrap(),
            instruction_epoch: 0,
            fences: 0,
            code_tags: vec![u64::MAX; ENTRIES].into_boxed_slice().try_into().ok().unwrap(),
            #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
            native: None,
            #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
            host_tlb: Box::new(crate::native::HostTlb::new()),
            fetched: FetchPage::NONE,
            pages: [const { Cell::new(TranslationPage::EMPTY) }; 768],
        }
    }

    pub fn register(&self, index: usize) -> u64 {
        self.x[index]
    }

    pub fn set_register(&mut self, index: usize, value: u64) {
        if index != 0 {
            self.x[index] = value;
        }
    }

    pub fn translation_context(&self) -> TranslationContext<'_> {
        TranslationContext {
            privilege: self.privilege,
            satp: self.csrs.satp,
            mstatus: self.csrs.status,
            pmp: &self.csrs.pmp,
        }
    }

    #[inline(always)]
    fn translate(
        &self,
        bus: &mut impl Bus,
        mmu: &Mmu,
        address: u64,
        width: Width,
        access: Access,
    ) -> Result<u64, Trap> {
        if address & (width as u64 - 1) != 0 {
            return Err(access.misaligned(address));
        }
        // A data access in ordinary M mode with no active PMP region is physical.
        if access != Access::Fetch
            && self.privilege == Privilege::Machine
            && self.csrs.status & MPRV == 0
            && self.csrs.pmp.is_empty()
        {
            return if address >> 56 == 0 {
                Ok(address)
            } else {
                Err(access.fault(address))
            };
        }
        let page = address >> 12;
        let generation = mmu.generation();
        let slot = Self::slot(page, access);
        let cached = self.pages[slot].get();
        // satp.MODE is either 0 or 8. Its unused mode bits can carry the privilege
        // for this comparison while retaining the full ASID and PPN.
        let mode = self.csrs.satp.read() | ((self.privilege as u64) << 60);
        let mismatch = (cached.virtual_page ^ page)
            | (cached.mode ^ mode)
            | (cached.status ^ self.csrs.status)
            | (cached.pmp_generation ^ self.csrs.pmp.generation())
            | (cached.mmu_generation ^ generation);
        if mismatch != 0 {
            return self.translate_page(bus, mmu, address, width, access, generation);
        }
        let physical = address.wrapping_add(cached.offset);
        if !cached.pmp_covers_page
            && !self.csrs.pmp.allows(
                physical,
                width,
                access,
                self.translation_context().effective_privilege(access),
            )
        {
            return Err(access.fault(address));
        }
        Ok(physical)
    }

    #[inline(never)]
    fn translate_page(
        &self,
        bus: &mut impl Bus,
        mmu: &Mmu,
        address: u64,
        width: Width,
        access: Access,
        generation: u64,
    ) -> Result<u64, Trap> {
        let page = address >> 12;
        let slot = Self::slot(page, access);
        let context = self.translation_context();
        let mode = context.effective_privilege(access);
        let physical = mmu.translate(bus, &context, address, width, access)?;
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        if access != Access::Fetch {
            self.host_tlb.evict(access == Access::Store, self.pages[slot].get().virtual_page);
        }
        self.pages[slot].set(TranslationPage {
            virtual_page: page,
            offset: physical.wrapping_sub(address),
            mode: self.csrs.satp.read() | ((self.privilege as u64) << 60),
            status: self.csrs.status,
            pmp_generation: self.csrs.pmp.generation(),
            mmu_generation: generation,
            pmp_covers_page: self.csrs.pmp.allows_range(physical & !0xfff, 4096, access, mode),
        });
        Ok(physical)
    }

    /// Where the translation of a page for an access is kept.
    #[inline(always)]
    fn slot(page: u64, access: Access) -> usize {
        let bucket = ((page ^ (page >> 5)) & 255) as usize;
        bucket * 3
            + match access {
                Access::Fetch => 0,
                Access::Load => 1,
                Access::Store => 2,
            }
    }

    fn cache_decoded(&mut self, index: usize, tag: u64, code: Decoded) {
        self.code_tags[index] = tag;
        self.code[index] = code;
    }

    /// The instruction at the PC, translated, fetched from memory and decoded.
    #[inline(never)]
    fn fetch_decoded(&mut self, bus: &mut impl Bus, mmu: &Mmu) -> Result<Decoded, Trap> {
        let address = self.translate(bus, mmu, self.pc, Width::Half, Access::Fetch)?;
        let tag = self.instruction_epoch | address;
        let page = self.pc >> 12;
        let covered = self.pages[Self::slot(page, Access::Fetch)].get().pmp_covers_page;
        self.fetched = if covered {
            FetchPage {
                page,
                privilege: self.privilege,
                satp: self.csrs.satp,
                pmp_generation: self.csrs.pmp.generation(),
                mmu_generation: mmu.generation(),
                tag_offset: tag.wrapping_sub(self.pc),
            }
        } else {
            FetchPage::NONE
        };
        let index = (address as usize >> 1) & (ENTRIES - 1);
        if covered && self.code_tags[index] == tag {
            return Ok(self.code[index]);
        }
        // A wholly executable page permits both halfwords. MMIO and the last
        // halfword of a page retain their individual fetches and fault addresses.
        if covered && self.pc & 0xfff <= 0xffc {
            if let Some(raw) = bus.fetch_ram_word(address) {
                let code = if raw & 3 == 3 {
                    Decoded::new(raw, raw)
                } else {
                    let low = raw as u16;
                    Decoded::new(u32::from(low), compressed::decode(low)?)
                };
                self.cache_decoded(index, tag, code);
                return Ok(code);
            }
        }
        let low = bus
            .fetch(address, Width::Half)
            .map_err(|_| Access::Fetch.fault(self.pc))? as u32;
        if low & 3 != 3 {
            let decoded = Decoded::new(low, compressed::decode(low as u16)?);
            self.cache_decoded(index, tag, decoded);
            return Ok(decoded);
        }
        // An instruction that runs into the next page depends on that page's translation too: it is not kept.
        let crossing = self.pc & 0xfff == 0xffe;
        let upper = if crossing {
            self.translate(bus, mmu, self.pc.wrapping_add(2), Width::Half, Access::Fetch)?
        } else {
            let upper = address + 2;
            if upper >> 56 != 0
                || (!covered && !self.csrs.pmp.allows(upper, Width::Half, Access::Fetch, self.privilege))
            {
                return Err(Access::Fetch.fault(self.pc.wrapping_add(2)));
            }
            upper
        };
        let high = bus
            .fetch(upper, Width::Half)
            .map_err(|_| Access::Fetch.fault(self.pc.wrapping_add(2)))? as u32;
        let raw = low | high << 16;
        let decoded = Decoded::new(raw, raw);
        if !crossing {
            self.cache_decoded(index, tag, decoded);
        }
        Ok(decoded)
    }

    /// One instruction, `cycles` after the last: an enabled pending interrupt, or the instruction at the PC.
    pub fn step(&mut self, bus: &mut impl HartBus, mmu: &Mmu, inputs: &impl Environment, cycles: u64) -> Step {
        assert!(
            self.custom.is_none(),
            "complete the pending custom instruction before stepping"
        );
        if self.csrs.inhibit & 1 == 0 {
            self.csrs.cycle = self.csrs.cycle.wrapping_add(cycles);
        }
        if let Some(step) = self.interrupt(inputs) {
            return step;
        }
        self.instruction::<false>(bus, mmu, inputs)
    }

    /// The instructions from the one `pace.clock` stands at, `cycles` after the last, each at the cycle `timing`
    /// gives it. Interrupts are taken before the first only, so the run ends with whatever can make one pending
    /// or enabled, or needs the hart around the registers: an instruction that does more than retire, a system or
    /// fence instruction, an access to a peripheral, an event of the environment, and the pace's limit and horizon.
    /// Returns the step of the last instruction; one that retired is timed, and `pace.instruction_cycles` are the
    /// cycles to the next.
    pub fn run(
        &mut self,
        bus: &mut impl HartBus,
        mmu: &mut Mmu,
        inputs: &impl Environment,
        timing: &mut impl CpuTiming,
        cycles: u64,
        pace: &mut Pace<'_>,
        read_register0: &mut dyn FnMut(CustomInstruction, u64) -> Option<(u64, u64)>,
    ) -> Step {
        // A system or fence instruction ends this run. A memory interlock that
        // becomes ready in the meantime can be picked up on the next run.
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        let native = {
            let physical_mode = self.privilege == Privilege::Machine
                && self.csrs.status & (MPRV | FS) == FS
                && self.csrs.pmp.is_empty()
                && self.csrs.ie & INTERRUPTS == 0;
            timing.supports_blocks()
                && inputs.allow_native_blocks()
                && (physical_mode || self.privilege != Privilege::Machine)
        };
        let mut stable_read = None;
        let events = inputs.events();
        let mut step = self.step(bus, mmu, inputs, cycles);
        loop {
            if let Step::Custom(request) = step {
                stable_read = None;
                if request.instruction & 0x7f == 0x0b {
                    if let Some((value, before)) = read_register0(request, pace.clock.get()) {
                        if before > pace.clock.get() && inputs.allow_native_blocks() {
                            stable_read = Some((request, value, before, pace.limit));
                        }
                        step = self.complete_custom(Ok((request.instruction & (1 << 14) != 0).then_some(value)));
                    }
                }
            }
            pace.limit -= 1;
            let Step::Retired {
                pc,
                instruction,
                decoded,
                operand,
            } = step
            else {
                return step;
            };
            pace.instruction_cycles = timing.instruction(pc, instruction, decoded, operand);
            let cycle = pace.clock.get() + pace.instruction_cycles;
            if matches!(decoded & 0x7f, 0x0f | 0x73)
                || bus.peripheral()
                || inputs.events() != events
                || pace.limit == 0
                || cycle >= pace.horizon
            {
                return step;
            }
            pace.clock.set(cycle);
            if self.csrs.inhibit & 1 == 0 {
                self.csrs.cycle = self.csrs.cycle.wrapping_add(pace.instruction_cycles);
            }
            #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
            if native && self.fetched.page == self.pc >> 12 {
                self.run_native(bus, mmu, inputs, events, timing, pace);
            }
            if let Some((request, value, before, limit)) = stable_read {
                if self.pc == request.pc && limit - pace.limit == 3 && pc == request.pc.wrapping_add(8) {
                    self.run_register_polls(timing, pace, request, value, before, read_register0);
                    stable_read = None;
                }
            }
            // A trap, CSR change, return from trap or fence ends this run.
            step = self.instruction::<true>(bus, mmu, inputs);
        }
    }

    // The preceding pass through the loop executed in full. Its read, mask and taken
    // branch must still be the decoded instructions of the current executable page.
    #[inline(never)]
    fn run_register_polls(
        &mut self,
        timing: &mut impl CpuTiming,
        pace: &mut Pace<'_>,
        request: CustomInstruction,
        value: u64,
        stable_before: u64,
        read_register0: &mut dyn FnMut(CustomInstruction, u64) -> Option<(u64, u64)>,
    ) {
        let start = request.pc;
        let clock = pace.clock.get();
        if clock >= stable_before || pace.limit <= 3 || start >> 12 != self.fetched.page || start & 63 > 52 {
            return;
        }
        let tag = start.wrapping_add(self.fetched.tag_offset);
        let tags = [tag, tag + 4, tag + 8];
        let indices = tags.map(|tag| (tag as usize >> 1) & (ENTRIES - 1));
        if indices.map(|i| self.code_tags[i]) != tags {
            return;
        }
        let [read, mask, branch] = indices.map(|i| self.code[i]);
        let rd = ((read.insn >> 7) & 31) as u8;
        // A custom-0 read with both sources x0, ANDI of its result, then BEQ to the read.
        if read.raw != request.instruction
            || read.raw & 0x01ff_f07f != 0x400b
            || rd == 0
            || mask.op != Op::Andi
            || mask.raw & 3 != 3
            || mask.rs1 != rd
            || mask.rd == 0
            || branch.op != Op::Beq
            || branch.rs1 != mask.rd
            || branch.rs2 != 0
            || branch.imm != -8
            || value & mask.imm as u64 != 0
        {
            return;
        }
        let fallthrough = start.wrapping_add(if branch.raw & 3 == 3 { 12 } else { 10 });
        let Some(period) = timing.register_poll_period(start, fallthrough) else {
            return;
        };
        // Leave the next architectural instruction before both the scheduling horizon and
        // the retirement limit. None of these reads can observe the device changing state.
        let iterations = ((pace.horizon - clock - 1) / period)
            .min((pace.limit - 1) / 3)
            .min(1 + (stable_before - clock - 1) / period);
        if iterations == 0 {
            return;
        }
        // The hart and peripheral observe the same last read of the same value. A complete
        // trip leaves the registers, next PC and held instruction-cache line unchanged.
        let last = clock + (iterations - 1) * period;
        assert_eq!(read_register0(request, last).map(|(value, _)| value), Some(value));
        let cycles = iterations * period;
        timing.advance_register_polls(cycles);
        pace.clock.set(clock + cycles);
        pace.limit -= iterations * 3;
        pace.instruction_cycles = 1;
        if self.csrs.inhibit & 1 == 0 {
            self.csrs.cycle = self.csrs.cycle.wrapping_add(cycles);
        }
        if self.csrs.inhibit & 4 == 0 {
            self.csrs.instret = self.csrs.instret.wrapping_add(iterations * 3);
        }
    }

    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    fn run_native(
        &mut self,
        bus: &impl Bus,
        mmu: &Mmu,
        inputs: &impl Environment,
        events: u64,
        timing: &mut impl CpuTiming,
        pace: &mut Pace<'_>,
    ) {
        let Some((memory, cache)) = bus.direct_ram() else {
            return;
        };
        // Made at the first block: most calls find none.
        let mut mapping = None;
        while pace.limit > 3 && self.fetched.page == self.pc >> 12 && inputs.events() == events {
            let Some(entry_cycles) = timing.block_entry_cycles(self.pc) else {
                break;
            };
            let cache_blocks = self.native.get_or_insert_with(crate::native::BlockCache::new);
            let Some(block) = cache_blocks.at(
                self.pc,
                self.pc.wrapping_add(self.fetched.tag_offset),
                &self.code_tags,
                &self.code,
                memory,
                self.fences,
            ) else {
                break;
            };
            if block.uses_float && self.csrs.status & FS != FS {
                break;
            }
            let cycle = pace.clock.get();
            let first_line_bytes = u64::from(block.first_line_span);
            // A second line can miss even if the first was already resident.
            // Reserve its worst case before executing, then charge only actual fetches.
            let extra_bound = if u64::from(block.bytes) > first_line_bytes {
                let Some(bound) = timing.additional_line_bound() else {
                    break;
                };
                bound
            } else {
                0
            };
            if block.len() as u64 >= pace.limit || block.cycles() + entry_cycles + extra_bound >= pace.horizon - cycle {
                break;
            }
            let mapping = mapping.get_or_insert_with(|| {
                let physical =
                    self.privilege == Privilege::Machine && self.csrs.status & MPRV == 0 && self.csrs.pmp.is_empty();
                let mode = self.csrs.satp.read() | ((self.privilege as u64) << 60);
                let status = self.csrs.status;
                let pmp_generation = self.csrs.pmp.generation();
                let mmu_generation = mmu.generation();
                self.host_tlb.enter(if physical {
                    [u64::MAX - 1, 0, 0, 0]
                } else {
                    [mode, status, pmp_generation, mmu_generation]
                });
                (
                    physical,
                    NativeMapping {
                        pages: &self.pages,
                        mode,
                        status,
                        pmp_generation,
                        mmu_generation,
                        recent: Default::default(),
                    },
                )
            });
            // The passes after the first a translated loop may repeat: each starts where this loop would
            // run the block again, under the same limit and horizon.
            let repeat = timing.loop_entry_cycles().filter(|_| block.loop_retired != 0);
            let budget = repeat.map_or(0, |again| {
                let n = u64::from(block.loop_retired);
                let pass = u64::from(block.ends[n as usize - 1].cycles);
                let limit = pace.limit - n;
                let clock = cycle + entry_cycles + pass;
                let bound = block.cycles() + again + extra_bound;
                let by_limit = if limit > block.len() as u64 {
                    (limit - block.len() as u64 - 1) / n + 1
                } else {
                    0
                };
                let by_horizon = if pace.horizon > clock + bound {
                    (pace.horizon - clock - bound - 1) / (pass + again) + 1
                } else {
                    0
                };
                by_limit.min(by_horizon)
            });
            let start = self.pc;
            let (exit, loops) = block.execute(
                &mut self.x,
                &mut self.f,
                &mut self.csrs.fcsr,
                memory,
                cache,
                if mapping.0 { None } else { Some(&mapping.1) },
                &mut self.host_tlb,
                budget,
            );
            let mut entry_cycles = entry_cycles;
            let mut cycle = cycle;
            if loops != 0 {
                // Each repeated pass ended at the loop's branch: its fetch stayed in the line of the first.
                let again = repeat.unwrap();
                let n = u64::from(block.loop_retired);
                let pass = &block.ends[n as usize - 1];
                let cycles = u64::from(pass.cycles) + entry_cycles + (loops - 1) * (u64::from(pass.cycles) + again);
                timing.commit_block_fetch(start, start.wrapping_add(u64::from(pass.bytes)));
                cycle += cycles;
                pace.clock.set(cycle);
                pace.limit -= loops * n;
                // A one-instruction pass also pays the entry of the last repeated pass.
                let last_entry = if loops == 1 { entry_cycles } else { again };
                pace.instruction_cycles = u64::from(pass.last_cycles) + if n == 1 { last_entry } else { 0 };
                if self.csrs.inhibit & 1 == 0 {
                    self.csrs.cycle = self.csrs.cycle.wrapping_add(cycles);
                }
                if self.csrs.inhibit & 4 == 0 {
                    self.csrs.instret = self.csrs.instret.wrapping_add(loops * n);
                }
                entry_cycles = again;
            }
            let taken = exit.retired & crate::native::TAKEN as usize != 0;
            let retired = exit.retired & !(crate::native::TAKEN as usize);
            if retired == 0 {
                self.pc = start;
                break;
            }
            let prefix = &block.ends[retired - 1];
            let mut delta = u64::from(prefix.cycles) + entry_cycles;
            let end = start.wrapping_add(u64::from(prefix.bytes));
            let mut last_extra = if retired == 1 { entry_cycles } else { 0 };
            if u64::from(prefix.bytes) > first_line_bytes {
                let second = start + first_line_bytes;
                timing.commit_block_fetch(start, second);
                let refill = timing.block_entry_cycles(second).unwrap();
                delta += refill;
                if retired > 1 && u64::from(block.ends[retired - 2].bytes) == first_line_bytes {
                    last_extra += refill
                }
                timing.commit_block_fetch(second, end);
            } else {
                timing.commit_block_fetch(start, end);
            }

            pace.clock.set(cycle + delta);
            pace.limit -= retired as u64;
            pace.instruction_cycles = u64::from(prefix.last_cycles) + last_extra;

            self.pc = exit.next_pc;
            if self.csrs.inhibit & 1 == 0 {
                self.csrs.cycle = self.csrs.cycle.wrapping_add(delta);
            }
            if self.csrs.inhibit & 4 == 0 {
                self.csrs.instret = self.csrs.instret.wrapping_add(retired as u64);
            }
            // A callback declined the next instruction: the interpreter executes it.
            if retired < block.len() && !taken {
                break;
            }
        }
    }

    /// The enabled pending interrupt the hart takes, or its wait for one.
    fn interrupt(&mut self, inputs: &impl Environment) -> Option<Step> {
        let pending = if self.csrs.ie & INTERRUPTS != 0 {
            (inputs.interrupts() | self.csrs.software_pending | self.csrs.dma_pending()) & self.csrs.ie & INTERRUPTS
        } else {
            0
        };
        if pending != 0 {
            self.waiting = false;
            for cause in [11, 3, 7, 9, 1, 5, 16] {
                let mask = 1 << cause;
                let delegated = self.csrs.ideleg & mask != 0;
                let enabled = if delegated {
                    self.privilege == Privilege::User
                        || (self.privilege == Privilege::Supervisor && self.csrs.status & SIE != 0)
                } else {
                    self.privilege != Privilege::Machine || self.csrs.status & MIE != 0
                };
                if pending & mask != 0 && enabled {
                    let trap = Trap {
                        cause: (1 << 63) | cause,
                        value: 0,
                    };
                    self.enter_trap(trap);
                    return Some(Step::Trap(trap));
                }
            }
        }
        self.waiting.then_some(Step::Waiting)
    }

    /// The instruction at the PC.
    #[inline(always)]
    fn instruction<const SAME_CONTEXT: bool>(
        &mut self,
        bus: &mut impl HartBus,
        mmu: &Mmu,
        inputs: &impl Environment,
    ) -> Step {
        let page = &self.fetched;
        if page.page == self.pc >> 12
            && (SAME_CONTEXT
                || (page.privilege == self.privilege
                    && page.satp == self.csrs.satp
                    && page.pmp_generation == self.csrs.pmp.generation()
                    && page.mmu_generation == mmu.generation()))
        {
            let tag = self.pc.wrapping_add(page.tag_offset);
            let index = (tag as usize >> 1) & (ENTRIES - 1);
            if self.code_tags[index] == tag {
                return self.execute_decoded(bus, mmu, inputs, self.code[index]);
            }
        }
        self.fetch_and_execute(bus, mmu, inputs)
    }

    #[inline(never)]
    fn fetch_and_execute(&mut self, bus: &mut impl HartBus, mmu: &Mmu, inputs: &impl Environment) -> Step {
        match self.fetch_decoded(bus, mmu) {
            Ok(code) => self.execute_decoded(bus, mmu, inputs, code),
            Err(trap) => {
                self.enter_trap(trap);
                Step::Trap(trap)
            }
        }
    }

    #[inline(always)]
    fn execute_decoded(&mut self, bus: &mut impl HartBus, mmu: &Mmu, inputs: &impl Environment, code: Decoded) -> Step {
        let pc = self.pc;
        let operand = self.x[usize::from(code.rs1 & 31)];
        let a = operand;
        let rs2 = usize::from(code.rs2 & 31);
        let imm = code.imm as u64;
        let next = pc.wrapping_add(if code.raw & 3 == 3 { 4 } else { 2 });
        let word = |value: u32| Ok((value as i32 as u64, next));
        // The register value and the next PC.
        let result = match code.op {
            Op::Other => return self.other(bus, mmu, inputs, code.raw, code.insn, next),
            Op::FloatSignS | Op::FloatCompareS => {
                if self.csrs.status & FS == 0 {
                    Err(Trap::illegal(code.raw))
                } else {
                    let a = self.single_bits(usize::from(code.rs1 & 31));
                    let b = self.single_bits(usize::from(code.rs2 & 31));
                    self.csrs.status |= FS;
                    if code.op == Op::FloatSignS {
                        let bits = super::float::sign32(a, b, code.imm as u32);
                        self.f[((code.insn >> 7) & 31) as usize] = 0xffff_ffff_0000_0000 | bits;
                        Ok((0, next))
                    } else {
                        let result = crate::operators::float::compare32(a as u32, b as u32, code.imm as u32);
                        self.csrs.fcsr |= u8::from(result.status.contains(rustc_apfloat::Status::INVALID_OP)) << 4;
                        Ok((result.value, next))
                    }
                }
            }
            Op::Float => {
                if self.csrs.status & FS == 0 {
                    Err(Trap::illegal(code.raw))
                } else {
                    self.execute_float(code.insn).map(|()| (0, next))
                }
            }
            Op::FloatLoad | Op::FloatStore => {
                self.wait_memory(inputs);
                let width = match (code.insn >> 12) & 7 {
                    1 if self.half_precision => Some(Width::Half),
                    2 => Some(Width::Word),
                    3 => Some(Width::Double),
                    _ => None,
                };
                match width {
                    Some(w) if self.csrs.status & FS != 0 => {
                        let address = a.wrapping_add(imm);
                        if code.op == Op::FloatStore {
                            self.store(bus, mmu, address, w, self.f[usize::from(code.rs2 & 31)])
                                .map(|()| (0, next))
                        } else {
                            self.load(bus, mmu, address, w, Access::Load).map(|value| {
                                let box_mask = match w {
                                    Width::Half => 0xffff_ffff_ffff_0000,
                                    Width::Word => 0xffff_ffff_0000_0000,
                                    _ => 0,
                                };
                                self.f[((code.insn >> 7) & 31) as usize] = value | box_mask;
                                self.csrs.status |= FS;
                                (0, next)
                            })
                        }
                    }
                    _ => Err(Trap::illegal(code.raw)),
                }
            }
            Op::Lui => Ok((imm, next)),
            Op::Auipc => Ok((pc.wrapping_add(imm), next)),
            Op::Jal => Ok((next, pc.wrapping_add(imm))),
            Op::Jalr => Ok((next, a.wrapping_add(imm) & !1)),
            Op::Beq => Ok((0, if a == self.x[rs2] { pc.wrapping_add(imm) } else { next })),
            Op::Bne => Ok((0, if a != self.x[rs2] { pc.wrapping_add(imm) } else { next })),
            Op::Blt => Ok((
                0,
                if (a as i64) < self.x[rs2] as i64 {
                    pc.wrapping_add(imm)
                } else {
                    next
                },
            )),
            Op::Bge => Ok((
                0,
                if (a as i64) >= self.x[rs2] as i64 {
                    pc.wrapping_add(imm)
                } else {
                    next
                },
            )),
            Op::Bltu => Ok((0, if a < self.x[rs2] { pc.wrapping_add(imm) } else { next })),
            Op::Bgeu => Ok((0, if a >= self.x[rs2] { pc.wrapping_add(imm) } else { next })),
            Op::Lb | Op::Lh | Op::Lw | Op::Ld | Op::Lbu | Op::Lhu | Op::Lwu => {
                self.wait_memory(inputs);
                let address = a.wrapping_add(imm);
                let mut load = |width| self.load(bus, mmu, address, width, Access::Load);
                let value = match code.op {
                    Op::Lb => load(Width::Byte).map(|v| v as i8 as u64),
                    Op::Lh => load(Width::Half).map(|v| v as i16 as u64),
                    Op::Lw => load(Width::Word).map(|v| v as i32 as u64),
                    Op::Lbu => load(Width::Byte),
                    Op::Lhu => load(Width::Half),
                    Op::Lwu => load(Width::Word),
                    _ => load(Width::Double),
                };
                value.map(|v| (v, next))
            }
            Op::Sb | Op::Sh | Op::Sw | Op::Sd => {
                self.wait_memory(inputs);
                let address = a.wrapping_add(imm);
                let mut store = |width| self.store(bus, mmu, address, width, self.x[rs2]);
                let result = match code.op {
                    Op::Sb => store(Width::Byte),
                    Op::Sh => store(Width::Half),
                    Op::Sw => store(Width::Word),
                    _ => store(Width::Double),
                };
                result.map(|()| (0, next))
            }
            Op::Addi => Ok((a.wrapping_add(imm), next)),
            Op::Slti => Ok((u64::from((a as i64) < imm as i64), next)),
            Op::Sltiu => Ok((u64::from(a < imm), next)),
            Op::Xori => Ok((a ^ imm, next)),
            Op::Ori => Ok((a | imm, next)),
            Op::Andi => Ok((a & imm, next)),
            Op::Slli => Ok((a << imm, next)),
            Op::Srli => Ok((a >> imm, next)),
            Op::Srai => Ok((((a as i64) >> imm) as u64, next)),
            Op::Addiw => word(a.wrapping_add(imm) as u32),
            Op::Slliw => word((a as u32) << imm),
            Op::Srliw => word((a as u32) >> imm),
            Op::Sraiw => word(((a as i32) >> imm) as u32),
            Op::Add => Ok((a.wrapping_add(self.x[rs2]), next)),
            Op::Mul => Ok((a.wrapping_mul(self.x[rs2]), next)),
            Op::Mulw => word((a as u32).wrapping_mul(self.x[rs2] as u32)),
            Op::Sub => Ok((a.wrapping_sub(self.x[rs2]), next)),
            Op::Sll => Ok((a << (self.x[rs2] & 63), next)),
            Op::Slt => Ok((u64::from((a as i64) < self.x[rs2] as i64), next)),
            Op::Sltu => Ok((u64::from(a < self.x[rs2]), next)),
            Op::Xor => Ok((a ^ self.x[rs2], next)),
            Op::Srl => Ok((a >> (self.x[rs2] & 63), next)),
            Op::Sra => Ok((((a as i64) >> (self.x[rs2] & 63)) as u64, next)),
            Op::Or => Ok((a | self.x[rs2], next)),
            Op::And => Ok((a & self.x[rs2], next)),
            Op::Addw => word((a as u32).wrapping_add(self.x[rs2] as u32)),
            Op::Subw => word((a as u32).wrapping_sub(self.x[rs2] as u32)),
            Op::Sllw => word((a as u32) << (self.x[rs2] & 31)),
            Op::Srlw => word((a as u32) >> (self.x[rs2] & 31)),
            Op::Sraw => word(((a as i32) >> (self.x[rs2] & 31)) as u32),
        };
        match result {
            Ok((value, next)) => {
                self.set_register(usize::from(code.rd & 31), value);
                self.pc = next;
                if self.csrs.inhibit & 4 == 0 {
                    self.csrs.instret = self.csrs.instret.wrapping_add(1);
                }
                Step::Retired {
                    pc,
                    instruction: code.raw,
                    decoded: code.insn,
                    operand,
                }
            }
            Err(mut trap) => {
                if trap.cause == 2 {
                    trap.value = code.raw.into();
                }
                self.enter_trap(trap);
                Step::Trap(trap)
            }
        }
    }

    /// A data access first drains the accelerator work attached to memory.
    #[inline(always)]
    fn wait_memory(&mut self, inputs: &impl Environment) {
        let cycles = inputs.memory_wait_cycles();
        if cycles != 0 && self.csrs.inhibit & 1 == 0 {
            self.csrs.cycle = self.csrs.cycle.wrapping_add(cycles);
        }
    }

    /// An instruction executed from its bits.
    #[inline(never)]
    fn other(
        &mut self,
        bus: &mut impl HartBus,
        mmu: &Mmu,
        inputs: &impl Environment,
        raw: u32,
        instruction: u32,
        next: u64,
    ) -> Step {
        let pc = self.pc;
        if matches!(instruction & 0x7f, 0x03 | 0x07 | 0x23 | 0x27 | 0x2f | 0x2b) {
            self.wait_memory(inputs);
        }
        let operand = self.x[((instruction >> 15) & 31) as usize];
        if matches!(instruction & 0x7f, 0x0b | 0x2b | 0x5b | 0x7b) {
            let request = CustomInstruction {
                instruction,
                pc,
                rs1: operand,
                rs2: self.x[((instruction >> 20) & 31) as usize],
            };
            self.custom = Some(request);
            return Step::Custom(request);
        }
        self.csrs.instret_written = false;
        let count_retired = self.csrs.inhibit & 4 == 0;
        match self.execute(bus, mmu, inputs, instruction, next) {
            Ok(next_pc) => {
                self.pc = next_pc;
                if count_retired && !self.csrs.instret_written {
                    self.csrs.instret = self.csrs.instret.wrapping_add(1);
                }
                Step::Retired {
                    pc,
                    instruction: raw,
                    decoded: instruction,
                    operand,
                }
            }
            Err(mut trap) => {
                if trap.cause == 2 {
                    trap.value = raw.into();
                }
                self.enter_trap(trap);
                Step::Trap(trap)
            }
        }
    }

    /// The custom instruction cannot issue while the DMA of the accelerator is
    /// stalled: the registers stays at it, without effect, and runs it again once
    /// it returns to it. It takes interrupt 16 when enabled, or waits for
    /// another interrupt.
    pub fn stall_custom(&mut self) -> Step {
        self.custom.take().expect("no custom instruction is pending");
        if self.csrs.ie & self.csrs.dma_pending() != 0 {
            Step::Stalled
        } else {
            self.waiting = true;
            Step::Waiting
        }
    }

    // The external extension supplies an optional integer result or an architectural trap.
    pub fn complete_custom(&mut self, result: Result<Option<u64>, Trap>) -> Step {
        let request = self.custom.take().expect("no custom instruction is pending");
        match result {
            Ok(value) => {
                if let Some(value) = value {
                    self.set_register(((request.instruction >> 7) & 31) as usize, value);
                }
                self.pc = request.pc.wrapping_add(4);
                if self.csrs.inhibit & 4 == 0 {
                    self.csrs.instret = self.csrs.instret.wrapping_add(1);
                }
                Step::Retired {
                    pc: request.pc,
                    instruction: request.instruction,
                    decoded: request.instruction,
                    operand: request.rs1,
                }
            }
            Err(trap) => {
                self.enter_trap(trap);
                Step::Trap(trap)
            }
        }
    }

    pub fn return_from_machine_trap(&mut self) {
        assert_eq!(self.privilege, Privilege::Machine);
        self.privilege = match (self.csrs.status & MPP) >> 11 {
            0 => Privilege::User,
            1 => Privilege::Supervisor,
            3 => Privilege::Machine,
            _ => unreachable!(),
        };
        let enable = if self.csrs.status & MPIE != 0 { MIE } else { 0 };
        self.csrs.status = (self.csrs.status & !(MIE | MPIE | MPP)) | enable | MPIE;
        if self.privilege != Privilege::Machine {
            self.csrs.status &= !MPRV;
        }
        self.pc = self.csrs.epc[1];
    }

    fn enter_trap(&mut self, trap: Trap) {
        let interrupt = trap.cause >> 63 != 0;
        let cause = trap.cause & !(1 << 63);
        let delegate = if interrupt { self.csrs.ideleg } else { self.csrs.edeleg };
        let supervisor = self.privilege != Privilege::Machine && cause < 64 && delegate & (1 << cause) != 0;
        let target = usize::from(!supervisor);
        self.csrs.epc[target] = self.pc & !1;
        self.csrs.cause[target] = trap.cause;
        self.csrs.tval[target] = trap.value;
        if supervisor {
            let saved = if self.csrs.status & SIE != 0 { SPIE } else { 0 };
            let previous = if self.privilege == Privilege::Supervisor {
                SPP
            } else {
                0
            };
            self.csrs.status = (self.csrs.status & !(SIE | SPIE | SPP)) | saved | previous;
            self.privilege = Privilege::Supervisor;
        } else {
            let saved = if self.csrs.status & MIE != 0 { MPIE } else { 0 };
            self.csrs.status = (self.csrs.status & !(MIE | MPIE | MPP)) | saved | ((self.privilege as u64) << 11);
            self.privilege = Privilege::Machine;
        }
        self.pc = self.csrs.tvec[target] & !3;
        if interrupt && self.csrs.tvec[target] & 3 == 1 {
            self.pc = self.pc.wrapping_add(4 * cause);
        }
        self.waiting = false;
    }

    #[inline(always)]
    pub fn load(&self, bus: &mut impl Bus, mmu: &Mmu, address: u64, width: Width, access: Access) -> Result<u64, Trap> {
        if access == Access::Load && address & (width as u64 - 1) != 0 {
            return self.load_unaligned(bus, mmu, address, width);
        }
        let physical = self.translate(bus, mmu, address, width, access)?;
        bus.read(physical, width).map_err(|_| access.fault(address))
    }

    /// The RAM a misaligned access inside one page names, when its page has one translation and one PMP
    /// verdict for all its bytes: it is then a single access, the same as its bytes in order.
    fn unaligned_ram<'a>(
        &self,
        bus: &'a impl Bus,
        address: u64,
        physical: u64,
        width: Width,
        access: Access,
    ) -> Option<(&'a crate::ddr::Ddr, Option<&'a crate::timing::CpuCache>)> {
        let bytes = width as u64;
        if address & 0xfff > 0x1000 - bytes {
            return None;
        }
        let physical_mode =
            self.privilege == Privilege::Machine && self.csrs.status & MPRV == 0 && self.csrs.pmp.is_empty();
        let entry = self.pages[Self::slot(address >> 12, access)].get();
        if !physical_mode && !(entry.virtual_page == address >> 12 && entry.pmp_covers_page) {
            return None;
        }
        let (memory, cache) = bus.direct_ram()?;
        let base = crate::ddr::DRAM_BASE;
        (physical >= base && physical + bytes <= base + memory.len() as u64).then_some((memory, cache))
    }

    #[inline(never)]
    fn load_unaligned(&self, bus: &mut impl Bus, mmu: &Mmu, address: u64, width: Width) -> Result<u64, Trap> {
        let physical = self.translate(bus, mmu, address, Width::Byte, Access::Load)?;
        if let Some((memory, cache)) = self.unaligned_ram(bus, address, physical, width, Access::Load) {
            let value = memory.read(physical, width).unwrap();
            if let Some(cache) = cache {
                cache.access(physical, false);
                let last = physical + width as u64 - 1;
                if last >> 6 != physical >> 6 {
                    cache.access(last, false);
                }
            }
            return Ok(value);
        }
        let mut value = 0;
        for byte in 0..width as u64 {
            let address = address.wrapping_add(byte);
            let physical = self.translate(bus, mmu, address, Width::Byte, Access::Load)?;
            value |= bus
                .read(physical, Width::Byte)
                .map_err(|_| Access::Load.fault(address))?
                << (8 * byte);
        }
        Ok(value)
    }

    #[inline(always)]
    pub fn store(&self, bus: &mut impl Bus, mmu: &Mmu, address: u64, width: Width, value: u64) -> Result<(), Trap> {
        if address & (width as u64 - 1) != 0 {
            return self.store_unaligned(bus, mmu, address, width, value);
        }
        let physical = self.translate(bus, mmu, address, width, Access::Store)?;
        bus.write(physical, width, value)
            .map_err(|_| Access::Store.fault(address))
    }

    #[inline(never)]
    fn store_unaligned(
        &self,
        bus: &mut impl Bus,
        mmu: &Mmu,
        address: u64,
        width: Width,
        value: u64,
    ) -> Result<(), Trap> {
        let physical = self.translate(bus, mmu, address, Width::Byte, Access::Store)?;
        if let Some((memory, cache)) = self.unaligned_ram(bus, address, physical, width, Access::Store) {
            memory.write(physical, width, value).unwrap();
            if let Some(cache) = cache {
                cache.access(physical, true);
                let last = physical + width as u64 - 1;
                if last >> 6 != physical >> 6 {
                    cache.access(last, true);
                }
            }
            return Ok(());
        }
        for byte in 0..width as u64 {
            let address = address.wrapping_add(byte);
            let physical = self.translate(bus, mmu, address, Width::Byte, Access::Store)?;
            bus.write(physical, Width::Byte, (value >> (8 * byte)) & 0xff)
                .map_err(|_| Access::Store.fault(address))?;
        }
        Ok(())
    }

    /// An instruction no decoded operation stands for. Returns the next PC.
    fn execute(
        &mut self,
        bus: &mut impl HartBus,
        mmu: &Mmu,
        inputs: &impl Environment,
        insn: u32,
        next: u64,
    ) -> Result<u64, Trap> {
        let opcode = insn & 0x7f;
        let rd = ((insn >> 7) & 31) as usize;
        let funct = (insn >> 12) & 7;
        let rs1 = ((insn >> 15) & 31) as usize;
        let rs2 = ((insn >> 20) & 31) as usize;
        let top = insn >> 25;
        let a = self.x[rs1];
        let b = self.x[rs2];
        let illegal = Trap::illegal(insn);
        if top != 0 && matches!(opcode, 0x13 | 0x1b | 0x33 | 0x3b) {
            if let Some(value) = crate::riscv::bitmanip::execute(insn, a, b, 64) {
                self.set_register(rd, value);
                return Ok(next);
            }
        }
        let value = match opcode {
            0x33 | 0x3b => {
                let word = opcode == 0x3b;
                let a = if word { a as i32 as u64 } else { a };
                let b = if word { b as i32 as u64 } else { b };
                let value = match (top, funct) {
                    (1, 1) if !word => (((a as i64 as i128) * (b as i64 as i128)) >> 64) as u64,
                    (1, 2) if !word => (((a as i64 as i128) * (b as i128)) >> 64) as u64,
                    (1, 3) if !word => (((a as u128) * (b as u128)) >> 64) as u64,
                    (1, 4) => {
                        if b == 0 {
                            u64::MAX
                        } else {
                            (a as i64).wrapping_div(b as i64) as u64
                        }
                    }
                    (1, 6) => {
                        if b == 0 {
                            a
                        } else {
                            (a as i64).wrapping_rem(b as i64) as u64
                        }
                    }
                    (1, 5 | 7) => {
                        let a = if word { a as u32 as u64 } else { a };
                        let b = if word { b as u32 as u64 } else { b };
                        if funct == 5 {
                            // RISC-V defines division by zero to return all ones.
                            a.checked_div(b).unwrap_or(u64::MAX)
                        } else if b == 0 {
                            a
                        } else {
                            a % b
                        }
                    }
                    _ => return Err(illegal),
                };
                if word {
                    value as i32 as u64
                } else {
                    value
                }
            }
            0x0f if funct == 0 => return Ok(next),
            0x0f if funct == 1 => {
                self.fences += 1;
                self.instruction_epoch = self.instruction_epoch.wrapping_add(1 << 56);
                // On wrap, even entries untouched for 256 fences must miss.
                if self.instruction_epoch == 0 {
                    self.code_tags.fill(u64::MAX);
                }
                self.fetched = FetchPage::NONE;
                return Ok(next);
            }
            0x2f => self.atomic(bus, mmu, insn, a, b)?,
            0x73 => {
                if funct == 0 {
                    match insn {
                        0x00000073 => {
                            return Err(Trap {
                                cause: 8 + self.privilege as u64,
                                value: 0,
                            })
                        }
                        0x00100073 => {
                            return Err(Trap {
                                cause: 3,
                                value: self.pc,
                            })
                        }
                        0x30200073 if self.privilege == Privilege::Machine => {
                            self.return_from_machine_trap();
                            return Ok(self.pc);
                        }
                        0x10200073
                            if self.privilege != Privilege::User
                                && (self.privilege == Privilege::Machine || self.csrs.status & TSR == 0) =>
                        {
                            self.privilege = if self.csrs.status & SPP != 0 {
                                Privilege::Supervisor
                            } else {
                                Privilege::User
                            };
                            let enable = if self.csrs.status & SPIE != 0 { SIE } else { 0 };
                            self.csrs.status = (self.csrs.status & !(SIE | SPIE | SPP | MPRV)) | enable | SPIE;
                            return Ok(self.csrs.epc[0]);
                        }
                        0x10500073
                            if self.privilege != Privilege::User
                                && (self.privilege == Privilege::Machine || self.csrs.status & TW == 0) =>
                        {
                            self.waiting = true;
                            return Ok(next);
                        }
                        _ if insn & 0xfe007fff == 0x12000073
                            && self.privilege != Privilege::User
                            && (self.privilege == Privilege::Machine || self.csrs.status & TVM == 0) =>
                        {
                            mmu.fence();
                            return Ok(next);
                        }
                        _ => return Err(illegal),
                    }
                }
                if funct == 4 {
                    return Err(illegal);
                }
                let address = (insn >> 20) as u16;
                let operand = if funct & 4 != 0 { rs1 as u64 } else { a };
                let old = self
                    .csrs
                    .read(
                        address,
                        self.privilege,
                        self.id,
                        if address == 0xc01 { inputs.time() } else { 0 },
                        if matches!(address, 0x144 | 0x344) {
                            inputs.interrupts()
                        } else {
                            0
                        },
                    )
                    .map_err(|_| illegal)?;
                let write = funct & 3 == 1 || rs1 != 0;
                if write {
                    let baseline = match address {
                        0x344 => self.csrs.software_pending,
                        0x144 => self.csrs.software_pending & self.csrs.ideleg,
                        _ => old,
                    };
                    let value = match funct & 3 {
                        1 => operand,
                        2 => baseline | operand,
                        3 => baseline & !operand,
                        _ => unreachable!(),
                    };
                    self.csrs.write(address, value, self.privilege).map_err(|_| illegal)?;
                }
                old
            }
            _ => return Err(illegal),
        };
        self.set_register(rd, value);
        Ok(next)
    }

    fn atomic(&self, bus: &mut impl HartBus, mmu: &Mmu, insn: u32, address: u64, value: u64) -> Result<u64, Trap> {
        let width = match (insn >> 12) & 7 {
            2 => Width::Word,
            3 => Width::Double,
            _ => return Err(Trap::illegal(insn)),
        };
        let op = insn >> 27;
        if !matches!(op, 0 | 1 | 2 | 3 | 4 | 8 | 12 | 16 | 20 | 24 | 28) || (op == 2 && (insn >> 20) & 31 != 0) {
            return Err(Trap::illegal(insn));
        }
        let access = if op == 2 { Access::Load } else { Access::Store };
        let physical = self.translate(bus, mmu, address, width, access)?;
        if op == 2 {
            let old = bus
                .load_reserved(self.id, physical, width)
                .map_err(|_| access.fault(address))?;
            return Ok(if width == Width::Word { old as i32 as u64 } else { old });
        }
        if op == 3 {
            let success = bus
                .store_conditional(self.id, physical, width, value)
                .map_err(|_| access.fault(address))?;
            return Ok(u64::from(!success));
        }
        let mask = if width == Width::Word {
            u32::MAX as u64
        } else {
            u64::MAX
        };
        let value = value & mask;
        let mut old = bus.read(physical, width).map_err(|_| access.fault(address))?;
        loop {
            let signed_old = if width == Width::Word {
                old as i32 as i64
            } else {
                old as i64
            };
            let signed_value = if width == Width::Word {
                value as i32 as i64
            } else {
                value as i64
            };
            let new = match op {
                0 => old.wrapping_add(value),
                1 => value,
                4 => old ^ value,
                8 => old | value,
                12 => old & value,
                16 => signed_old.min(signed_value) as u64,
                20 => signed_old.max(signed_value) as u64,
                24 => old.min(value),
                28 => old.max(value),
                _ => unreachable!(),
            } & mask;
            let observed = bus
                .compare_exchange(physical, width, old, new)
                .map_err(|_| access.fault(address))?;
            if observed == old {
                return Ok(if width == Width::Word { old as i32 as u64 } else { old });
            }
            old = observed;
        }
    }
}
