use super::operator_memory::OperatorMemory;
use super::vector::Vector;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Fault {
    pub pc: u32,
    pub instruction: u32,
    pub cause: u32,
    pub value: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemoryError;

pub trait Memory {
    /// Direct access to one contiguous, side-effect-free region. Decline a
    /// crossing so individual elements retain their fault and restart index.
    fn read_span(&mut self, _address: u64, _bytes: usize) -> Option<&[u8]> {
        None
    }
    fn write_span(&mut self, _address: u64, _bytes: usize) -> Option<&mut [u8]> {
        None
    }

    fn read(&mut self, address: u64, bytes: usize) -> Result<u64, MemoryError>;
    fn write(&mut self, address: u64, bytes: usize, value: u64) -> Result<(), MemoryError>;
    fn ball_command(&mut self, funct7: u32, rs1: u64, rs2: u64, elapsed: u64) -> Result<(u64, u64), MemoryError>;
}

struct InstructionProfile {
    path: std::path::PathBuf,
    counts: std::collections::BTreeMap<(u32, u32, u32), (u64, u64)>,
}

#[derive(Clone, Copy)]
enum InstructionKind {
    Scalar,
    TimedScalar,
    Float,
    TimedFloat,
    FusedMultiplyAdd32,
    FusedMultiplyAdd64,
    Multiply64,
    Vector,
    VectorMemory,
}

impl InstructionKind {
    fn decode(instruction: u32) -> Self {
        let funct3 = (instruction >> 12) & 7;
        match instruction & 127 {
            0x43 if (instruction >> 25) & 3 == 0 && matches!(funct3, 0 | 7) => Self::FusedMultiplyAdd32,
            0x43 if (instruction >> 25) & 3 == 1 && matches!(funct3, 0 | 7) => Self::FusedMultiplyAdd64,
            0x53 if instruction >> 25 == 9 && matches!(funct3, 0 | 7) => Self::Multiply64,
            0x57 => Self::Vector,
            0x07 | 0x27 if matches!(funct3, 0 | 5 | 6 | 7) => Self::VectorMemory,
            0x03 | 0x07 | 0x23 | 0x27 => Self::TimedScalar,
            0x33 | 0x3b if instruction >> 25 == 1 && funct3 >= 4 => Self::TimedScalar,
            0x53 if matches!((instruction >> 25) & !3, 12 | 0x2c) => Self::TimedFloat,
            0x43 | 0x47 | 0x4b | 0x4f | 0x53 => Self::Float,
            _ => Self::Scalar,
        }
    }
}

struct InstructionBuffer {
    words: Vec<[u8; 4]>,
    kinds: Vec<InstructionKind>,
}

pub struct Engine {
    pub x: [u64; 32],
    pub f: [u64; 32],
    pub fcsr: u8,
    pub vector: Vector,
    programs: [InstructionBuffer; 2],
    pub loaded: [usize; 2],
    pub constants: [std::sync::Arc<[u8]>; 2],
    pub pc: u32,
    pub entry: u32,
    pub instruction: u32,
    pub cycles: u64,
    /// The cycle the VRF writes of the last commit end (arch: Operands writes behind the next instruction).
    pub vrf_ready: u64,
    /// First cycle after the register file has been cleared for an operator launch.
    pub(super) vrf_clear_end: u64,
    pub lanes: usize,
    pub base_integer: bool,
    pub fp64: bool,
    pub memory_ports: usize,
    pub bank_bytes: usize,
    /// VRF word addresses in replacement order; usize::MAX denotes an unused slot.
    pub operand_cache: Vec<usize>,
    pub operand_cache_next: usize,
    pub(super) permute_words: Vec<u64>,
    pub(super) operand_misses: Vec<Vec<usize>>,
    pub(super) group_counts: Vec<(u64, usize)>,
    /// The states of the operand cache the timing memo has met, by id, and the id of each (timing.rs).
    pub(super) operand_states: Vec<super::timing::SavedOperands>,
    pub(super) operand_state_ids:
        std::collections::HashMap<u64, u32, std::hash::BuildHasherDefault<super::timing::KeyHasher>>,
    pub(super) operand_hash: u64,
    pub(super) operand_membership: Vec<usize>,
    pub(super) oldest_factor: u64,
    /// The id of the cache's state, where known; `operand_cache` holds that state unless it is stale.
    pub operand_state: Option<u32>,
    pub operand_stale: bool,
    /// Cycles of vector instructions already timed with the same inputs (timing.rs).
    pub(super) recent_timing: Box<[Option<(super::timing::TimingKey, super::timing::TimingResult)>]>,
    pub timing_memo: std::collections::HashMap<
        super::timing::TimingKey,
        super::timing::TimingResult,
        std::hash::BuildHasherDefault<super::timing::KeyHasher>,
    >,
    profile: Option<InstructionProfile>,
}

impl Engine {
    pub fn new(
        config: &crate::configs::GpDomainConfig,
        bank_bytes: usize,
        profile_path: Option<std::path::PathBuf>,
    ) -> Self {
        let vlen_bits = config.v_len as usize;
        let elen_bits = config.e_len as usize;
        let instruction_bytes = config.i_buf_words as usize * 4;
        assert!(vlen_bits >= 128 && vlen_bits.is_power_of_two());
        assert!(matches!(elen_bits, 32 | 64));
        assert!(instruction_bytes > 0 && instruction_bytes.is_multiple_of(4));
        let operand_banks = (config.lane_number as usize).min(vlen_bits / elen_bits);
        Self {
            x: [0; 32],
            f: [0; 32],
            fcsr: 0,
            vector: Vector::new(vlen_bits, elen_bits),
            programs: std::array::from_fn(|_| InstructionBuffer {
                words: vec![[0; 4]; instruction_bytes / 4],
                kinds: vec![InstructionKind::Scalar; instruction_bytes / 4],
            }),
            loaded: [0; 2],
            constants: Default::default(),
            pc: 0,
            entry: 0,
            instruction: 0,
            cycles: 0,
            vrf_ready: 0,
            vrf_clear_end: (vlen_bits / elen_bits * 32 / operand_banks + 1) as u64,
            lanes: config.lane_number as usize,
            base_integer: config.base_integer,
            fp64: config.fp64.expect("explicit GP FP64 policy"),
            memory_ports: config.memory_ports as usize,
            bank_bytes,
            operand_cache: vec![usize::MAX; 4 * operand_banks],
            recent_timing: vec![None; 512].into_boxed_slice(),
            timing_memo: Default::default(),
            operand_cache_next: 0,
            permute_words: vec![0; (8 * vlen_bits / elen_bits).div_ceil(64)],
            operand_misses: vec![Vec::new(); operand_banks],
            group_counts: Vec::new(),
            operand_states: Vec::new(),
            operand_hash: 0,
            operand_membership: vec![0; (vlen_bits / elen_bits * 32).div_ceil(usize::BITS as usize)],
            oldest_factor: super::timing::FIFO_BASE.wrapping_pow((4 * operand_banks) as u32),
            operand_state_ids: Default::default(),
            operand_state: None,
            operand_stale: false,
            profile: profile_path.map(|path| InstructionProfile {
                path,
                counts: std::collections::BTreeMap::new(),
            }),
        }
    }

    pub fn write_profile(&self) {
        use std::fmt::Write;
        if let Some(profile) = &self.profile {
            let mut csv = String::from("entry,pc,instruction,retired_instructions,modeled_cycles\n");
            for ((entry, pc, word), (count, cycles)) in &profile.counts {
                writeln!(csv, "0x{entry:x},0x{pc:x},0x{word:08x},{count},{cycles}").unwrap();
            }
            std::fs::write(&profile.path, csv).expect("Cannot write GP instruction profile");
        }
    }

    pub fn load_program(&mut self, buffer: usize, bytes: &[u8]) {
        assert!(bytes.len().is_multiple_of(4));
        let words = bytes.as_chunks::<4>().0;
        let program = &mut self.programs[buffer];
        let stored = &mut program.words[..words.len()];
        if stored != words {
            stored.copy_from_slice(words);
            for (kind, word) in program.kinds.iter_mut().zip(words) {
                *kind = InstructionKind::decode(u32::from_le_bytes(*word));
            }
        }
        self.loaded[buffer] = bytes.len();
    }

    pub fn release_program(&mut self, buffer: usize) {
        self.loaded[buffer] = 0;
        self.constants[buffer] = Default::default();
    }

    pub fn load_constants(&mut self, buffer: usize, bytes: &[u8]) {
        assert!(bytes.len() <= 4096);
        self.constants[buffer] = bytes.into();
    }

    pub fn fault(&self, cause: u32, value: u64) -> Fault {
        Fault {
            pc: self.pc,
            instruction: self.instruction,
            cause,
            value,
        }
    }

    pub fn code_address(&self, address: u64) -> Result<u32, Fault> {
        let pc = u32::try_from(address).map_err(|_| self.fault(1, address))?;
        if pc & 3 != 0 {
            return Err(self.fault(0, address));
        }
        Ok(pc)
    }

    pub fn illegal(&self) -> Fault {
        self.fault(2, self.instruction.into())
    }

    pub fn read(&self, memory: &mut impl Memory, address: u64, bytes: usize) -> Result<u64, Fault> {
        memory.read(address, bytes).map_err(|_| self.fault(5, address))
    }

    pub fn write(&self, memory: &mut impl Memory, address: u64, bytes: usize, value: u64) -> Result<(), Fault> {
        memory.write(address, bytes, value).map_err(|_| self.fault(7, address))
    }

    pub fn run(
        &mut self,
        instruction_buffer: usize,
        entry: u32,
        end: u32,
        args: [u64; 8],
        stack_top: u64,
        memory: &mut impl Memory,
    ) -> Result<(), Fault> {
        self.pc = entry;
        self.entry = entry;
        self.instruction = 0;
        if entry & 3 != 0 || end & 3 != 0 || entry >= end || end as usize > self.loaded[instruction_buffer] {
            return Err(self.fault(1, entry.into()));
        }
        self.x.fill(0);
        self.f.fill(0);
        self.fcsr = 0;
        self.cycles = 1;
        self.vrf_ready = 0;
        self.operand_cache.fill(usize::MAX);
        self.operand_hash = 0;
        self.operand_membership.fill(0);
        self.operand_cache_next = 0;
        self.operand_state = None;
        self.operand_stale = false;
        self.vector.vl = 0;
        self.vector.vtype = 1 << 31;
        self.vector.vstart = 0;
        self.vector.registers.fill(0);
        self.x[1] = end.into();
        self.x[2] = stack_top;
        self.x[10..18].copy_from_slice(&args);
        let constants = self.constants[instruction_buffer].clone();
        let mut memory = OperatorMemory::new(memory, &constants);
        while self.pc != end {
            if self.pc & 3 != 0 {
                return Err(self.fault(0, self.pc.into()));
            }
            let offset = self.pc as usize;
            if offset >= self.loaded[instruction_buffer] {
                return Err(self.fault(1, self.pc.into()));
            }
            let pc = self.pc;
            let before = self.cycles;
            let program = &self.programs[instruction_buffer];
            let instruction = u32::from_le_bytes(program.words[offset / 4]);
            let kind = program.kinds[offset / 4];
            self.instruction = instruction;
            // Register the instruction response before execution, as in the GP RTL.
            self.cycles += 1;
            self.cycles += match kind {
                InstructionKind::Scalar
                | InstructionKind::Float
                | InstructionKind::FusedMultiplyAdd32
                | InstructionKind::FusedMultiplyAdd64
                | InstructionKind::Multiply64 => 1,
                _ => self.instruction_cycles(),
            };
            match kind {
                InstructionKind::Scalar | InstructionKind::TimedScalar => self.scalar_execute(&mut memory)?,
                InstructionKind::FusedMultiplyAdd32
                | InstructionKind::FusedMultiplyAdd64
                | InstructionKind::Multiply64 => {
                    if let Some(value) = self.normal_product(kind) {
                        self.f[((instruction >> 7) & 31) as usize] = value;
                    } else {
                        self.scalar_float()?;
                    }
                    self.pc = pc.wrapping_add(4);
                }
                InstructionKind::Float | InstructionKind::TimedFloat => {
                    self.scalar_float()?;
                    self.pc = pc.wrapping_add(4);
                }
                InstructionKind::Vector => {
                    self.vector_execute()?;
                    self.pc = pc.wrapping_add(4);
                }
                InstructionKind::VectorMemory => {
                    self.vector_memory(&mut memory)?;
                    self.pc = pc.wrapping_add(4);
                }
            }
            if let Some(profile) = &mut self.profile {
                let counter = profile.counts.entry((entry, pc, instruction)).or_default();
                counter.0 += 1;
                counter.1 += self.cycles - before;
            }
            self.x[0] = 0;
        }
        Ok(())
    }

    /// With round-to-nearest-even and NX already set, a rounded product strictly
    /// inside the normal range cannot add another architectural exception.
    #[inline]
    fn normal_product(&self, kind: InstructionKind) -> Option<u64> {
        let insn = self.instruction;
        if self.fcsr & 1 == 0 || ((insn >> 12) & 7 == 7 && self.fcsr >> 5 != 0) {
            return None;
        }
        let a = self.f[((insn >> 15) & 31) as usize];
        let b = self.f[((insn >> 20) & 31) as usize];
        match kind {
            InstructionKind::FusedMultiplyAdd32 => {
                let c = self.f[(insn >> 27) as usize];
                // All three single-precision operands must be NaN-boxed.
                if (a & b & c) >> 32 != u64::from(u32::MAX) {
                    return None;
                }
                super::float::normal_result(a, b, c, 0x43).map(|bits| 0xffff_ffff_0000_0000 | bits)
            }
            InstructionKind::FusedMultiplyAdd64 | InstructionKind::Multiply64 => {
                if !self.fp64 || self.vector.elen < 64 {
                    return None;
                }
                let a = f64::from_bits(a);
                let b = f64::from_bits(b);
                let value = if matches!(kind, InstructionKind::Multiply64) {
                    a * b
                } else {
                    a.mul_add(b, f64::from_bits(self.f[(insn >> 27) as usize]))
                };
                let bits = value.to_bits();
                let magnitude = bits & 0x7fff_ffff_ffff_ffff;
                (0x0010_0000_0000_0001..0x7fef_ffff_ffff_ffff)
                    .contains(&magnitude)
                    .then_some(bits)
            }
            _ => unreachable!(),
        }
    }
}
