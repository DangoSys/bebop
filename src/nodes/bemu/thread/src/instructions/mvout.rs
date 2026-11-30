//===- 16_mvout.rs - MVOUT instruction (bank to memory) --------------------===//

use crate::instructions::context::{ExecContext, Instruction};
use crate::instructions::decode::{pbank_group, rs1_b0, rs1_iter, xs2_mem_stride};

pub struct Mvout;

impl Instruction for Mvout {
    const FUNCT: u32 = 16;

    fn exec(xs1: u64, xs2: u64, ctx: &mut ExecContext) -> u64 {
        let bank_id = rs1_b0(xs1);
        let depth = rs1_iter(xs1);
        let (mem_addr, stride) = xs2_mem_stride(xs2);

        assert!(
            !generic::configs::is_shared_vbank(bank_id),
            "mvout: DDR DMA cannot access shared banks"
        );

        if depth == 0 {
            panic!("mvout: depth must be > 0");
        }

        if stride == 0 {
            panic!("mvout: stride must be > 0");
        }

        if !ctx.config(bank_id).allocated {
            panic!("mvout: bank {bank_id} not allocated");
        }

        let cols = ctx.config(bank_id).cols;
        let groups = cols.max(1) as usize;
        let geometry = crate::instructions::decode::DmaRows::decode(xs1, xs2, groups as u64);

        let transfer_rows = depth * geometry.groups;
        if geometry.groups > 1
            && stride == 1
            && !generic::trace::mtrace_enabled()
            && ctx.memory.contiguous_ddr_rows(mem_addr, transfer_rows, true) == transfer_rows
        {
            let mut bytes = vec![0; transfer_rows as usize * 16];
            for group in 0..groups {
                let p = pbank_group(ctx, bank_id, group as u64);
                let src = &ctx.banks[p][..depth as usize * 16];
                for (dest, source) in bytes.chunks_exact_mut(groups * 16).zip(src.chunks_exact(16)) {
                    dest[group * 16..group * 16 + 16].copy_from_slice(source);
                }
            }
            ctx.memory.write_buffer(mem_addr, &bytes);
            return 0;
        }
        if geometry.groups > 1 {
            // depth is virtual-bank rows (same contract as mvin groups>1).
            for i in 0..depth as usize {
                for group in 0..groups {
                    let p = pbank_group(ctx, bank_id, group as u64);
                    let bank_offset = i * 16;
                    if bank_offset + 16 > ctx.banks[p].len() {
                        panic!("mvout: bank range: bank_offset={bank_offset} line_bytes=16 depth={depth}");
                    }
                    let addr = geometry.source(i as u64, group as u64);
                    let bytes: [u8; 16] = ctx.banks[p][bank_offset..bank_offset + 16].try_into().unwrap();
                    ctx.memory.write_buffer(addr, &bytes);
                    generic::trace::mtrace(generic::trace::MTraceEvent {
                        is_write: false,
                        is_shared: generic::configs::is_shared_vbank(bank_id),
                        channel: 0,
                        hart_id: ctx.hart_id as u64,
                        rob_id: ctx.inst_id as u32,
                        vbank_id: bank_id as u32,
                        pbank_id: ctx.reported_physical_bank(bank_id, p),
                        group_id: group as u32,
                        addr: i as u32,
                        write_mask: 0,
                        data_lo: 0,
                        data_hi: 0,
                    });
                }
            }
        } else {
            let group = geometry.selected_group.unwrap_or(0);
            let p = pbank_group(ctx, bank_id, group);
            assert!(depth as usize <= ctx.banks[p].len() / 16, "DMA exceeds selected bank");
            let line_bytes = 16usize;
            if stride == 1 {
                ctx.memory
                    .write_buffer(mem_addr, &ctx.banks[p][..depth as usize * line_bytes]);
                if !generic::trace::mtrace_enabled() {
                    return 0;
                }
            }

            for i in 0..depth {
                let bank_offset = (i as usize) * line_bytes;
                if bank_offset + line_bytes > ctx.banks[p].len() {
                    panic!("mvout: bank range: bank_offset={bank_offset} line_bytes={line_bytes} depth={depth}");
                }
                let addr = geometry.source(i, 0);
                if stride != 1 {
                    let bytes: [u8; 16] = ctx.banks[p][bank_offset..bank_offset + 16].try_into().unwrap();
                    ctx.memory.write_buffer(addr, &bytes);
                }
                generic::trace::mtrace(generic::trace::MTraceEvent {
                    is_write: false,
                    is_shared: generic::configs::is_shared_vbank(bank_id),
                    channel: 0,
                    hart_id: ctx.hart_id as u64,
                    rob_id: ctx.inst_id as u32,
                    vbank_id: bank_id as u32,
                    pbank_id: ctx.reported_physical_bank(bank_id, p),
                    group_id: group as u32,
                    addr: i as u32,
                    write_mask: 0,
                    data_lo: 0,
                    data_hi: 0,
                });
            }
        }
        0
    }

    fn latency(_xs1: u64, _xs2: u64, _ctx: &ExecContext) -> u64 {
        0
    }

    fn transfer(xs1: u64, xs2: u64, ctx: &ExecContext) -> Option<generic::guest::Transfer> {
        Some(ctx.memory.transfer(
            rs1_iter(xs1) * crate::instructions::decode::DmaRows::decode(xs1, xs2, ctx.config(rs1_b0(xs1)).cols).groups,
            true,
        ))
    }
}
