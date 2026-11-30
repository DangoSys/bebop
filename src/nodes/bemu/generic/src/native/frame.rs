use crate::ddr::{Ddr, DRAM_BASE};
use crate::riscv::bus::Width;
use crate::timing::CpuCache;
use rustc_apfloat::{Round, Status};

/// R12 holds the integer registers, R13 this frame and R14 the floating registers.
/// The generated code and its synchronous callbacks borrow all of them for one call.
#[repr(C)]
pub(super) struct Frame<'a> {
    pub mapping: Option<&'a crate::riscv::registers::NativeMapping<'a>>,
    pub memory: &'a Ddr,
    pub cache: Option<&'a CpuCache>,
    pub ram_end: u64,
    pub sticky_rne: bool,
    pub floats: *mut [u64; 32],
    pub fcsr: &'a mut u8,
    pub tlb: *mut super::tlb::HostTlb,
    /// The CPU cache's tags and index mask; null without a cache.
    pub tags: *const std::sync::atomic::AtomicU64,
    pub tag_mask: u64,
    /// The passes a translated loop may still repeat, and those it did.
    pub loop_budget: u64,
    pub loops: u64,
}

#[repr(C)]
pub(super) struct Answer {
    value: u64,
    handled: u64,
}

impl Answer {
    const EXIT: Self = Self { value: 0, handled: 0 };
    fn ok(value: u64) -> Self {
        Self { value, handled: 1 }
    }
}

// The instruction width and signedness are constants at translation time. The memory
// methods retain the CPU port's cache accounting and shared DDR reservation semantics.
pub(super) extern "sysv64" fn data<const OP: u8>(frame: &Frame<'_>, addr: u64, value: u64) -> Answer {
    let size = 1 << (OP & 3);
    let virtual_address = addr;
    // A misaligned access inside one page is one access to RAM, as the interpreter makes it;
    // one that crosses into another page is the interpreter's.
    if addr & 0xfff > 0x1000 - size {
        return Answer::EXIT;
    }
    let addr = if let Some(mapping) = frame.mapping {
        let Some(phys) = mapping.physical(addr, OP & 8 != 0) else {
            return Answer::EXIT;
        };
        phys
    } else {
        addr
    };
    if addr < DRAM_BASE || addr > frame.ram_end - size {
        return Answer::EXIT;
    }
    let last = addr + size - 1;
    let width = match size {
        1 => Width::Byte,
        2 => Width::Half,
        4 => Width::Word,
        _ => Width::Double,
    };
    if OP & 8 != 0 {
        if frame.memory.write(addr, width, value).is_err() {
            return Answer::EXIT;
        }
        if let Some(cache) = frame.cache {
            cache.access(addr, true);
            if last >> 6 != addr >> 6 {
                cache.access(last, true);
            }
        }
        fill(frame, true, virtual_address, addr);
        Answer::ok(0)
    } else {
        let Ok(value) = frame.memory.read(addr, width) else {
            return Answer::EXIT;
        };
        if let Some(cache) = frame.cache {
            cache.access(addr, false);
            if last >> 6 != addr >> 6 {
                cache.access(last, false);
            }
        }
        fill(frame, false, virtual_address, addr);
        Answer::ok(match OP {
            0 => value as i8 as u64,
            1 => value as i16 as u64,
            2 => value as i32 as u64,
            _ => value,
        })
    }
}

fn fill(frame: &Frame<'_>, store: bool, address: u64, physical: u64) {
    if let Some((host, reserved)) = frame.memory.host(physical) {
        // SAFETY: execute lends the hart's table exclusively to this synchronous call.
        unsafe { (*frame.tlb).fill(store, address, physical, host, reserved) };
    }
}

