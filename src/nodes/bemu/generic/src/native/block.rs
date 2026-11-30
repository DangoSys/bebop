use super::frame::{data, Frame};
use crate::ddr::{Ddr, DRAM_BASE};
use crate::riscv::decoded::{Decoded, Op};
use crate::timing::CpuCache;
use dynasmrt::{dynasm, x64::X64Relocation, DynasmApi, DynasmLabelApi, VecAssembler};

pub(super) type Assembler = VecAssembler<X64Relocation>;

pub(crate) struct InstructionEnd {
    pub bytes: u8,
    pub cycles: u8,
    pub last_cycles: u8,
}
/// In the retired count: the block left by a taken branch inside it, which retired in full.
pub(crate) const TAKEN: i32 = 1 << 30;
// SysV returns the retired count in RAX and the next guest PC in RDX.
#[repr(C)]
pub(crate) struct BlockExit {
    pub retired: usize,
    pub next_pc: u64,
}

pub(crate) struct NativeBlock {
    pub uses_float: bool,
    // In the arena of the cache that holds the block.
    code: *const u8,
    generation: u64,
    pub ends: Box<[InstructionEnd]>,
    pub bytes: u8,
    // Bytes through the last instruction starting in the first fetch line.
    // A 32-bit instruction at offset 62 ends two bytes into the next line.
    pub first_line_span: u8,
    cycles: u8,
    /// The instructions of a pass that ends at a taken branch to the block's start inside its first
    /// fetch line, which the block repeats by itself; 0 for none.
    pub loop_retired: u8,
    /// The instruction bytes it was translated from.
    raw: Box<[u8]>,
}
fn eligible(op: Op) -> bool {
    matches!(
        op,
        Op::Addi
            | Op::Sllw
            | Op::Srlw
            | Op::Sraw
            | Op::Auipc
            | Op::Jal
            | Op::Jalr
            | Op::Addiw
            | Op::Lui
            | Op::Xori
            | Op::Andi
            | Op::Ori
            | Op::Slli
            | Op::Srli
            | Op::Srai
            | Op::Slliw
            | Op::Srliw
            | Op::Sraiw
            | Op::Add
            | Op::Sub
            | Op::Addw
            | Op::Subw
            | Op::Mul
            | Op::Mulw
            | Op::Xor
            | Op::Or
            | Op::And
            | Op::Sll
            | Op::Srl
            | Op::Sra
            | Op::Slti
            | Op::Sltiu
            | Op::Slt
            | Op::Sltu
            | Op::Lb
            | Op::Lbu
            | Op::Lh
            | Op::Lhu
            | Op::Lw
            | Op::Lwu
            | Op::Ld
            | Op::Sb
            | Op::Sh
            | Op::Sw
            | Op::Sd
            | Op::Beq
            | Op::Bne
            | Op::Blt
            | Op::Bge
            | Op::Bltu
            | Op::Bgeu
            | Op::Float
            | Op::FloatLoad
            | Op::FloatStore
            | Op::FloatSignS
            | Op::FloatCompareS
    )
}
// SAFETY: the code pointer stays with the cache and arena it moves with.
unsafe impl Send for NativeBlock {}

