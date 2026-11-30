use super::operator_memory::{CONSTANT_BASE, STACK_BASE, STACK_END};
use super::Engine;

/// The inputs of the cycles of a vector instruction whose cost depends on no element value (Engine::timing_key).
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct TimingKey {
    instruction: u32,
    vl: usize,
    vstart: usize,
    vtype: u32,
    lanes: LaneTimingKey,
    address: Option<(u64, u64, bool, bool)>,
    waiting: u64,
    vrf_delta: u64,
    operands: u32,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum LaneTimingKey {
    MaskWord(u64),
    MaskBytes(Box<[u8]>),
    #[cfg(all(target_arch = "x86_64", target_feature = "avx512f"))]
    DivisionBatches(u64),
}

/// The hasher of the timing memo. Its keys are simulator state, not outside input, so a rotate
/// and a multiply per word spread them enough; SipHash was a tenth of a model's host time.
#[derive(Default)]
pub struct KeyHasher(u64);

impl std::hash::Hasher for KeyHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.write_u64(u64::from_le_bytes(word));
        }
    }

    fn write_u8(&mut self, value: u8) {
        self.write_u64(value.into());
    }

    fn write_u32(&mut self, value: u32) {
        self.write_u64(value.into());
    }

    fn write_u64(&mut self, value: u64) {
        self.0 = (self.0.rotate_left(5) ^ value).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    fn write_usize(&mut self, value: usize) {
        self.write_u64(value as u64);
    }
}

/// Its cycles and what it leaves: the VRF write end after the current cycle and the state of the operand cache.
#[derive(Clone, Copy)]
pub struct TimingResult {
    cycles: u64,
    vrf_delta: Option<u64>,
    operands: u32,
}

fn floating_latency(a: u64, b: u64, bits: usize, sqrt: bool) -> u64 {
    let a = a & (u64::MAX >> (64 - bits));
    let b = b & (u64::MAX >> (64 - bits));
    let (fraction_bits, exponent_bits, bias) = if bits == 32 { (23, 8, 127) } else { (52, 11, 1023) };
    let exponent_mask = (1u64 << exponent_bits) - 1;
    let fraction_mask = (1u64 << fraction_bits) - 1;
    let exponent = |value: u64| (value >> fraction_bits) & exponent_mask;
    let zero = |value: u64| exponent(value) == 0 && value & fraction_mask == 0;
    let special = |value: u64| exponent(value) == exponent_mask || zero(value);
    if special(a) || (sqrt && a >> (bits - 1) != 0) || (!sqrt && special(b)) {
        return 1;
    }
    if sqrt {
        let power = if exponent(a) == 0 {
            1 - bias - ((a & fraction_mask).leading_zeros() as i32 - (63 - fraction_bits as i32))
        } else {
            exponent(a) as i32 - bias
        };
        return (fraction_bits + 1 + usize::from(power & 1 == 0)) as u64;
    }
    let significand = |value: u64| {
        let fraction = value & fraction_mask;
        if exponent(value) != 0 {
            fraction | (1u64 << fraction_bits)
        } else {
            fraction << (fraction.leading_zeros() - (63 - fraction_bits as u32))
        }
    };
    (fraction_bits + 3) as u64 - u64::from(significand(a) >= significand(b))
}

/// Two bits per batch encode the maximum FP32 divide latency (1, 25 or 26 cycles).
/// A normal lane requiring 26 cycles determines the maximum even in a mixed batch.
#[cfg(all(target_arch = "x86_64", target_feature = "avx512f"))]
fn division_batches(numerators: &[u8], denominators: &[u8], lanes: usize) -> Option<u64> {
    use std::arch::x86_64::*;
    let mut signature = 0;
    for (batch, (xs, ys)) in numerators
        .chunks(lanes * 4)
        .zip(denominators.chunks(lanes * 4))
        .enumerate()
    {
        let mut class = 0;
        let mut has_subnormal = false;
        for (x, y) in xs.as_chunks::<64>().0.iter().zip(ys.as_chunks::<64>().0) {
            // SAFETY: each input holds 16 complete FP32 encodings. All operations below are integer operations.
            unsafe {
                let magnitude = _mm512_set1_epi32(i32::MAX);
                let a = _mm512_and_si512(_mm512_loadu_si512(x.as_ptr().cast()), magnitude);
                let b = _mm512_and_si512(_mm512_loadu_si512(y.as_ptr().cast()), magnitude);
                let infinity = _mm512_set1_epi32(0x7f800000);
                let zero = _mm512_setzero_si512();
                let finite_nonzero = _mm512_cmplt_epi32_mask(a, infinity)
                    & _mm512_cmplt_epi32_mask(b, infinity)
                    & _mm512_cmpgt_epi32_mask(a, zero)
                    & _mm512_cmpgt_epi32_mask(b, zero);
                let smallest_normal = _mm512_set1_epi32(0x00800000);
                let subnormal = finite_nonzero
                    & (_mm512_cmplt_epi32_mask(a, smallest_normal) | _mm512_cmplt_epi32_mask(b, smallest_normal));
                has_subnormal |= subnormal != 0;
                let normal = finite_nonzero & !subnormal;
                let fraction = _mm512_set1_epi32(0x007fffff);
                if normal & _mm512_cmplt_epi32_mask(_mm512_and_si512(a, fraction), _mm512_and_si512(b, fraction)) != 0 {
                    class = 2;
                    break;
                }
                if normal != 0 {
                    class = 1;
                }
            }
        }
        if has_subnormal && class != 2 {
            return None;
        }
        signature |= class << (2 * batch);
    }
    Some(signature)
}

