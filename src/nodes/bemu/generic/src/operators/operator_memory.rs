use super::{Memory, MemoryError};

pub const CONSTANT_BASE: u64 = 0x40000000;
pub const STACK_BASE: u64 = 0x40001000;
pub const STACK_END: u64 = 0x40002000;

pub struct OperatorMemory<'a, M> {
    banks: &'a mut M,
    constants: &'a [u8],
    stack: [u8; (STACK_END - STACK_BASE) as usize],
}

impl<'a, M: Memory> OperatorMemory<'a, M> {
    pub fn new(banks: &'a mut M, constants: &'a [u8]) -> Self {
        Self {
            banks,
            constants,
            stack: [0; (STACK_END - STACK_BASE) as usize],
        }
    }
}

impl<M: Memory> Memory for OperatorMemory<'_, M> {
    fn read_span(&mut self, address: u64, bytes: usize) -> Option<&[u8]> {
        let end = address.checked_add(bytes as u64)?;
        if (CONSTANT_BASE..STACK_BASE).contains(&address) {
            if end > STACK_BASE {
                return None;
            }
            return self
                .constants
                .get((address - CONSTANT_BASE) as usize..(end - CONSTANT_BASE) as usize);
        }
        if (STACK_BASE..STACK_END).contains(&address) {
            if end > STACK_END {
                return None;
            }
            return self
                .stack
                .get((address - STACK_BASE) as usize..(end - STACK_BASE) as usize);
        }
        if address < CONSTANT_BASE && end > CONSTANT_BASE {
            return None;
        }
        self.banks.read_span(address, bytes)
    }
    fn write_span(&mut self, address: u64, bytes: usize) -> Option<&mut [u8]> {
        let end = address.checked_add(bytes as u64)?;
        if (STACK_BASE..STACK_END).contains(&address) {
            if end > STACK_END {
                return None;
            }
            return self
                .stack
                .get_mut((address - STACK_BASE) as usize..(end - STACK_BASE) as usize);
        }
        if address < STACK_BASE && end > CONSTANT_BASE {
            return None;
        }
        self.banks.write_span(address, bytes)
    }
    fn ball_command(&mut self, funct7: u32, rs1: u64, rs2: u64, elapsed: u64) -> Result<(u64, u64), MemoryError> {
        self.banks.ball_command(funct7, rs1, rs2, elapsed)
    }
    fn read(&mut self, address: u64, bytes: usize) -> Result<u64, MemoryError> {
        let (data, offset) = if (CONSTANT_BASE..STACK_BASE).contains(&address) {
            (self.constants, (address - CONSTANT_BASE) as usize)
        } else if (STACK_BASE..STACK_END).contains(&address) {
            (self.stack.as_slice(), (address - STACK_BASE) as usize)
        } else {
            return self.banks.read(address, bytes);
        };
        let source = data.get(offset..offset + bytes).ok_or(MemoryError)?;
        let mut value = [0u8; 8];
        value[..bytes].copy_from_slice(source);
        Ok(u64::from_le_bytes(value))
    }

    fn write(&mut self, address: u64, bytes: usize, value: u64) -> Result<(), MemoryError> {
        if (CONSTANT_BASE..STACK_BASE).contains(&address) {
            return Err(MemoryError);
        }
        if !(STACK_BASE..STACK_END).contains(&address) {
            return self.banks.write(address, bytes, value);
        }
        let offset = (address - STACK_BASE) as usize;
        let target = self.stack.get_mut(offset..offset + bytes).ok_or(MemoryError)?;
        target.copy_from_slice(&value.to_le_bytes()[..bytes]);
        Ok(())
    }
}
