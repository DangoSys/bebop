use generic::timing::{CacheTiming, CpuTiming};

#[derive(Clone, Copy)]
enum Resource {
    Pipeline,
    Data(i16),
    MulDiv,
    FloatDivide,
    InvalidateFetch,
}

/// What the pipeline needs of an instruction, worked out once from its 4-byte form.
#[derive(Clone, Copy)]
struct Shape {
    insn: u32,
    /// x0 is always ready, x1..x31 and f0..f31 have scoreboard slots 1..63.
    sources: [u8; 3],
    dest: u8,
    resource: Resource,
    /// The cycles from its retirement to its result.
    latency: u8,
    short: bool,
}

impl Shape {
    #[inline(never)]
    fn new(raw: u32) -> Self {
        let opcode = raw & 127;
        let funct3 = (raw >> 12) & 7;
        let funct7 = raw >> 25;
        let rd = ((raw >> 7) & 31) as u8;
        let rs1 = ((raw >> 15) & 31) as u8;
        let rs2 = ((raw >> 20) & 31) as u8;
        let rs3 = (raw >> 27) as u8;
        // Floating-point operations whose rs1 is an integer register, and whose rd is one.
        let integer_source = opcode == 0x53 && matches!(funct7, 0x68 | 0x69 | 0x78 | 0x79);
        let integer_result = opcode == 0x53 && matches!(funct7, 0x50 | 0x51 | 0x60 | 0x61 | 0x70 | 0x71);
        let floating = matches!(opcode, 0x53 | 0x43 | 0x47 | 0x4b | 0x4f);
        let reads_rs1 =
            !matches!(opcode, 0x37 | 0x17 | 0x6f) && !(opcode == 0x73 && funct3 >= 4) && (!floating || integer_source);
        let reads_rs2 = matches!(opcode, 0x23 | 0x2f | 0x33 | 0x3b | 0x63 | 0x0b | 0x7b);
        let float_sources = floating && !integer_source;
        let divide_f = opcode == 0x53 && matches!(funct7 >> 2, 0x03 | 0x0b);
        let muldiv = matches!(opcode, 0x33 | 0x3b) && funct7 == 1;
        let (dest, latency) = if floating && !integer_result || opcode == 0x07 {
            let latency = if opcode == 0x07 {
                2
            } else if divide_f {
                58
            } else if opcode != 0x53 || funct7 >> 2 <= 0x02 {
                8
            } else {
                4
            };
            (32 + rd, latency)
        } else {
            let latency = if muldiv {
                match (funct3 < 4, opcode == 0x3b) {
                    (true, false) => 66,
                    (true, true) => 34,
                    (false, false) => 67,
                    (false, true) => 35,
                }
            } else if integer_result {
                4
            } else if opcode == 0x03 {
                if funct3 & 3 < 2 {
                    3
                } else {
                    2
                }
            } else {
                1
            };
            if rd != 0 && !matches!(opcode, 0x23 | 0x27 | 0x63) {
                (rd, latency)
            } else {
                (0, latency)
            }
        };
        let invalidates = opcode == 0x0f && funct3 == 1 || opcode == 0x73 && funct7 == 9;
        Self {
            insn: raw,
            sources: [
                if float_sources {
                    32 + rs1
                } else if reads_rs1 {
                    rs1
                } else {
                    0
                },
                if float_sources || opcode == 0x27 {
                    32 + rs2
                } else if reads_rs2 {
                    rs2
                } else {
                    0
                },
                if matches!(opcode, 0x43 | 0x47 | 0x4b | 0x4f) {
                    32 + rs3
                } else {
                    0
                },
            ],
            dest,
            resource: match opcode {
                0x03 | 0x07 => Resource::Data(((raw as i32) >> 20) as i16),
                0x23 | 0x27 => Resource::Data(((((raw as i32) >> 25) << 5) | ((raw >> 7) & 31) as i32) as i16),
                0x2f => Resource::Data(0),
                _ if muldiv => Resource::MulDiv,
                _ if divide_f => Resource::FloatDivide,
                _ if invalidates => Resource::InvalidateFetch,
                _ => Resource::Pipeline,
            },
            latency,
            short: latency == 1 && !invalidates && !matches!(opcode, 0x03 | 0x07 | 0x23 | 0x27 | 0x2f),
        }
    }
}

/// Rocket's in-order pipeline: an instruction retires a cycle after the previous one unless it
/// waits on a redirect, an operand, a busy unit or its caches.
pub struct Rocket<C: CacheTiming> {
    next_pc: u64,
    /// The line of the last fetch: it is in the instruction cache, a fetch from it asks nothing.
    line: u64,
    /// The cycle the last instruction retired, the cycle each integer register's value can be
    /// used by a retiring instruction (each floating-point one's, with one that is always ready),
    /// and the cycle the multiplier/divider is free.
    clock: u64,
    ready: [u64; 64],
    /// Upper bound on outstanding register hazards.
    latest_ready: u64,
    muldiv_free: u64,
    divide_f_free: u64,
    /// The shapes of the instructions seen, by their fetch address.
    shapes: Box<[Shape]>,
    icache: C,
    dcache: C,
}

impl<C: CacheTiming> Rocket<C> {
    #[inline]
    fn retire_at(&mut self, pc: u64, compressed: bool, cycle: u64) -> u64 {
        let elapsed = cycle - self.clock;
        self.clock = cycle;
        self.next_pc = pc.wrapping_add(if compressed { 2 } else { 4 });
        elapsed
    }