fn local(address: u64) -> bool {
    (CONSTANT_BASE..STACK_END).contains(&address)
}

pub(super) const FIFO_BASE: u64 = 0x9e37_79b1_85eb_ca87;

pub(super) struct SavedOperands {
    /// FIFO entries in eviction order, followed by their membership bits.
    storage: Box<[usize]>,
    hash: u64,
    previous_with_same_hash: Option<u32>,
}

impl Engine {
    fn operand_read_cycles(&mut self) -> u64 {
        let misses = &self.operand_misses;
        let rounds = misses.iter().map(Vec::len).max().unwrap();
        for round in 0..rounds {
            for requests in misses {
                if let Some(&address) = requests.get(round) {
                    // The oldest word leaves the fixed-width polynomial as the new word enters.
                    // Encoding a word as word + 1 makes empty FIFO entries contribute zero.
                    let evicted = self.operand_cache[self.operand_cache_next];
                    self.operand_hash = self
                        .operand_hash
                        .wrapping_mul(FIFO_BASE)
                        .wrapping_add(address.wrapping_add(1) as u64)
                        .wrapping_sub((evicted.wrapping_add(1) as u64).wrapping_mul(self.oldest_factor));
                    let bits = usize::BITS as usize;
                    if evicted != usize::MAX {
                        self.operand_membership[evicted / bits] &= !(1 << (evicted % bits));
                    }
                    let index = address / bits;
                    if index >= self.operand_membership.len() {
                        self.operand_membership.resize(index + 1, 0);
                    }
                    self.operand_membership[index] |= 1 << (address % bits);
                    self.operand_cache[self.operand_cache_next] = address;
                    self.operand_cache_next = (self.operand_cache_next + 1) % self.operand_cache.len();
                }
            }
        }
        // Banks take a request a cycle (arch: Operands, VRF): the busiest bank's accesses, then the last response,
        // answered the cycle it comes.
        rounds as u64 + 2
    }

