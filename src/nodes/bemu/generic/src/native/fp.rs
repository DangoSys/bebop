//! Floating-point operations in a translated instruction block. The exact
//! software path handles exceptional values and the guest rounding modes.
use super::frame::{float, Frame};
use crate::riscv::decoded::{Decoded, Op};
use super::block::Assembler;
use dynasmrt::{dynasm, DynamicLabel, DynasmApi, DynasmLabelApi};

pub(super) fn emit(asm: &mut Assembler, c: Decoded, retired: usize, exits: &mut Vec<(DynamicLabel, i32)>) {
    let a = i32::from(c.rs1) * 8;
    let b = i32::from(c.rs2) * 8;
    let sticky = std::mem::offset_of!(Frame<'static>, sticky_rne) as i32;
    let bail = asm.new_dynamic_label();
    exits.push((bail, retired as i32));
    let opcode = c.insn as i32;
    let slow = asm.new_dynamic_label();
    let resume = asm.new_dynamic_label();
    let freg = (((c.insn >> 7) & 31) * 8) as i32;
    let funct = (c.insn >> 12) & 7;
    let fop = c.insn >> 25;
    if c.insn & 127 == 0x53 && matches!(fop, 0x70 | 0x71 | 0x78 | 0x79) && funct == 0 && c.rs2 == 0 {
        if fop == 0x70 {
            dynasm!(asm; movsxd rax,DWORD [r14+a]);
        } else if fop == 0x71 {
            dynasm!(asm; mov rax,[r14+a]);
        } else if fop == 0x79 {
            dynasm!(asm; mov [r14+freg],rax);
        } else {
            dynasm!(asm; mov DWORD [r14+freg],eax; mov DWORD [r14+freg+4],-1);
        }
        dynasm!(asm; jmp =>resume);
    }
    let op = c.insn & 127;
    // A boxed finite single widens exactly under every supported rounding mode.
    if op == 0x53 && fop == 0x21 && c.rs2 == 0 && matches!(funct, 0..=4 | 7) {
        // A reserved dynamic rounding mode still traps in the interpreter.
        if funct == 7 {
            dynasm!(asm; cmp BYTE [r13+sticky],0; je =>slow);
        }
        dynasm!(asm
            ; cmp DWORD [r14+a+4],-1
            ; jne =>slow
            ; mov eax,[r14+a]
            ; and eax,0x7fffffff
            ; cmp eax,0x7f800000
            ; jae =>slow
            ; cvtss2sd xmm0,[r14+a]
            ; movsd [r14+freg],xmm0
            ; jmp =>resume
        );
    }
    let fused = matches!(op, 0x43 | 0x47 | 0x4b | 0x4f) && fop & 3 <= 1 && cfg!(target_feature = "fma");
    let double_op = op == 0x53 && matches!(fop, 1 | 5 | 9 | 13);
    let narrow = op == 0x53 && fop == 0x20 && c.rs2 == 1;
    if matches!(funct, 0 | 7) && (fused || double_op || narrow) {
        dynasm!(asm; cmp BYTE [r13+sticky],0; je =>slow);
        let single = fused && fop & 3 == 0;
        let third = ((c.insn >> 27) * 8) as i32;
        if single {
            dynasm!(asm
                ; cmp DWORD [r14+a+4],-1
                ; jne =>slow
                ; cmp DWORD [r14+b+4],-1
                ; jne =>slow
                ; cmp DWORD [r14+third+4],-1
                ; jne =>slow
                ; movss xmm0,[r14+a]
                ; movss xmm1,[r14+b]
            );
        } else {
            dynasm!(asm; movsd xmm0,[r14+a]);
        }
        if fused {
            if single {
                match op {
                    0x43 => dynasm!(asm; vfmadd213ss xmm0,xmm1,[r14+third]),
                    0x47 => dynasm!(asm; vfmsub213ss xmm0,xmm1,[r14+third]),
                    0x4b => dynasm!(asm; vfnmadd213ss xmm0,xmm1,[r14+third]),
                    _ => dynasm!(asm; vfnmsub213ss xmm0,xmm1,[r14+third]),
                }
            } else {
                dynasm!(asm; movsd xmm1,[r14+b]);
                match op {
                    0x43 => dynasm!(asm; vfmadd213sd xmm0,xmm1,[r14+third]),
                    0x47 => dynasm!(asm; vfmsub213sd xmm0,xmm1,[r14+third]),
                    0x4b => dynasm!(asm; vfnmadd213sd xmm0,xmm1,[r14+third]),
                    _ => dynasm!(asm; vfnmsub213sd xmm0,xmm1,[r14+third]),
                }
            }
        } else if narrow {
            dynasm!(asm; cvtsd2ss xmm0,xmm0);
        } else {
            match fop {
                1 => dynasm!(asm; addsd xmm0,[r14+b]),
                5 => dynasm!(asm; subsd xmm0,[r14+b]),
                9 => dynasm!(asm; mulsd xmm0,[r14+b]),
                _ => dynasm!(asm; divsd xmm0,[r14+b]),
            }
        }
        // Sticky NX makes interior results safe. For zero also prove that
        // the exact operation is zero, so there cannot be an underflow.
        let store = asm.new_dynamic_label();
        let normal = asm.new_dynamic_label();
        if single || narrow {
            dynasm!(asm; movd eax,xmm0; and eax,0x7fffffff; jnz =>normal);
            if single {
                dynasm!(asm
                    ; test DWORD [r14+third],0x7fffffff
                    ; jnz =>slow
                    ; test DWORD [r14+a],0x7fffffff
                    ; jz =>store
                    ; test DWORD [r14+b],0x7fffffff
                    ; jnz =>slow
                    ; jmp =>store
                );
            } else {
                dynasm!(asm
                    ; mov rcx,[r14+a]
                    ; shl rcx,1
                    ; jnz =>slow
                    ; jmp =>store
                );
            }
            dynasm!(asm
                ; =>normal
                ; sub eax,0x00800001
                ; cmp eax,0x7efffffe
                ; jae =>slow
                ; =>store
                ; movss [r14+freg],xmm0
                ; mov DWORD [r14+freg+4],-1
                ; jmp =>resume
            );
        } else {
            dynasm!(asm; movq rax,xmm0; shl rax,1; jnz =>normal);
            if fused {
                dynasm!(asm; mov rcx,[r14+third]; shl rcx,1; jnz =>slow);
            }
            if fused || fop == 9 {
                dynasm!(asm
                    ; mov rcx,[r14+a]
                    ; shl rcx,1
                    ; jz =>store
                    ; mov rcx,[r14+b]
                    ; shl rcx,1
                    ; jnz =>slow
                );
            } else if fop == 13 {
                dynasm!(asm; mov rcx,[r14+a]; shl rcx,1; jnz =>slow);
            }
            dynasm!(asm
                ; jmp =>store
                ; =>normal
                ; shr rax,53
                ; sub eax,2
                ; cmp eax,2044
                ; jae =>slow
                ; =>store
                ; movsd [r14+freg],xmm0
                ; jmp =>resume
            );
        }
    }
    if c.op == Op::FloatSignS
        || c.op == Op::FloatCompareS
        || (c.insn & 127 == 0x53 && matches!(fop, 0 | 4 | 8 | 12 | 20))
    {
        dynasm!(asm
            ; cmp DWORD [r14+a+4],-1
            ; jne =>slow
            ; cmp DWORD [r14+b+4],-1
            ; jne =>slow
        );
        if c.op == Op::FloatSignS {
            dynasm!(asm; mov eax,[r14+a]; mov ecx,[r14+b]);
            match funct {
                1 => dynasm!(asm; not ecx),
                2 => dynasm!(asm; xor ecx,eax),
                _ => {}
            }
            dynasm!(asm
                ; and eax,0x7fffffff
                ; and ecx,i32::MIN
                ; or eax,ecx
                ; mov [r14+freg],eax
                ; mov DWORD [r14+freg+4],-1
                ; jmp =>resume
            );
        } else if c.op == Op::FloatCompareS {
            dynasm!(asm; movss xmm0,[r14+a]; ucomiss xmm0,[r14+b]; jp =>slow);
            match funct {
                0 => dynasm!(asm; setbe al),
                1 => dynasm!(asm; setb al),
                _ => dynasm!(asm; sete al),
            }
            dynasm!(asm; movzx eax,al; jmp =>resume);
        } else if fop == 20 && funct <= 1 {
            dynasm!(asm
                ; movss xmm0,[r14+a]
                ; movss xmm1,[r14+b]
                ; ucomiss xmm0,xmm1
                ; jp =>slow
                ; je =>slow
            );
            if funct == 0 {
                dynasm!(asm; minss xmm0,xmm1);
            } else {
                dynasm!(asm; maxss xmm0,xmm1);
            }
            dynasm!(asm; movss [r14+freg],xmm0; mov DWORD [r14+freg+4],-1; jmp =>resume);
        } else if matches!(fop, 0 | 4 | 8 | 12) && matches!(funct, 0 | 7) {
            dynasm!(asm; cmp BYTE [r13+sticky],0; je =>slow; movss xmm0,[r14+a]);
            match fop {
                0 => dynasm!(asm; addss xmm0,[r14+b]),
                4 => dynasm!(asm; subss xmm0,[r14+b]),
                8 => dynasm!(asm; mulss xmm0,[r14+b]),
                _ => dynasm!(asm; divss xmm0,[r14+b]),
            }
            let store = asm.new_dynamic_label();
            let nonzero = asm.new_dynamic_label();
            dynasm!(asm; movd eax,xmm0; and eax,0x7fffffff; jnz =>nonzero);
            if fop == 8 {
                dynasm!(asm
                    ; test DWORD [r14+a],0x7fffffff
                    ; jz =>store
                    ; test DWORD [r14+b],0x7fffffff
                    ; jnz =>slow
                );
            } else if fop == 12 {
                dynasm!(asm; test DWORD [r14+a],0x7fffffff; jnz =>slow);
            }
            dynasm!(asm
                ; jmp =>store
                ; =>nonzero
                ; sub eax,0x00800001
                ; cmp eax,0x7efffffe
                ; jae =>slow
                ; =>store
                ; movss [r14+freg],xmm0
                ; mov DWORD [r14+freg+4],-1
                ; jmp =>resume
            );
        }
    }
    dynasm!(asm
        ; =>slow
        ; mov rdx,[r12 + a]
        ; mov rdi,r13
        ; mov esi,DWORD opcode
        ; mov rax,QWORD float as *const () as i64
        ; call rax
        ; test rdx,rdx
        ; jz =>bail
        ; =>resume
    );
}