impl NativeBlock {
    pub fn compile(arena: &mut super::code::Arena, pc: u64, entries: &[Decoded]) -> Option<Self> {
        if entries.len() < 3 || entries[..3].iter().any(|c| !eligible(c.op)) {
            return None;
        }
        let address = arena.next();
        let mut asm = Assembler::new(address);
        let mut ends = Vec::new();
        let mut bytes = 0;
        let mut extra = 0;
        // RAX can feed the following instruction directly when its rs1 names the previous rd.
        let mut previous = 255;
        let mut branch = None;
        let done = asm.new_dynamic_label();
        let mut exits = Vec::new();
        // Taken conditional branches inside the block: the label, the instructions retired, the target.
        let mut taken = Vec::new();
        let foffs = std::mem::offset_of!(Frame<'static>, floats) as i32;
        dynasm!(asm
            ; push r12
            ; push r13
            ; push r14
            ; mov r12,rdi
            ; mov r13,rsi
            ; mov r14,[rsi+foffs]
        );
        let body = asm.new_dynamic_label();
        dynasm!(asm; =>body);
        for &c in entries {
            assert!(c.rd < 32 && c.rs1 < 32 && c.rs2 < 32);
            if !eligible(c.op) {
                break;
            }
            if c.op == Op::Jalr && c.rd != 0 && c.rd == c.rs1 {
                // The link write below overwrites rs1 before the common branch exit.
                let source = i32::from(c.rs1) * 8;
                dynasm!(asm; mov r11, [r12 + source]);
            }
            if matches!(c.op, Op::Beq | Op::Bne | Op::Blt | Op::Bge | Op::Bltu | Op::Bgeu) {
                // A side exit: a not-taken branch continues the block.
                let left = i32::from(c.rs1) * 8;
                let right = i32::from(c.rs2) * 8;
                let label = asm.new_dynamic_label();
                dynasm!(asm; mov rax, [r12 + left]; cmp rax, [r12 + right]);
                match c.op {
                    Op::Beq => dynasm!(asm; je =>label),
                    Op::Bne => dynasm!(asm; jne =>label),
                    Op::Blt => dynasm!(asm; jl =>label),
                    Op::Bge => dynasm!(asm; jge =>label),
                    Op::Bltu => dynasm!(asm; jb =>label),
                    _ => dynasm!(asm; jae =>label),
                }
                let target = pc.wrapping_add(bytes).wrapping_add_signed(i64::from(c.imm)) as i64;
                bytes += if c.raw & 3 == 3 { 4 } else { 2 };
                ends.push(InstructionEnd {
                    bytes: u8::try_from(bytes).unwrap(),
                    cycles: u8::try_from(ends.len() as u64 + 1 + extra).unwrap(),
                    last_cycles: 1,
                });
                taken.push((label, ends.len() as i32, target));
                previous = c.rs1;
                continue;
            }
            if matches!(c.op, Op::Jal | Op::Jalr) {
                if matches!(c.op, Op::Jal | Op::Jalr) && c.rd != 0 {
                    let rd = i32::from(c.rd) * 8;
                    let link = pc.wrapping_add(bytes + if c.raw & 3 == 3 { 4 } else { 2 }) as i64;
                    dynasm!(asm; mov rax,QWORD link; mov [r12+rd],rax);
                }
                branch = Some((c, bytes));
                bytes += if c.raw & 3 == 3 { 4 } else { 2 };
                ends.push(InstructionEnd {
                    bytes: u8::try_from(bytes).unwrap(),
                    cycles: u8::try_from(ends.len() as u64 + 1 + extra).unwrap(),
                    last_cycles: 1,
                });
                break;
            }
            let a = i32::from(c.rs1) * 8;
            let b = i32::from(c.rs2) * 8;
            let rd_num = if c.insn & 127 == 0x53 && matches!(c.insn >> 25, 0x60 | 0x70 | 0x71) {
                ((c.insn >> 7) & 31) as u8
            } else {
                c.rd
            };
            let rd = i32::from(rd_num) * 8;
            let imm = c.imm;
            if c.rs1 != previous {
                dynasm!(asm; mov rax,[r12 + a]);
            }
            match c.op {
                Op::Float | Op::FloatSignS | Op::FloatCompareS => super::fp::emit(&mut asm, c, ends.len(), &mut exits),
                Op::Lb
                | Op::Lbu
                | Op::Lh
                | Op::Lhu
                | Op::Lw
                | Op::Lwu
                | Op::Ld
                | Op::Sb
                | Op::Sh
                | Op::Sw
                | Op::Sd
                | Op::FloatLoad
                | Op::FloatStore => {
                    let fp_width = (c.insn >> 12) & 7;
                    if matches!(c.op, Op::FloatLoad | Op::FloatStore) && !matches!(fp_width, 2 | 3) {
                        break;
                    }
                    let bail = asm.new_dynamic_label();
                    exits.push((bail, ends.len() as i32));
                    let handler = match c.op {
                        Op::Lb => data::<0>,
                        Op::Lbu => data::<4>,
                        Op::Lh => data::<1>,
                        Op::Lhu => data::<5>,
                        Op::Lw => data::<2>,
                        Op::Lwu => data::<6>,
                        Op::Ld => data::<3>,
                        Op::Sb => data::<8>,
                        Op::Sh => data::<9>,
                        Op::Sw => data::<10>,
                        Op::Sd => data::<11>,
                        Op::FloatLoad if fp_width == 2 => data::<6>,
                        Op::FloatLoad => data::<3>,
                        Op::FloatStore if fp_width == 2 => data::<10>,
                        Op::FloatStore => data::<11>,
                        _ => unreachable!(),
                    };
                    let store = matches!(c.op, Op::Sb | Op::Sh | Op::Sw | Op::Sd | Op::FloatStore);
                    if c.op == Op::FloatStore {
                        dynasm!(asm; mov rdx,[r14+b]);
                    } else if store {
                        dynasm!(asm; mov rdx,[r12+b]);
                    }
                    let size = match c.op {
                        Op::Lb | Op::Lbu | Op::Sb => 1,
                        Op::Lh | Op::Lhu | Op::Sh => 2,
                        Op::Lw | Op::Lwu | Op::Sw => 4,
                        Op::FloatLoad | Op::FloatStore if fp_width == 2 => 4,
                        _ => 8,
                    };
                    let slow = asm.new_dynamic_label();
                    let after = asm.new_dynamic_label();
                    let tlb = std::mem::offset_of!(Frame<'static>, tlb) as i32;
                    let tags = std::mem::offset_of!(Frame<'static>, tags) as i32;
                    let mask = std::mem::offset_of!(Frame<'static>, tag_mask) as i32;
                    let table = if store { (super::tlb::ENTRIES * 32) as i32 } else { 0 };
                    // The page in the host table, its line a CPU-cache hit and (a store) no
                    // reservation on its DDR page: the access itself, and a store's dirty tag.
                    dynasm!(asm; lea rsi,[rax + imm]);
                    if size > 1 {
                        dynasm!(asm; test esi, DWORD size - 1; jnz =>slow);
                    }
                    dynasm!(asm
                        ; mov rcx, rsi
                        ; shr rcx, 12
                        ; mov r8d, ecx
                        ; and r8d, DWORD (super::tlb::ENTRIES - 1) as i32
                        ; shl r8d, 5
                        ; add r8, [r13 + tlb]
                        ; cmp rcx, [r8 + table]
                        ; jne =>slow
                        ; mov r9, [r13 + tags]
                        ; test r9, r9
                        ; jz >nocache
                        ; mov r10, rsi
                        ; add r10, [r8 + table + 16]
                        ; shr r10, 6
                        ; mov r11, r10
                        ; and r11, [r13 + mask]
                        ; mov rcx, [r9 + r11 * 8]
                        ; shr rcx, 1
                        ; cmp rcx, r10
                        ; jne =>slow
                        ; nocache:
                    );
                    if store {
                        dynasm!(asm
                            ; mov rcx, [r8 + table + 24]
                            ; cmp QWORD [rcx], 0
                            ; jne =>slow
                            ; mov r8, [r8 + table + 8]
                        );
                        match size {
                            1 => dynasm!(asm; mov BYTE [r8 + rsi], dl),
                            2 => dynasm!(asm; mov WORD [r8 + rsi], dx),
                            4 => dynasm!(asm; mov DWORD [r8 + rsi], edx),
                            _ => dynasm!(asm; mov QWORD [r8 + rsi], rdx),
                        }
                        dynasm!(asm
                            ; test r9, r9
                            ; jz =>after
                            ; lea rcx, [r10 + r10 + 1]
                            ; mov [r9 + r11 * 8], rcx
                        );
                    } else {
                        dynasm!(asm; mov r8, [r8 + table + 8]);
                        match c.op {
                            Op::Lb => dynasm!(asm; movsx rax, BYTE [r8 + rsi]),
                            Op::Lbu => dynasm!(asm; movzx eax, BYTE [r8 + rsi]),
                            Op::Lh => dynasm!(asm; movsx rax, WORD [r8 + rsi]),
                            Op::Lhu => dynasm!(asm; movzx eax, WORD [r8 + rsi]),
                            Op::Lw => dynasm!(asm; movsxd rax, DWORD [r8 + rsi]),
                            Op::Lwu => dynasm!(asm; mov eax, DWORD [r8 + rsi]),
                            Op::FloatLoad if fp_width == 2 => dynasm!(asm; mov eax, DWORD [r8 + rsi]),
                            _ => dynasm!(asm; mov rax, QWORD [r8 + rsi]),
                        }
                    }
                    dynasm!(asm
                        ; jmp =>after
                        ; =>slow
                        ; mov rdi,r13
                        ; mov rax, QWORD handler as *const () as i64
                        ; call rax
                        ; test rdx,rdx
                        ; jz =>bail
                        ; =>after
                    );
                    if c.op == Op::FloatLoad {
                        let dst = (((c.insn >> 7) & 31) * 8) as i32;
                        if fp_width == 2 {
                            dynasm!(asm; mov DWORD [r14+dst],eax; mov DWORD [r14+dst+4],-1);
                        } else {
                            dynasm!(asm; mov [r14+dst],rax);
                        }
                    }
                }
                Op::Addi => dynasm!(asm; add rax, DWORD imm),
                Op::Addiw => dynasm!(asm; add eax, DWORD imm; cdqe),
                Op::Auipc => {
                    let address = pc.wrapping_add(bytes).wrapping_add_signed(i64::from(imm)) as i64;
                    dynasm!(asm; mov rax,QWORD address);
                }
                Op::Sllw => dynasm!(asm; mov ecx,[r12+b]; shl eax,cl; cdqe),
                Op::Srlw => dynasm!(asm; mov ecx,[r12+b]; shr eax,cl; cdqe),
                Op::Sraw => dynasm!(asm; mov ecx,[r12+b]; sar eax,cl; cdqe),
                Op::Lui => dynasm!(asm; mov rax, QWORD i64::from(imm)),
                Op::Xori => dynasm!(asm; xor rax, DWORD imm),
                Op::Andi => dynasm!(asm; and rax, DWORD imm),
                Op::Ori => dynasm!(asm; or rax, DWORD imm),
                Op::Slli => dynasm!(asm; shl rax, BYTE imm as i8),
                Op::Srli => dynasm!(asm; shr rax, BYTE imm as i8),
                Op::Srai => dynasm!(asm; sar rax, BYTE imm as i8),
                Op::Slliw => dynasm!(asm; shl eax, BYTE imm as i8; cdqe),
                Op::Srliw => dynasm!(asm; shr eax, BYTE imm as i8; cdqe),
                Op::Sraiw => dynasm!(asm; sar eax, BYTE imm as i8; cdqe),
                Op::Add => dynasm!(asm; add rax,[r12 + b]),
                Op::Sub => dynasm!(asm; sub rax,[r12 + b]),
                Op::Addw => dynasm!(asm; add eax,[r12 + b]; cdqe),
                Op::Subw => dynasm!(asm; sub eax,[r12 + b]; cdqe),
                Op::Mul => dynasm!(asm; imul rax, [r12 + b]),
                Op::Mulw => dynasm!(asm; imul eax, [r12 + b]; cdqe),
                Op::Xor => dynasm!(asm; xor rax,[r12 + b]),
                Op::Or => dynasm!(asm; or rax,[r12 + b]),
                Op::And => dynasm!(asm; and rax,[r12 + b]),
                Op::Sll => dynasm!(asm; mov ecx,[r12 + b]; shl rax, cl),
                Op::Srl => dynasm!(asm; mov ecx,[r12 + b]; shr rax, cl),
                Op::Sra => dynasm!(asm; mov ecx,[r12 + b]; sar rax, cl),
                Op::Slti => dynasm!(asm; cmp rax, DWORD imm; setl al; movzx eax,al),
                Op::Sltiu => dynasm!(asm; cmp rax, DWORD imm; setb al; movzx eax,al),
                Op::Slt => dynasm!(asm; cmp rax,[r12 + b]; setl al; movzx eax,al),
                Op::Sltu => dynasm!(asm; cmp rax,[r12 + b]; setb al; movzx eax,al),
                _ => break,
            }
            if rd_num != 0 {
                dynasm!(asm; mov [r12 + rd],rax);
                previous = rd_num;
            } else {
                previous = 255;
            }

            bytes += if c.raw & 3 == 3 { 4 } else { 2 };
            let last = if c.raw & 3 == 3 && matches!(c.op, Op::Mul | Op::Mulw) {
                4
            } else {
                1
            };
            extra += last - 1;
            ends.push(InstructionEnd {
                bytes: u8::try_from(bytes).unwrap(),
                cycles: u8::try_from(ends.len() as u64 + 1 + extra).unwrap(),
                last_cycles: u8::try_from(last).unwrap(),
            });
        }
        if ends.len() < 3 {
            return None;
        }
        let count = ends.len() as i32;
        let fallthrough = pc.wrapping_add(bytes) as i64;
        dynasm!(asm; mov rdx, QWORD fallthrough);
        if let Some((branch, offset)) = branch {
            let left = i32::from(branch.rs1) * 8;
            if branch.op == Op::Jalr {
                let displacement = branch.imm;
                if branch.rd != 0 && branch.rd == branch.rs1 {
                    dynasm!(asm; mov rdx, r11);
                } else {
                    dynasm!(asm; mov rdx, [r12 + left]);
                }
                dynasm!(asm; add rdx, DWORD displacement; and rdx, -2);
            } else {
                let target = pc.wrapping_add(offset).wrapping_add_signed(i64::from(branch.imm)) as i64;
                if branch.op == Op::Jal {
                    dynasm!(asm; mov rdx, QWORD target);
                }
            }
        }
        dynasm!(asm; mov eax,DWORD count; jmp =>done);
        let first_line_span = ends
            .iter()
            .find(|end| u64::from(end.bytes) >= 64 - (pc & 63))
            .unwrap_or_else(|| ends.last().unwrap())
            .bytes;
        let budget = std::mem::offset_of!(Frame<'static>, loop_budget) as i32;
        let loops = std::mem::offset_of!(Frame<'static>, loops) as i32;
        let mut loop_retired = 0;
        for (label, n, target) in taken {
            dynasm!(asm; =>label);
            if loop_retired == 0 && target == pc as i64 && ends[n as usize - 1].bytes <= first_line_span {
                loop_retired = n as u8;
                dynasm!(asm
                    ; cmp QWORD [r13 + budget], 0
                    ; je >out
                    ; dec QWORD [r13 + budget]
                    ; inc QWORD [r13 + loops]
                    ; jmp =>body
                    ; out:
                );
            }
            dynasm!(asm; mov eax, DWORD n | TAKEN; mov rdx, QWORD target; jmp =>done);
        }
        for (label, n) in exits {
            // Resume at the first instruction whose callback declined the access or operation.
            let next = if n == 0 {
                pc
            } else {
                pc.wrapping_add(u64::from(ends[n as usize - 1].bytes))
            } as i64;
            dynasm!(asm; =>label; mov eax, DWORD n; mov rdx, QWORD next; jmp =>done);
        }
        dynasm!(asm
            ; =>done
            ; pop r14
            ; pop r13
            ; pop r12
            ; ret
        );
        Some(Self {
            uses_float: entries[..ends.len()].iter().any(|c| {
                matches!(
                    c.op,
                    Op::Float | Op::FloatCompareS | Op::FloatSignS | Op::FloatLoad | Op::FloatStore
                )
            }),
            code: arena.place(address, &asm.finalize().unwrap()),
            generation: arena.generation,
            // Blocks hold at most 32 instructions of at most four bytes and four cycles each.
            bytes: ends.last().unwrap().bytes,
            first_line_span,
            loop_retired,
            raw: entries[..ends.len()]
                .iter()
                .flat_map(|c| c.raw.to_le_bytes().into_iter().take(if c.raw & 3 == 3 { 4 } else { 2 }))
                .collect(),
            cycles: ends.last().unwrap().cycles,
            ends: ends.into_boxed_slice(),
        })
    }

    /// Memory at `address` still holds the instructions it was translated from.
    pub fn translates(&self, memory: &Ddr, address: u64) -> bool {
        let mut bytes = [0; 128];
        let bytes = &mut bytes[..self.raw.len()];
        memory.read_buffer(address, bytes).is_ok() && *bytes == *self.raw
    }

    /// Its code is still in the arena of this generation.
    #[inline]
    pub fn placed(&self, generation: u64) -> bool {
        self.generation == generation
    }
    pub fn len(&self) -> usize {
        self.ends.len()
    }
    pub fn cycles(&self) -> u64 {
        u64::from(self.cycles)
    }

    pub fn execute(
        &self,
        x: &mut [u64; 32],
        f: &mut [u64; 32],
        fcsr: &mut u8,
        memory: &Ddr,
        cache: Option<&CpuCache>,
        mapping: Option<&crate::riscv::registers::NativeMapping>,
        tlb: &mut super::tlb::HostTlb,
        loop_budget: u64,
    ) -> (BlockExit, u64) {
        let (tags, tag_mask) = cache.map_or((std::ptr::null(), 0), CpuCache::tags);
        let mut frame = Frame {
            mapping,
            memory,
            cache,
            ram_end: DRAM_BASE + memory.len() as u64,
            sticky_rne: *fcsr & 0xe1 == 1,
            floats: f,
            fcsr,
            tlb,
            tags,
            tag_mask,
            loop_budget,
            loops: 0,
        };
        // SAFETY: compile emits a SysV block into the executable arena, which its generation still holds.
        // Its prologue preserves callee-saved registers and aligns the stack for callbacks.
        // Generated register displacements are within the exclusively borrowed arrays.
        // Guest addresses are passed only to checked DDR accessors. Every exit returns
        // both the retired prefix length and its architectural successor, and unwinds the same three pushes.
        let run: unsafe extern "sysv64" fn(*mut u64, *mut Frame<'_>) -> BlockExit =
            unsafe { std::mem::transmute(self.code) };
        let exit = unsafe { run(x.as_mut_ptr(), &mut frame) };
        (exit, frame.loops)
    }
}