    /// Event costs of the GP execution IP, including VRF clearing, operand
    /// collection, memory arbitration and masked word commits. One-cycle scalar
    /// dispatch, VRF reads and two-cycle commits writing behind the next instruction are calibrated from
    /// the Goban RTL instruction/state waveform, not emulator wall time.
    pub fn instruction_cycles(&mut self) -> u64 {
        let insn = self.instruction;
        let opcode = insn & 127;
        let kind = (insn >> 12) & 7;
        let rs1 = ((insn >> 15) & 31) as usize;
        let rs2 = ((insn >> 20) & 31) as usize;
        let vector_memory = matches!(opcode, 7 | 39) && matches!(kind, 0 | 5 | 6 | 7);
        if opcode != 0x57 && !vector_memory {
            if matches!(opcode, 3 | 7 | 35 | 39) {
                let store = matches!(opcode, 35 | 39);
                let immediate = if store {
                    (((insn >> 25) << 5 | ((insn >> 7) & 31)) as i32) << 20 >> 20
                } else {
                    (insn as i32) >> 20
                };
                let address = self.x[rs1].wrapping_add(immediate as i64 as u64);
                let bytes = 1usize << (kind & 3);
                let row_bytes = if local(address) { 8 } else { 16 };
                let crossing = address as usize % row_bytes + bytes > row_bytes;
                return 1
                    + if local(address) {
                        if store {
                            2
                        } else {
                            3
                        }
                    } else {
                        6
                    }
                    + u64::from(crossing);
            }
            if opcode == 0x53 {
                let operation = (insn >> 25) & !3;
                if operation == 12 || operation == 0x2c {
                    let bits = if insn & (1 << 25) == 0 { 32 } else { 64 };
                    return 1 + floating_latency(self.f[rs1], self.f[rs2], bits, operation == 0x2c);
                }
            }
            if matches!(opcode, 0x33 | 0x3b) && insn >> 25 == 1 && kind >= 4 {
                return 3 + if self.x[rs2] == 0 {
                    0
                } else if opcode == 0x3b {
                    32
                } else {
                    64
                };
            }
            return 1;
        }
        // A vector configuration instruction waits for reset and has four cycles of its own.
        // It does not read operands or reserve a register-file write.
        if opcode == 0x57 && kind == 7 {
            return self.vrf_clear_end.saturating_sub(self.cycles + 1) + 4;
        }
        match self.timing_key() {
            Some(key) => {
                // Loops often return to a PC with the same full timing key. Keep its
                // most recent compact entry next to the shared table of timing results.
                let slot = (self.pc as usize >> 2) & (self.recent_timing.len() - 1);
                let recent = &mut self.recent_timing[slot];
                let cached = match recent.as_ref() {
                    Some((previous, result)) if previous == &key => Some(*result),
                    _ => self.timing_memo.get(&key).copied().inspect(|result| {
                        if !matches!(key.lanes, LaneTimingKey::MaskBytes(_)) {
                            *recent = Some((key.clone(), *result));
                        }
                    }),
                };
                if let Some(result) = cached {
                    if let Some(delta) = result.vrf_delta {
                        self.vrf_ready = self.cycles + delta;
                    }
                    // The cache itself follows only when an instruction is timed in full.
                    if self.operand_state != Some(result.operands) {
                        self.operand_state = Some(result.operands);
                        self.operand_stale = true;
                    }
                    return result.cycles;
                }
                self.load_operand_cache();
                let vrf_ready = self.vrf_ready;
                let cycles = self.vector_cycles();
                self.operand_state = None;
                let result = TimingResult {
                    cycles,
                    vrf_delta: (self.vrf_ready != vrf_ready).then(|| self.vrf_ready - self.cycles),
                    operands: self.operand_state(),
                };
                self.timing_memo.insert(key, result);
                cycles
            }
            None => {
                self.load_operand_cache();
                self.operand_state = None;
                self.vector_cycles()
            }
        }
    }

    /// The id of the operand cache's state: its entries from the oldest to the newest, which decide its future hits
    /// and evictions. A memo key holds the id, not the entries, so a memoized instruction costs no pass over them.
    fn operand_state(&mut self) -> u32 {
        if let Some(id) = self.operand_state {
            return id;
        }
        let (newest, oldest) = self.operand_cache.split_at(self.operand_cache_next);
        let head = self.operand_state_ids.get(&self.operand_hash).copied();
        let mut candidate = head;
        while let Some(id) = candidate {
            let state = &self.operand_states[id as usize];
            let words = &state.storage[..self.operand_cache.len()];
            if words[..oldest.len()] == *oldest && words[oldest.len()..] == *newest {
                self.operand_state = Some(id);
                return id;
            }
            candidate = state.previous_with_same_hash;
        }
        let id = self.operand_states.len() as u32;
        self.operand_states.push(SavedOperands {
            storage: oldest
                .iter()
                .chain(newest)
                .chain(&self.operand_membership)
                .copied()
                .collect(),
            hash: self.operand_hash,
            previous_with_same_hash: head,
        });
        self.operand_state_ids.insert(self.operand_hash, id);
        self.operand_state = Some(id);
        id
    }

    /// Brings the operand cache to the state memoized instructions left it in.
    fn load_operand_cache(&mut self) {
        if self.operand_stale {
            let id = self.operand_state.expect("a stale operand cache has a known state");
            let state = &self.operand_states[id as usize];
            let (words, membership) = state.storage.split_at(self.operand_cache.len());
            self.operand_cache.copy_from_slice(words);
            self.operand_membership.resize(membership.len(), 0);
            self.operand_membership.copy_from_slice(membership);
            self.operand_hash = state.hash;
            self.operand_cache_next = 0;
            self.operand_stale = false;
        }
    }

