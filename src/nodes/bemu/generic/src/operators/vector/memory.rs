use super::super::{Engine, Fault, Memory};

impl Engine {
    fn copy_unit_stride(
        &mut self,
        memory: &mut impl Memory,
        base: u64,
        register: usize,
        element_bytes: usize,
        end: usize,
        store: bool,
    ) -> bool {
        let start = self.vector.vstart;
        if start >= end {
            self.vector.vstart = 0;
            return true;
        }
        let address = base.wrapping_add((start * element_bytes) as u64);
        let bytes = (end - start) * element_bytes;
        let offset = register * (self.vector.vlen / 8) + start * element_bytes;
        let vector = &mut self.vector.registers[offset..offset + bytes];
        if store {
            let Some(dest) = memory.write_span(address, bytes) else {
                return false;
            };
            dest.copy_from_slice(vector);
        } else {
            let Some(src) = memory.read_span(address, bytes) else {
                return false;
            };
            vector.copy_from_slice(src);
        }
        self.vector.vstart = 0;
        true
    }

    pub fn vector_memory(&mut self, memory: &mut impl Memory) -> Result<(), Fault> {
        let insn = self.instruction;
        let illegal = self.illegal();
        let register = ((insn >> 7) & 31) as usize;
        let base = self.x[((insn >> 15) & 31) as usize];
        let rs2 = ((insn >> 20) & 31) as usize;
        let masked = insn & (1 << 25) == 0;
        let mode = (insn >> 26) & 3;
        let store = insn & 0x7f == 0x27;
        let bits = match (insn >> 12) & 7 {
            0 => 8,
            5 => 16,
            6 => 32,
            7 => 64,
            _ => return Err(illegal),
        };
        if bits > self.vector.elen {
            return Err(illegal);
        }
        let fields = (insn >> 29) as usize + 1;
        if mode == 0 && rs2 == 8 {
            if masked
                || insn & (1 << 28) != 0
                || !matches!(fields, 1 | 2 | 4 | 8)
                || !register.is_multiple_of(fields)
                || register + fields > 32
                || (store && bits != 8)
            {
                return Err(illegal);
            }
            let count = fields * self.vector.vlen / bits;
            if self.copy_unit_stride(memory, base, register, bits / 8, count, store) {
                return Ok(());
            }
            for index in self.vector.vstart..count {
                let address = base.wrapping_add((index * bits / 8) as u64);
                let result = if store {
                    self.write(memory, address, bits / 8, self.vector.read(register, index, bits))
                        .map(|_| 0)
                } else {
                    self.read(memory, address, bits / 8)
                };
                match result {
                    Ok(value) => {
                        if !store {
                            self.vector.write(register, index, bits, value);
                        }
                    }
                    Err(fault) => {
                        self.vector.vstart = index;
                        return Err(fault);
                    }
                }
            }
            self.vector.vstart = 0;
            return Ok(());
        }
        if self.vector.vtype >> 31 != 0
            || fields != 1
            || insn & (1 << 28) != 0
            || (mode == 0 && rs2 != 0)
            || (!matches!(mode, 1 | 3) && !self.vector.group(register, bits))
            || (matches!(mode, 1 | 3)
                && (!self.vector.group(rs2, bits) || !self.vector.group(register, self.vector.sew())))
            || (!store && masked && register == 0)
        {
            return Err(illegal);
        }
        if mode == 0 && !masked && self.copy_unit_stride(memory, base, register, bits / 8, self.vector.vl, store) {
            return Ok(());
        }
        let element_bits = if matches!(mode, 1 | 3) { self.vector.sew() } else { bits };
        let mut first = self.vector.vstart;
        if mode == 3 && store && !masked && bits == 64 && element_bits == 32 {
            let regs = &self.vector.registers;
            let row = self.vector.vlen / 8;
            while self.vector.vl.saturating_sub(first) >= 4 {
                // Ordered scatter can copy four adjacent words together when memory
                // grants the entire span. Otherwise resume at its first uncommitted lane.
                let index_offset = rs2 * row + first * 8;
                let indices = regs[index_offset..index_offset + 32].as_chunks::<8>().0;
                let offset = u64::from_le_bytes(indices[0]);
                let address = base.wrapping_add(offset);
                if u64::from_le_bytes(indices[1]) != offset.wrapping_add(4)
                    || u64::from_le_bytes(indices[2]) != offset.wrapping_add(8)
                    || u64::from_le_bytes(indices[3]) != offset.wrapping_add(12)
                    || address.checked_add(15).is_none()
                {
                    break;
                }
                let Some(dest) = memory.write_span(address, 16) else {
                    break;
                };
                let data_offset = register * row + first * 4;
                dest.copy_from_slice(&regs[data_offset..data_offset + 16]);
                first += 4;
            }
        }
        for index in first..self.vector.vl {
            if masked && !self.vector.mask(0, index) {
                continue;
            }
            let address = match mode {
                0 => base.wrapping_add((index * bits / 8) as u64),
                1 | 3 => base.wrapping_add(self.vector.read(rs2, index, bits) as u64),
                2 => base.wrapping_add((index as u64).wrapping_mul(self.x[rs2])),
                _ => unreachable!(),
            };
            let result = if store {
                self.write(
                    memory,
                    address,
                    element_bits / 8,
                    self.vector.read(register, index, element_bits),
                )
                .map(|_| 0)
            } else {
                self.read(memory, address, element_bits / 8)
            };
            match result {
                Ok(value) => {
                    if !store {
                        self.vector.write(register, index, element_bits, value);
                    }
                }
                Err(fault) => {
                    self.vector.vstart = index;
                    return Err(fault);
                }
            }
        }
        self.vector.vstart = 0;
        Ok(())
    }
}