/// Both this callback and the inline x86 instructions may decline an instruction.
/// On that path the normal interpreter executes it at its original PC.
pub(super) extern "sysv64" fn float(frame: &mut Frame<'_>, insn: u32, integer: u64) -> Answer {
    let rs1 = ((insn >> 15) & 31) as usize;
    let rs2 = ((insn >> 20) & 31) as usize;
    let rd = ((insn >> 7) & 31) as usize;
    let funct = (insn >> 12) & 7;
    let op = insn >> 25;
    let opcode = insn & 127;
    // SAFETY: execute lends these 32 registers exclusively to this synchronous call.
    let f = unsafe { &mut *frame.floats };
    let boxed = |r: usize| {
        if f[r] >> 32 == 0xffffffff {
            f[r] as u32
        } else {
            0x7fc00000
        }
    };
    let rm = match if funct == 7 { u32::from(*frame.fcsr >> 5) } else { funct } {
        0 => Round::NearestTiesToEven,
        1 => Round::TowardZero,
        2 => Round::TowardNegative,
        3 => Round::TowardPositive,
        4 => Round::NearestTiesToAway,
        _ => return Answer::EXIT,
    };
    if opcode == 0x53 && op == 0x60 && rs2 <= 3 {
        let width = if rs2 < 2 { 32 } else { 64 };
        let result = crate::operators::float::single_to_int(boxed(rs1), width, rs2 & 1 == 0, rm);
        *frame.fcsr |= (u8::from(result.status.contains(Status::INVALID_OP)) << 4)
            | u8::from(result.status.contains(Status::INEXACT));
        return Answer::ok(if width == 32 {
            result.value as i32 as u64
        } else {
            result.value
        });
    }
    let a = u64::from(boxed(rs1));
    let b = u64::from(boxed(rs2));
    let r3 = (insn >> 27) as usize;
    let single = op & 1 == 0;
    let soft = match (opcode, op) {
        (0x53, 0 | 4 | 8 | 12) => crate::riscv::float::binary32(a, b, op, rm),
        (0x53, 1 | 5 | 9 | 13) => crate::riscv::float::binary64(f[rs1], f[rs2], 0, op & !1, rm),
        (0x53, 0x20) if rs2 == 1 => crate::riscv::float::convert_format(f[rs1], true, rm),
        (0x53, 0x21) if rs2 == 0 => crate::riscv::float::convert_format(a, false, rm),
        (0x53, 0x68 | 0x69) if rs2 <= 3 => crate::operators::float::from_integer(integer, rs2, single, rm),
        (0x43 | 0x47 | 0x4b | 0x4f, _) if op & 3 == 0 => {
            let c = u64::from(boxed(r3));
            if *frame.fcsr & 1 != 0 && rm == Round::NearestTiesToEven {
                if let Some(bits) = crate::operators::float::normal_result(a, b, c, opcode) {
                    f[rd] = 0xffffffff00000000 | bits;
                    return Answer::ok(0);
                }
            }
            crate::riscv::float::fused32(a, b, c, opcode, rm)
        }
        (0x43 | 0x47 | 0x4b | 0x4f, _) if op & 3 == 1 => {
            let factor = f[rs1] ^ if opcode & 8 != 0 { 1 << 63 } else { 0 };
            let addend = f[r3] ^ if opcode & 4 != 0 { 1 << 63 } else { 0 };
            crate::riscv::float::binary64(factor, f[rs2], addend, 16, rm)
        }
        _ => return Answer::EXIT,
    };
    *frame.fcsr |= (u8::from(soft.status.contains(Status::INVALID_OP)) << 4)
        | (u8::from(soft.status.contains(Status::DIV_BY_ZERO)) << 3)
        | (u8::from(soft.status.contains(Status::OVERFLOW)) << 2)
        | (u8::from(soft.status.contains(Status::UNDERFLOW)) << 1)
        | u8::from(soft.status.contains(Status::INEXACT));
    f[rd] = if single {
        0xffffffff00000000
            | if f32::from_bits(soft.value as u32).is_nan() {
                0x7fc00000
            } else {
                soft.value
            }
    } else if f64::from_bits(soft.value).is_nan() {
        0x7ff8000000000000
    } else {
        soft.value
    };
    Answer::ok(0)
}