    /// Everything the cycles of a vector instruction depend on, for those whose cost does not depend on the
    /// element values or per-element addresses: the instruction, the vector state, the mask, the class of the base
    /// address, the cycles still to wait, and the operand cache. Indexed stores can also reuse
    /// a result after verifying the bank occupancy of every batch. FP32 division
    /// includes the latency class of each active batch in the key.
    fn timing_key(&mut self) -> Option<TimingKey> {
        let insn = self.instruction;
        let opcode = insn & 127;
        let kind = (insn >> 12) & 7;
        let rs1 = ((insn >> 15) & 31) as usize;
        let op = insn >> 26;
        let vector_memory = matches!(opcode, 7 | 39) && matches!(kind, 0 | 5 | 6 | 7);
        let fp = opcode == 0x57 && matches!(kind, 1 | 5);
        let integer = opcode == 0x57 && matches!(kind, 0 | 2 | 3 | 4 | 6);
        let multiply = matches!(kind, 2 | 6);
        let permute =
            integer && !multiply && (op == 12 || matches!(op, 14 | 15)) || integer && multiply && matches!(op, 14 | 15);
        let floating = fp && (matches!(op, 32 | 33) || op == 19 && rs1 == 0);
        let mode = (insn >> 26) & 3;
        if permute {
            return None;
        }
        if vector_memory && mode != 0 {
            // For an unmasked indexed store, each four-port batch costs the
            // occupancy of its busiest bank. If all four addresses name one
            // private bank, the cost and resulting operand state are independent
            // of which private bank the batch chose.
            if opcode != 39
                || mode != 3
                || kind != 7
                || insn & (1 << 25) == 0
                || insn >> 28 != 0
                || self.vector.sew() != 32
                || self.vector.vstart != 0
                || self.lanes.min(self.memory_ports) != 4
            {
                return None;
            }
            let rs2 = ((insn >> 20) & 31) as usize;
            let at = rs2 * (self.vector.vlen / 8);
            let offsets = self.vector.registers.get(at..at + self.vector.vl * 8)?;
            let base = self.x[rs1];
            for batch in offsets.as_chunks::<8>().0.chunks(4) {
                let bank = base.wrapping_add(u64::from_le_bytes(batch[0])) >> 32;
                if bank == 0
                    || batch
                        .iter()
                        .any(|&offset| base.wrapping_add(u64::from_le_bytes(offset)) >> 32 != bank)
                {
                    return None;
                }
            }
        }
        let vm = insn & (1 << 25) != 0;
        let lanes = if floating {
            #[cfg(all(target_arch = "x86_64", target_feature = "avx512f"))]
            {
                if !vm
                    || !matches!(op, 32 | 33)
                    || kind != 1
                    || self.vector.sew() != 32
                    || self.vector.vstart != 0
                    || self.lanes == 0
                    || !self.lanes.is_multiple_of(16)
                    || !self.vector.vl.is_multiple_of(16)
                    || self.vector.vl.div_ceil(self.lanes) > 32
                {
                    return None;
                }
                let rs2 = ((insn >> 20) & 31) as usize;
                let row = self.vector.vlen / 8;
                let len = self.vector.vl * 4;
                let a = self.vector.registers.get(rs2 * row..rs2 * row + len)?;
                let b = self.vector.registers.get(rs1 * row..rs1 * row + len)?;
                let (numerators, denominators) = if op == 32 { (a, b) } else { (b, a) };
                LaneTimingKey::DivisionBatches(division_batches(numerators, denominators, self.lanes)?)
            }
            #[cfg(not(all(target_arch = "x86_64", target_feature = "avx512f")))]
            return None;
        } else if vm {
            LaneTimingKey::MaskWord(0)
        } else {
            // v0 holds its elements in little-endian bit order. Only active mask bits affect timing.
            let elements = if integer && kind == 3 && op == 39 {
                self.vector.vlen
            } else {
                self.vector.vl
            };
            let bytes = &self.vector.registers[..elements.div_ceil(8)];
            if elements <= 64 {
                let mut word = [0; 8];
                word[..bytes.len()].copy_from_slice(bytes);
                let bits = u64::from_le_bytes(word);
                LaneTimingKey::MaskWord(if elements == 64 {
                    bits
                } else {
                    bits & ((1 << elements) - 1)
                })
            } else {
                let mut bits: Box<[u8]> = Box::from(bytes);
                if elements % 8 != 0 {
                    *bits.last_mut().unwrap() &= (1 << (elements % 8)) - 1;
                }
                LaneTimingKey::MaskBytes(bits)
            }
        };
        let address = if vector_memory {
            let base = self.x[rs1];
            let bytes = (((insn >> 29) as usize + 1) * self.vector.vlen / 8) as u64;
            let last = base.wrapping_add(bytes.max((self.vector.vl * 8) as u64) - 1);
            if local(base) != local(last) || base >> 32 != last >> 32 {
                return None;
            }
            let fits = (base & 0xffff_ffff) + bytes <= self.bank_bytes as u64
                || (base >= STACK_BASE && base + bytes <= STACK_END);
            Some((base >> 32, base & 15, local(base), fits))
        } else {
            None
        };
        Some(TimingKey {
            instruction: insn,
            vl: self.vector.vl,
            vstart: self.vector.vstart,
            vtype: self.vector.vtype,
            lanes,
            address,
            waiting: self.vrf_clear_end.saturating_sub(self.cycles + 1),
            vrf_delta: self.vrf_ready.saturating_sub(self.cycles),
            operands: self.operand_state(),
        })
    }