    pub fn new(icache: C, dcache: C) -> Self {
        Self {
            next_pc: 0,
            line: u64::MAX,
            clock: 0,
            ready: [0; 64],
            latest_ready: 0,
            muldiv_free: 0,
            divide_f_free: 0,
            shapes: vec![Shape::new(0); 1 << 16].into_boxed_slice(),
            icache,
            dcache,
        }
    }
}

impl<C: CacheTiming> CpuTiming for Rocket<C> {
    // All three operations issue on the integer pipeline. With a warm line and
    // no older result outstanding, the only extra cycles are the redirect to the read.
    fn register_poll_period(&self, pc: u64, fallthrough: u64) -> Option<u64> {
        (self.next_pc == fallthrough && self.line == pc >> 6 && self.latest_ready <= self.clock)
            .then_some(6 + u64::from(pc & 3 == 2))
    }
    fn advance_register_polls(&mut self, cycles: u64) {
        self.clock += cycles;
    }

    /// Rocket with its L1 I$ and D$: an instruction retires a cycle after the previous one, a
    /// redirect costs 3 more (one more when its target is a 4-byte instruction in the upper
    /// halfword), and an I$ miss refills its line. A load's value is usable 2 cycles after it
    /// retires (3 for a byte or halfword); a multiply or divide occupies the unit and its result
    /// comes 34 to 67 cycles after it retires. A D$ hit costs nothing more and a miss refills its
    /// line (by virtual address). An FMA-class result is usable 8 cycles after it retires, a
    /// floating-point divide or square root occupies its unit for 58, other FP results 4.
    /// `operand` is the register rs1 names, before the instruction.
    #[inline(always)]
    fn instruction(&mut self, pc: u64, instruction: u32, raw: u32, operand: u64) -> u64 {
        let compressed = instruction & 3 != 3;
        let mut start = self.clock + 1;
        if pc != self.next_pc {
            start += 3 + u64::from(!compressed && pc & 3 == 2);
        }
        if pc >> 6 != self.line {
            start += self.icache.access(pc);
            self.line = pc >> 6;
        }
        // Integer loads and stores carry both their operand registers and their data-cache
        // address in the instruction. Avoid a second PC-indexed lookup for this common path.
        let opcode = raw & 127;
        if matches!(opcode, 0x03 | 0x23) {
            let store = opcode == 0x23;
            if self.latest_ready > start {
                start = start.max(self.ready[((raw >> 15) & 31) as usize]);
                if store {
                    start = start.max(self.ready[((raw >> 20) & 31) as usize]);
                }
            }
            let offset = if store {
                ((raw as i32 >> 25) << 5) | ((raw >> 7) & 31) as i32
            } else {
                raw as i32 >> 20
            };
            start += self.dcache.access(operand.wrapping_add_signed(i64::from(offset)));
            let dest = ((raw >> 7) & 31) as usize;
            if !store && dest != 0 {
                let latency = if (raw >> 12) & 3 < 2 { 3 } else { 2 };
                let ready = start + latency;
                self.ready[dest] = ready;
                self.latest_ready = self.latest_ready.max(ready);
            }
            return self.retire_at(pc, compressed, start);
        }
        let index = (pc as usize >> 1) & (self.shapes.len() - 1);
        let slot = &mut self.shapes[index];
        if slot.insn != raw {
            *slot = Shape::new(raw);
        }
        let shape = slot;
        if shape.short {
            // A single-cycle integer result is ready for the following instruction.
            // Only an older outstanding producer can delay the current one.
            if self.latest_ready > start {
                start = start
                    .max(self.ready[usize::from(shape.sources[0] & 63)])
                    .max(self.ready[usize::from(shape.sources[1] & 63)]);
                if shape.dest != 0 {
                    self.ready[usize::from(shape.dest & 63)] = 0;
                }
            }
            return self.retire_at(pc, compressed, start);
        }
        let outstanding = self.latest_ready > start;
        if outstanding {
            start = start
                .max(self.ready[usize::from(shape.sources[0] & 63)])
                .max(self.ready[usize::from(shape.sources[1] & 63)])
                .max(self.ready[usize::from(shape.sources[2] & 63)]);
        }
        match shape.resource {
            Resource::Pipeline => (),
            Resource::Data(offset) => start += self.dcache.access(operand.wrapping_add_signed(i64::from(offset))),
            Resource::MulDiv => {
                start = start.max(self.muldiv_free);
                self.muldiv_free = start + u64::from(shape.latency);
            }
            Resource::FloatDivide => {
                start = start.max(self.divide_f_free);
                self.divide_f_free = start + u64::from(shape.latency);
            }
            Resource::InvalidateFetch => {
                self.icache.invalidate();
                self.line = u64::MAX;
            }
        }
        if shape.dest != 0 {
            let dest = usize::from(shape.dest & 63);
            if shape.latency > 1 {
                let ready = start + u64::from(shape.latency);
                self.ready[dest] = ready;
                self.latest_ready = self.latest_ready.max(ready);
            } else if outstanding {
                // An ordinary single-cycle result also supersedes an older long-latency write.
                self.ready[dest] = 0;
            }
        }
        self.retire_at(pc, compressed, start)
    }
}