    fn vector_cycles(&mut self) -> u64 {
        let insn = self.instruction;
        let opcode = insn & 127;
        let kind = (insn >> 12) & 7;
        let rs1 = ((insn >> 15) & 31) as usize;
        let rs2 = ((insn >> 20) & 31) as usize;
        let vector_memory = matches!(opcode, 7 | 39) && matches!(kind, 0 | 5 | 6 | 7);
        let waiting = self.vrf_clear_end.saturating_sub(self.cycles + 1);
        let op = insn >> 26;
        let vm = insn & (1 << 25) != 0;
        let fp = opcode == 0x57 && matches!(kind, 1 | 5);
        let integer = opcode == 0x57 && matches!(kind, 0 | 2 | 3 | 4 | 6);
        let multiply = matches!(kind, 2 | 6);
        let vector_operand = matches!(kind, 0..=2);
        let scalar_out = op == 16 && rs1 == 0 && vm && matches!(kind, 1 | 2);
        let scalar_in = op == 16 && rs2 == 0 && vm && matches!(kind, 5 | 6);
        let population = integer && kind == 2 && op == 16 && rs1 == 16;
        let first = integer && kind == 2 && op == 16 && rs1 == 17;
        let identity = integer && kind == 2 && op == 20 && rs1 == 17 && rs2 == 0;
        let mask_logical = integer && kind == 2 && (24..=31).contains(&op);
        let int_reduction = integer && kind == 2 && op <= 7;
        let fp_reduction = fp && kind == 1 && matches!(op, 1 | 3 | 5 | 7);
        let reduction = int_reduction || fp_reduction;
        let merge = op == 23 && (fp || integer && !multiply);
        let whole_move = integer && kind == 3 && op == 39;
        let store = opcode == 39;
        let mode = (insn >> 26) & 3;
        let whole_memory = vector_memory && mode == 0 && rs2 == 8;
        let indexed = vector_memory && mode & 1 != 0 && !whole_memory;
        let memory_bits = match kind {
            0 => 8,
            5 => 16,
            6 => 32,
            7 => 64,
            _ => 0,
        };
        let bytes = ((insn >> 29) as usize + 1) * self.vector.vlen / 8;
        let base_address = self.x[rs1];
        let word_transfer = whole_memory
            && (self.vector.vstart * memory_bits / 8).is_multiple_of(self.vector.elen / 8)
            && ((base_address & 0xffff_ffff) + bytes as u64 <= self.bank_bytes as u64
                || (base_address >= STACK_BASE && base_address + bytes as u64 <= STACK_END));
        let transfer_bits = if word_transfer { self.vector.elen } else { memory_bits };
        let sew = self.vector.sew();
        let element_bits = if indexed { sew } else { transfer_bits };
        let end = if whole_memory {
            bytes * 8 / transfer_bits
        } else if whole_move {
            (rs1 + 1) * self.vector.vlen / sew
        } else {
            self.vector.vl
        };
        let begin = if whole_memory {
            self.vector.vstart * memory_bits / transfer_bits
        } else {
            self.vector.vstart
        };
        let gather = integer && !multiply && (op == 12 || op == 14 && kind == 0);
        let slide = integer && !multiply && matches!(op, 14 | 15) && kind != 0;
        let slide_one = integer && multiply && matches!(op, 14 | 15);
        let permute = gather || slide || slide_one;
        let wide = integer && multiply && op >= 48 || fp && op == 18 && (8..=15).contains(&rs1);
        let narrow = integer && !multiply && (44..=47).contains(&op) || fp && op == 18 && (16..=23).contains(&rs1);
        let source_bits = if vector_memory {
            if indexed {
                memory_bits
            } else {
                element_bits
            }
        } else if narrow || integer && multiply && (52..=55).contains(&op) {
            sew * 2
        } else if integer && multiply && op == 18 {
            sew / match (rs1 >> 1) & 3 {
                1 => 8,
                2 => 4,
                _ => 2,
            }
        } else {
            sew
        };
        let operand_needed = !vector_memory
            && vector_operand
            && !reduction
            && !scalar_out
            && !population
            && !first
            && !(fp && matches!(op, 18 | 19))
            && !(integer && multiply && matches!(op, 18 | 20));
        let source_needed = if vector_memory {
            indexed
        } else {
            !scalar_in && !identity && !(merge && vm)
        };
        let destination_needed = if vector_memory {
            store
        } else {
            (fp || integer && multiply) && op >= 40
        };
        // Unit-stride transfers to the banks go a 16-byte bank row a port,
        // `row_elements` elements a row (arch: VectorThread rowMode).
        let row_mode = vector_memory && mode == 0 && !local(base_address);
        let row_elements = if row_mode {
            (16 * 8 / element_bits).min(self.lanes / self.memory_ports)
        } else {
            1
        };
        let step = if row_mode {
            self.memory_ports * row_elements
        } else if vector_memory {
            self.lanes.min(self.memory_ports)
        } else if fp_reduction || scalar_in || scalar_out {
            1
        } else {
            self.lanes
        };
        let mut cycles = waiting + 3;
        if permute {
            cycles += (8 * self.vector.vlen / self.vector.elen * 3 + 2) as u64;
        }
        let mut at = begin;
        let mut batch = 0;
        loop {
            let needed = [
                !vm,
                operand_needed,
                source_needed,
                destination_needed,
                reduction && batch == 0,
            ];
            // One read takes every operand word of the batch; a permute's source follows it.
            for requests in &mut self.operand_misses {
                requests.clear();
            }
            let mut read_operands = false;
            for phase in 0..if batch == 0 { 5 } else { 4 } {
                if !needed[phase] {
                    continue;
                }
                let width = match phase {
                    0 => 1,
                    1 if mask_logical => 1,
                    1 if gather && op == 14 => 16,
                    1 => sew,
                    2 if mask_logical || population || first => 1,
                    2 if scalar_out || permute => sew,
                    2 => source_bits,
                    3 if vector_memory => element_bits,
                    3 if fp => sew,
                    3 => {
                        if wide {
                            sew * 2
                        } else {
                            sew
                        }
                    }
                    _ => sew,
                };
                if phase == 2 && permute {
                    self.permute_words.fill(0);
                    let word_count = 8 * self.vector.vlen / self.vector.elen;
                    for port in 0..self.memory_ports.max(self.lanes) {
                        let index = at + port;
                        let b = if vector_operand {
                            self.vector.read(rs1, index, if op == 14 { 16 } else { sew })
                        } else if kind == 3 {
                            rs1 as u64
                        } else {
                            self.x[rs1]
                        };
                        let offset = if slide_one { 1 } else { b as usize };
                        let source = if gather {
                            b as usize
                        } else if op == 14 {
                            index.wrapping_sub(offset)
                        } else {
                            index + offset
                        };
                        let word = source.wrapping_mul(width) / self.vector.elen % word_count;
                        self.permute_words[word / 64] |= 1 << (word % 64);
                    }
                    let distinct: u64 = self.permute_words.iter().map(|word| u64::from(word.count_ones())).sum();
                    cycles += 2 * distinct + 3;
                } else {
                    let register = match phase {
                        0 => 0,
                        1 | 4 => rs1,
                        2 => rs2,
                        3 => ((insn >> 7) & 31) as usize,
                        _ => unreachable!(),
                    };
                    let ports = if row_mode {
                        step
                    } else if vector_memory {
                        self.memory_ports.min(self.lanes)
                    } else {
                        self.memory_ports.max(self.lanes)
                    };
                    let ports = if phase == 4 { 1 } else { ports };
                    read_operands |= ports != 0;
                    let banks = self.operand_misses.len();
                    if ports > 0 {
                        let (first, last) = if phase == 4 || phase == 2 && scalar_out {
                            (0, 0)
                        } else {
                            (at, at + ports - 1)
                        };
                        let base = register * (self.vector.vlen / self.vector.elen);
                        let first_word = base + first * width / self.vector.elen;
                        let last_word = base + last * width / self.vector.elen;
                        // Both widths are powers of two. Subword lanes share a request;
                        // wider lanes advance a whole number of register words.
                        let stride = (width / self.vector.elen).max(1);
                        for address in (first_word..=last_word).step_by(stride) {
                            let bits = usize::BITS as usize;
                            if !self
                                .operand_membership
                                .get(address / bits)
                                .is_some_and(|word| word & (1 << (address % bits)) != 0)
                            {
                                let requests = &mut self.operand_misses[address % banks];
                                if !requests.contains(&address) {
                                    requests.push(address);
                                }
                            }
                        }
                    }
                }
            }
            if read_operands {
                // Operands takes a read after the writes of the last commit.
                cycles = cycles.max(self.vrf_ready.saturating_sub(self.cycles));
                cycles += self.operand_read_cycles();
            }
            if at >= end && !scalar_in && !scalar_out {
                return cycles + 1;
            }
            let active = (at..(at + step).min(end)).filter(|&i| whole_memory || vm || self.vector.mask(0, i));
            let mut writes = !population && !first && !scalar_out;
            if vector_memory {
                writes = !store && active.clone().next().is_some();
                let groups = &mut self.group_counts;
                groups.clear();
                let mut count_access = |group, count| {
                    if let Some((_, total)) = groups.iter_mut().find(|(g, _)| *g == group) {
                        *total += count;
                    } else {
                        groups.push((group, count));
                    }
                };
                let mut locals = 0;
                // A row is one bank access, two when it crosses a bank row.
                if row_mode {
                    let ports = (at..(at + step).min(end)).step_by(row_elements);
                    for first in ports {
                        let last = (first + row_elements).min(end) - 1;
                        if !(first..=last).any(|i| whole_memory || vm || self.vector.mask(0, i)) {
                            continue;
                        }
                        let start = base_address.wrapping_add((first * element_bits / 8) as u64);
                        let stop = base_address.wrapping_add(((last + 1) * element_bits / 8) as u64) - 1;
                        count_access(start >> 32, 1 + usize::from(start >> 4 != stop >> 4));
                    }
                }
                for index in active.clone().filter(|_| !row_mode) {
                    let offset = if indexed {
                        self.vector.read(rs2, index, memory_bits)
                    } else if mode == 2 {
                        (index as u64).wrapping_mul(self.x[rs2])
                    } else {
                        (index * element_bits / 8) as u64
                    };
                    let address = base_address.wrapping_add(offset);
                    if local(address) {
                        locals += 1;
                    } else {
                        count_access(address >> 32, 1);
                    }
                }
                let private = groups
                    .iter()
                    .map(|&(_, n)| if store { 4 + 2 * n } else { 5 + n })
                    .max()
                    .unwrap_or(0);
                let local = if locals == 0 {
                    0
                } else if store {
                    locals + 1
                } else {
                    2 * locals + 1
                };
                cycles += private.max(local).max(1) as u64;
            } else {
                cycles += 1;
                if fp && (matches!(op, 32 | 33) || op == 19 && rs1 == 0) {
                    let mut extra = 0;
                    for index in active.clone() {
                        let a = self.vector.read(rs2, index, sew);
                        let b = if vector_operand {
                            self.vector.read(rs1, index, sew)
                        } else if sew == 32 && self.f[rs1] >> 32 != u32::MAX as u64 {
                            0x7fc0_0000
                        } else {
                            self.f[rs1]
                        };
                        extra = extra.max(if op == 33 {
                            floating_latency(b, a, sew, false)
                        } else {
                            floating_latency(a, b, sew, op == 19)
                        });
                    }
                    cycles += extra;
                }
                if integer && multiply && (32..=35).contains(&op) {
                    cycles += (sew + 2) as u64;
                }
                if reduction {
                    writes = at + step >= end;
                }
                if scalar_in {
                    writes = self.vector.vl != 0 && begin < self.vector.vl;
                }
            }
            // The commit: two cycles to hand the destination words of the batch to Operands, which writes them, a
            // bank a cycle each, behind the next batch or instruction (arch: VectorThread commit, Operands).
            if writes {
                let banks = self.lanes.min(self.vector.vlen / self.vector.elen);
                let bits = if vector_memory {
                    element_bits
                } else if wide {
                    sew * 2
                } else {
                    sew
                };
                let elements = (at..(at + step).min(end)).count().max(1);
                let words = (elements * bits).div_ceil(self.vector.elen);
                cycles += 2;
                self.vrf_ready = self.cycles + cycles + words.div_ceil(banks) as u64 + 3;
            }
            if scalar_in || scalar_out || at + step >= end {
                break;
            }
            at += step;
            batch += 1;
        }
        cycles
    }
}

#[cfg(test)]
mod fifo_tests {
    use super::*;

    #[cfg(all(target_arch = "x86_64", target_feature = "avx512f"))]
    #[test]
    fn division_batch_codes_match_the_slowest_active_lane() {
        let edges = [
            0u32, 0x80000000, 0x7f800000, 0xff800000, 0x7fc12345, 1, 0x80000001, 0x007fffff, 0x3f800000, 0x3f800001,
            0x00800000, 0x7f7fffff,
        ];
        let mut seed = 0x31459261u32;
        let mut random = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let mut observed = [false; 4];
        for lanes in [16, 32, 64] {
            for n in [16, 32, 48, 64] {
                for pattern in 0..80 {
                    let word = |v: u32| match pattern % 6 {
                        0 => edges[v as usize % edges.len()],
                        1 => 0x3f800000,
                        2 => (v & 0x807fffff) | 0x3f800000,
                        3 => 1,
                        4 => 0x7f800000,
                        _ => v,
                    };
                    let a: Vec<_> = (0..n).map(|_| word(random())).collect();
                    let b: Vec<_> = (0..n).map(|_| word(random())).collect();
                    let bytes = |v: &[u32]| v.iter().flat_map(|word| word.to_le_bytes()).collect::<Vec<_>>();
                    if let Some(signature) = division_batches(&bytes(&a), &bytes(&b), lanes) {
                        for (batch, (xs, ys)) in a.chunks(lanes).zip(b.chunks(lanes)).enumerate() {
                            let reference = xs
                                .iter()
                                .zip(ys)
                                .map(|(&x, &y)| floating_latency(x.into(), y.into(), 32, false))
                                .max()
                                .unwrap();
                            let class = ((signature >> (2 * batch)) & 3) as usize;
                            observed[class] = true;
                            assert_eq!([1, 25, 26][class], reference);
                        }
                    } else {
                        observed[3] = true;
                    }
                }
            }
        }
        assert!(observed.into_iter().all(|seen| seen));
    }

    #[test]
    fn indexed_store_reuses_only_batches_with_identical_bank_occupancy() {
        let config = crate::configs::GpDomainConfig {
            v_len: 128,
            e_len: 64,
            lane_number: 4,
            memory_ports: 4,
            i_buf_words: 64,
            enable: Some(true),
            fp64: Some(true),
            ..Default::default()
        };
        let mut cached = Engine::new(&config, 16384, None);
        let mut reference = Engine::new(&config, 16384, None);
        for base in [0, 0xfffffffcu64, 12, 0] {
            for pattern in [0, 0, 1, 2, 3, 0] {
                for e in [&mut cached, &mut reference] {
                    e.vector.vtype = (2 << 3) | 2;
                    e.vector.vl = 8;
                    e.x[1] = base;
                    e.instruction = (3 << 26) | (1 << 25) | (8 << 20) | (1 << 15) | (7 << 12) | (16 << 7) | 0x27;
                    for lane in 0..8 {
                        let bank = match pattern {
                            1 => 4 + lane % 2,
                            2 => 0,
                            3 => 8 + lane / 4,
                            _ => 2 + lane / 4,
                        };
                        let offset = ((bank as u64) << 32) + (lane % 4 * 4) as u64;
                        e.vector.write(8, lane, 64, offset);
                    }
                }
                let cycles = cached.instruction_cycles();
                let full_cycles = reference.vector_cycles();
                assert_eq!(cycles, full_cycles);
                cached.load_operand_cache();
                let order = |e: &Engine| {
                    let (new, old) = e.operand_cache.split_at(e.operand_cache_next);
                    old.iter().chain(new).copied().collect::<Vec<_>>()
                };
                assert_eq!(order(&cached), order(&reference));
                assert_eq!(cached.vrf_ready, reference.vrf_ready);
                if base == 0 {
                    assert_eq!(cached.timing_key().is_some(), matches!(pattern, 0 | 3));
                }
                cached.cycles += 1 + cycles;
                reference.cycles += 1 + full_cycles;
            }
        }
    }

    #[test]
    fn ordered_states_restore_and_resolve_hash_collisions() {
        let config = crate::configs::GpDomainConfig {
            v_len: 128,
            e_len: 64,
            lane_number: 4,
            memory_ports: 4,
            i_buf_words: 64,
            enable: Some(true),
            fp64: Some(false),
            ..Default::default()
        };
        let mut engine = Engine::new(&config, 16384, None);
        let mut fifo = std::collections::VecDeque::from(engine.operand_cache.clone());
        let mut snapshots = Vec::new();
        for i in 0..256 {
            if i % 19 == 15 {
                let (id, expected): &(u32, std::collections::VecDeque<usize>) = &snapshots[(i * 7) % snapshots.len()];
                engine.operand_state = Some(*id);
                engine.operand_stale = true;
                engine.load_operand_cache();
                fifo.clone_from(expected);
            }
            let word = (i * 37) % 131;
            if !fifo.contains(&word) {
                let bank = word % engine.operand_misses.len();
                engine.operand_misses[bank].push(word);
                engine.operand_read_cycles();
                engine.operand_misses[bank].clear();
                fifo.pop_front();
                fifo.push_back(word);
            }
            engine.operand_state = None;
            let hash = fifo.iter().fold(0u64, |h, &w| {
                h.wrapping_mul(FIFO_BASE).wrapping_add(w.wrapping_add(1) as u64)
            });
            assert_eq!(engine.operand_hash, hash);
            if i == 3 {
                engine.operand_state_ids.insert(hash, snapshots[0].0);
            }
            let id = engine.operand_state();
            let words = &engine.operand_states[id as usize].storage[..fifo.len()];
            assert!(fifo.iter().eq(words));
            for address in 0..160 {
                let bits = usize::BITS as usize;
                let present = engine
                    .operand_membership
                    .get(address / bits)
                    .is_some_and(|w| w & (1 << (address % bits)) != 0);
                assert_eq!(present, fifo.contains(&address));
            }
            engine.operand_state = None;
            assert_eq!(engine.operand_state(), id);
            snapshots.push((id, fifo.clone()));
        }
    }
}
