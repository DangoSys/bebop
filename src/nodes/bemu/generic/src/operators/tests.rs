use super::{Engine, Memory, MemoryError};

fn engine(fp64: bool) -> Engine {
    let mut config = crate::configs::GpDomainConfig::default();
    config.lane_number = 4;
    config.v_len = 128;
    config.e_len = 64;
    config.i_buf_words = 64;
    config.memory_ports = 4;
    config.enable = Some(true);
    config.fp64 = Some(fp64);
    Engine::new(&config, 16384, None)
}

struct TestMemory {
    value: u64,
    reads: usize,
    writes: usize,
}

#[test]
fn reloading_an_instruction_buffer_updates_its_dispatch_and_timing() {
    let mut engine = engine(false);
    let mut memory = TestMemory {
        value: 0,
        reads: 0,
        writes: 0,
    };
    let add = 0x00150193u32.to_le_bytes(); // addi x3, x10, 1
    let div = 0x02b551b3u32.to_le_bytes(); // divu x3, x10, x11
    engine.load_program(0, &add);
    engine.load_program(1, &div);
    for (buffer, divisor, value, cycles) in [(0, 2, 13, 3), (1, 2, 6, 69), (1, 0, u64::MAX, 5)] {
        engine
            .run(buffer, 0, 4, [12, divisor, 0, 0, 0, 0, 0, 0], 0, &mut memory)
            .unwrap();
        assert_eq!((engine.x[3], engine.cycles), (value, cycles));
    }
    engine.release_program(0);
    assert!(engine.run(0, 0, 4, [0; 8], 0, &mut memory).is_err());
    engine.load_program(0, &add);
    engine.run(0, 0, 4, [0; 8], 0, &mut memory).unwrap();
    assert_eq!((engine.x[3], engine.cycles), (1, 3));
    engine.load_program(0, &div);
    engine.run(0, 0, 4, [12, 2, 0, 0, 0, 0, 0, 0], 0, &mut memory).unwrap();
    assert_eq!((engine.x[3], engine.cycles), (6, 69));
}

impl Memory for TestMemory {
    fn read(&mut self, address: u64, _bytes: usize) -> Result<u64, MemoryError> {
        assert_eq!(address, 0);
        self.reads += 1;
        Ok(self.value)
    }

    fn write(&mut self, address: u64, _bytes: usize, value: u64) -> Result<(), MemoryError> {
        assert_eq!(address, 0);
        self.writes += 1;
        self.value = value;
        Ok(())
    }

    fn ball_command(&mut self, _funct7: u32, _rs1: u64, _rs2: u64, _elapsed: u64) -> Result<(u64, u64), MemoryError> {
        panic!("Unexpected Ball command")
    }
}

#[test]
fn fp32_policy_keeps_integer64_and_single_conversions() {
    let mut e = engine(false);
    e.f[1] = 0xffffffff3f800000;
    e.f[2] = 0xffffffff40000000;
    e.instruction = (2 << 20) | (1 << 15) | (3 << 7) | 0x53; // fadd.s
    e.scalar_float().unwrap();
    assert_eq!(e.f[3], 0xffffffff40400000);
    assert_eq!(e.fcsr, 0);

    e.x[12] = 0x7fa54321;
    e.instruction = 0xf00607d3; // fmv.w.x f15,x12 (Goban model workloads)
    e.scalar_float().unwrap();
    assert_eq!(e.f[15], 0xffffffff7fa54321);
    e.f[1] = 0x81234567;
    e.instruction = (0x70 << 25) | (1 << 15) | (3 << 7) | 0x53;
    e.scalar_float().unwrap();
    assert_eq!(e.x[3], 0xffffffff81234567);
    e.x[1] = 1 << 40;
    e.instruction = (0x68 << 25) | (2 << 20) | (1 << 15) | (3 << 7) | 0x53; // fcvt.s.l
    e.scalar_float().unwrap();
    assert_eq!(e.f[3], 0xffffffff53800000);
    e.instruction = (0x60 << 25) | (2 << 20) | (2 << 15) | (3 << 7) | 0x53; // fcvt.l.s
    e.scalar_float().unwrap();
    assert_eq!(e.x[3], 2);

    let mut memory = TestMemory {
        value: 0x123456789abcdef0,
        reads: 0,
        writes: 0,
    };
    e.x[1] = 0;
    e.instruction = (1 << 15) | (3 << 12) | (3 << 7) | 0x03; // ld
    e.scalar_execute(&mut memory).unwrap();
    assert_eq!(e.x[3], memory.value);
    e.x[2] = 0xfedcba9876543210;
    e.instruction = (2 << 20) | (1 << 15) | (3 << 12) | 0x23; // sd
    e.scalar_execute(&mut memory).unwrap();
    assert_eq!(memory.value, e.x[2]);
}

#[test]
fn fp32_policy_rejects_double_arithmetic_moves_conversion_and_memory() {
    let mut e = engine(false);
    for instruction in [
        (1 << 25) | 0x53,                // fadd.d
        (9 << 25) | 0x53,                // fmul.d
        (0x0d << 25) | 0x53,             // fdiv.d
        (0x2d << 25) | 0x53,             // fsqrt.d
        (0x71 << 25) | 0x53,             // fmv.x.d
        (0x79 << 25) | 0x53,             // fmv.d.x
        (0x20 << 25) | (1 << 20) | 0x53, // fcvt.s.d
        (0x21 << 25) | 0x53,             // fcvt.d.s
        (1 << 25) | 0x43,                // fmadd.d
    ] {
        e.instruction = instruction;
        assert_eq!(e.scalar_float().unwrap_err().cause, 2, "instruction={instruction:08x}");
    }
    let mut memory = TestMemory {
        value: 0,
        reads: 0,
        writes: 0,
    };
    for instruction in [(3 << 12) | 0x07, (3 << 12) | 0x27] {
        // fld/fsd
        e.instruction = instruction;
        assert_eq!(e.scalar_execute(&mut memory).unwrap_err().cause, 2);
    }
    assert_eq!((memory.reads, memory.writes), (0, 0));
}

#[test]
fn fp64_policy_preserves_double_arithmetic_and_loads() {
    let mut e = engine(true);
    e.f[1] = 1.0f64.to_bits();
    e.f[2] = 2.0f64.to_bits();
    e.instruction = (1 << 25) | (2 << 20) | (1 << 15) | (3 << 7) | 0x53;
    e.scalar_float().unwrap();
    assert_eq!(e.f[3], 3.0f64.to_bits());
    let mut memory = TestMemory {
        value: 4.0f64.to_bits(),
        reads: 0,
        writes: 0,
    };
    e.instruction = (3 << 12) | (3 << 7) | 0x07;
    e.scalar_execute(&mut memory).unwrap();
    assert_eq!(e.f[3], memory.value);
}

#[test]
#[should_panic(expected = "explicit GP FP64 policy")]
fn missing_fp64_policy_is_an_error() {
    let mut config = crate::configs::GpDomainConfig::default();
    config.lane_number = 4;
    config.v_len = 128;
    config.e_len = 64;
    config.i_buf_words = 64;
    Engine::new(&config, 16384, None);
}

#[test]
fn vector_float_reductions_preserve_order_mask_and_flags() {
    use rustc_apfloat::{ieee::Single, Float, Round, Status};
    let mut engine = engine(false);
    let values = [
        0x00800000, 0x80000000, 0x7f801111, 0x7fc01234, 0x3f800000, 0x33800000, 0xbf800000, 0x7f7fffff,
    ];
    for case in 0..values.len() {
        for op in [3u32, 7] {
            for masked in [false, true] {
                for frm in [0u8, 1, 2, 3, 4] {
                    let rm = [
                        Round::NearestTiesToEven,
                        Round::TowardZero,
                        Round::TowardNegative,
                        Round::TowardPositive,
                        Round::NearestTiesToAway,
                    ][frm as usize];
                    let mut flags = Status::OK;
                    let mut accum = values[case];
                    engine.vector.vtype = 2 << 3;
                    engine.vector.vl = 4;
                    engine.vector.write(1, 0, 32, accum);
                    for index in 0..4 {
                        let bits = values[(case + index + 1) % values.len()];
                        engine.vector.write(2, index, 32, bits);
                        engine.vector.write_mask(0, index, index != 1);
                        if masked && index == 1 {
                            continue;
                        }
                        let a = Single::from_bits(accum.into());
                        let b = Single::from_bits(bits.into());
                        let result = if op == 3 {
                            a.add_r(b, rm)
                        } else {
                            let status = if a.is_signaling() || b.is_signaling() {
                                Status::INVALID_OP
                            } else {
                                Status::OK
                            };
                            status.and(if a.is_nan() {
                                b
                            } else if b.is_nan() {
                                a
                            } else {
                                a.maximum(b)
                            })
                        };
                        flags |= result.status;
                        accum = if result.value.is_nan() {
                            0x7fc00000
                        } else {
                            result.value.to_bits() as u64
                        };
                    }
                    let initial = (frm << 5) | (case as u8 & 1);
                    engine.fcsr = initial;
                    engine.instruction =
                        (op << 26) | (u32::from(!masked) << 25) | (2 << 20) | (1 << 15) | (1 << 12) | (3 << 7) | 0x57;
                    engine.vector_execute().unwrap();
                    assert_eq!(engine.vector.read(3, 0, 32), accum);
                    let expected = initial
                        | (u8::from(flags.contains(Status::INVALID_OP)) << 4)
                        | (u8::from(flags.contains(Status::OVERFLOW)) << 2)
                        | (u8::from(flags.contains(Status::UNDERFLOW)) << 1)
                        | u8::from(flags.contains(Status::INEXACT));
                    assert_eq!(engine.fcsr, expected);
                }
            }
        }
    }
}

#[test]
fn contiguous_vector_access_matches_lane_faults_and_restarts() {
    use super::operator_memory::{OperatorMemory, CONSTANT_BASE, STACK_BASE, STACK_END};
    struct Region {
        data: Vec<u8>,
        spans: bool,
        writable: bool,
        limit: usize,
        used: usize,
    }
    impl Memory for Region {
        fn read(&mut self, a: u64, n: usize) -> Result<u64, MemoryError> {
            let mut bytes = [0; 8];
            let src = self.data[..self.limit]
                .get(a as usize..a as usize + n)
                .ok_or(MemoryError)?;
            bytes[..n].copy_from_slice(src);
            Ok(u64::from_le_bytes(bytes))
        }
        fn write(&mut self, a: u64, n: usize, v: u64) -> Result<(), MemoryError> {
            if !self.writable {
                return Err(MemoryError);
            }
            self.data[..self.limit]
                .get_mut(a as usize..a as usize + n)
                .ok_or(MemoryError)?
                .copy_from_slice(&v.to_le_bytes()[..n]);
            Ok(())
        }
        fn read_span(&mut self, a: u64, n: usize) -> Option<&[u8]> {
            if !self.spans {
                return None;
            }
            let data = self.data[..self.limit].get(a as usize..a as usize + n)?;
            self.used += 1;
            Some(data)
        }
        fn write_span(&mut self, a: u64, n: usize) -> Option<&mut [u8]> {
            if !self.spans || !self.writable {
                return None;
            }
            let data = self.data[..self.limit].get_mut(a as usize..a as usize + n)?;
            self.used += 1;
            Some(data)
        }
        fn ball_command(&mut self, _: u32, _: u64, _: u64, _: u64) -> Result<(u64, u64), MemoryError> {
            unreachable!()
        }
    }
    for width in [0u32, 5, 6, 7] {
        for store in [false, true] {
            for whole in [false, true] {
                for masked in [false, true] {
                    for start in [0, 1, 9, 96] {
                        for limit in [11, 32, 256] {
                            for writable in [false, true] {
                                let run = |spans| {
                                    let mut e = engine(true);
                                    e.vector.vtype = 0;
                                    e.vector.vl = 16;
                                    e.vector.vstart = start;
                                    e.vector
                                        .registers
                                        .iter_mut()
                                        .enumerate()
                                        .for_each(|(i, b)| *b = (i * 17 + 5) as u8);
                                    e.x[1] = 1;
                                    e.instruction = (u32::from(!masked) << 25)
                                        | (if whole { 8 << 20 } else { 0 })
                                        | (1 << 15)
                                        | (width << 12)
                                        | (8 << 7)
                                        | if store { 39 } else { 7 };
                                    let mut r = Region {
                                        data: (0..256).map(|i| i as u8).collect(),
                                        spans,
                                        writable,
                                        limit,
                                        used: 0,
                                    };
                                    let result = e.vector_memory(&mut r);
                                    (result, e.vector.vstart, e.vector.registers, r.data, r.used)
                                };
                                let (r, vstart, regs, bytes, _) = run(false);
                                let (rr, ss, vv, bb, used) = run(true);
                                assert_eq!((r, vstart, regs, bytes), (rr, ss, vv, bb));
                                if width == 0 && !masked && start == 0 && limit == 256 && (!store || writable) {
                                    assert_eq!(used, 1);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    for (base, first, offsets, masked) in [
        (0, 0, [0, 4, 8, 12, 16, 20, 24, 28], false),
        (0, 0, [0, 4, 8, 12, 0, 4, 8, 12], false),
        (0, 0, [0, 4, 8, 12, 120, 124, 128, 132], false),
        (0, 1, [0, 4, 8, 12, 1, 7, 16, 0], false),
        (0, 0, [0, 4, 8, 12, 128, 7, 16, 0], true),
        (u64::MAX - 7, 0, [8, 12, 16, 20, 24, 28, 32, 36], false),
    ] {
        let scatter = |spans| {
            let mut e = engine(true);
            e.vector.vtype = (2 << 3) | 2;
            e.vector.vl = 8;
            e.vector.vstart = first;
            e.x[1] = base;
            for (i, &off) in offsets.iter().enumerate() {
                e.vector.write(8, i, 64, off);
                e.vector.write(16, i, 32, 0x33334444u64 * i as u64);
            }
            e.vector.registers[0] = 0x2f;
            e.instruction =
                (3 << 26) | (u32::from(!masked) << 25) | (8 << 20) | (1 << 15) | (7 << 12) | (16 << 7) | 0x27;
            let mut r = Region {
                data: vec![0x5a; 128],
                spans,
                writable: true,
                limit: 128,
                used: 0,
            };
            let result = e.vector_memory(&mut r);
            if spans && !masked && base == 0 && first == 0 {
                assert!(r.used > 0);
            }
            (result, e.vector.vstart, r.data)
        };
        assert_eq!(scatter(true), scatter(false));
    }
    let mut r = Region {
        data: vec![0; 32],
        spans: true,
        writable: true,
        limit: 32,
        used: 0,
    };
    let mut mem = OperatorMemory::new(&mut r, &[1, 2, 3, 4]);
    assert_eq!(mem.read_span(CONSTANT_BASE + 1, 3), Some(&[2, 3, 4][..]));
    assert!(mem.read_span(CONSTANT_BASE + 1, 4).is_none());
    assert!(mem.write_span(CONSTANT_BASE, 4).is_none());
    mem.write_span(STACK_BASE, 4).unwrap().copy_from_slice(&[9, 8, 7, 6]);
    assert_eq!(mem.read(STACK_BASE, 4), Ok(0x06070809));
    assert!(mem.write_span(STACK_END - 1, 2).is_none());
}

#[test]
fn wide_fp32_matches_single_lane_steps_and_flags() {
    let make = || {
        let mut config = crate::configs::GpDomainConfig::default();
        config.lane_number = 4;
        config.v_len = 1024;
        config.e_len = 64;
        config.i_buf_words = 64;
        config.memory_ports = 4;
        config.enable = Some(true);
        config.fp64 = Some(false);
        Engine::new(&config, 16384, None)
    };
    let (mut wide, mut scalar) = (make(), make());
    let mut state = 0x124789abu32;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state
    };
    let special = [
        0u32, 0x80000000, 1, 0x80000001, 0x007fffff, 0x00800000, 0x00800001, 0x7f7fffff, 0x7f800000, 0xff800000,
        0x7f800111, 0x7fc03456, 0x3f800000, 0xbf800000,
    ];
    for op in [0, 2, 32, 33, 36, 39, 40, 44] {
        for kind in [1, 5] {
            for masked in [true, false] {
                for case in 0..56 {
                    let vd = [3, 2, 1][case % 3];
                    let start = [0, 8, 1, 40, 0, 7, 0][case % 7];
                    let vl = [16, 17, 31, 32, 23][case % 5];
                    for i in 0..32 {
                        for r in 1..=3 {
                            let raw = next();
                            let val = match case % 4 {
                                0 => special[(raw as usize) % special.len()],
                                1 => raw,
                                2 => 0x3f000000 | (raw & 0x807fffff),
                                _ => {
                                    if i % 13 == 0 {
                                        special[i % special.len()]
                                    } else {
                                        0x3f000000 | (raw & 0x807fffff)
                                    }
                                }
                            };
                            wide.vector.write(r, i, 32, u64::from(val));
                        }
                        wide.vector.write_mask(0, i, (next() & 3) != 0);
                    }
                    wide.f[1] = if case % 5 == 0 {
                        1
                    } else {
                        0xffffffff00000000 | u64::from(0x3f000000 | next() & 0x807fffff)
                    };
                    wide.vector.vtype = 2 << 3;
                    wide.vector.vl = vl;
                    wide.vector.vstart = start;
                    wide.instruction = (op << 26)
                        | (u32::from(!masked) << 25)
                        | (2 << 20)
                        | (1 << 15)
                        | (kind << 12)
                        | ((vd as u32) << 7)
                        | 0x57;
                    wide.fcsr = [1, 0, 0x11, 1, 1, 0x21, 1][case % 7];
                    scalar.f = wide.f;
                    scalar.instruction = wide.instruction;
                    scalar.fcsr = wide.fcsr;
                    scalar.vector.vtype = wide.vector.vtype;
                    scalar.vector.registers.copy_from_slice(&wide.vector.registers);
                    wide.vector_float().unwrap();
                    for i in start..vl {
                        scalar.vector.vstart = i;
                        scalar.vector.vl = i + 1;
                        scalar.vector_float().unwrap();
                    }
                    assert_eq!(
                        wide.vector.registers, scalar.vector.registers,
                        "op={op} case={case} kind={kind} masked={masked}"
                    );
                    assert_eq!(
                        wide.fcsr, scalar.fcsr,
                        "op={op} case={case} kind={kind} masked={masked}"
                    );
                }
            }
        }
    }
}

#[test]
fn dominant_f64_addend_preserves_fused_rounding_and_flags() {
    use rustc_apfloat::{ieee::Double, Float, Round};
    let round = Round::NearestTiesToEven;
    let mut seed = 0x31fb_de92_4167u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let fraction = (1u64 << 52) - 1;
    for shift in [74, 75, 100, 104, 105, 106, 108, 172] {
        for i in 0..512 {
            // Powers of two include exact sums and halfway ties on both sides of a binade.
            let mut operand = |exponent, sign| {
                let mantissa = if i < 8 { 0 } else { next() & fraction };
                (sign << 63) | (((exponent + 1023i32) as u64) << 52) | mantissa
            };
            let a = operand(-25, i & 1u64);
            let b = operand(15, (i >> 1) & 1);
            let c = operand(shift - 62, (i >> 2) & 1);
            let actual = super::float::fast_double(a, b, c, 16, round).unwrap();
            let expected = Double::from_bits(a.into()).mul_add_r(
                Double::from_bits(b.into()),
                Double::from_bits(c.into()),
                round,
            );
            assert_eq!((actual.value, actual.status), (expected.value.to_bits() as u64, expected.status));
        }
    }
}

#[test]
fn fp32_vector_comparisons_and_signs_match_single_lane_execution() {
    let samples = [
        0u32, 0x80000000, 1, 0x80000001, 0x7f800000, 0xff800000, 0x7f800001, 0xffc33211, 0x7f7fffff, 0xff7fffff,
    ];
    let mut whole = engine(true);
    let mut single = engine(true);
    for op in [8, 9, 10, 0x18, 0x19, 0x1b, 0x1c, 0x1d, 0x1f] {
        for kind in [1, 5] {
            for (vd, start, masked) in [
                (24, 0, false),
                (24, 8, true),
                (8, 0, false),
                (16, 1, true),
                (0, 0, false),
            ] {
                for (i, word) in whole.vector.registers.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    *word = samples[i % samples.len()].to_le_bytes();
                }
                whole.vector.registers[..4].copy_from_slice(&0xa6bca1f3u32.to_le_bytes());
                single.vector.registers.copy_from_slice(&whole.vector.registers);
                for e in [&mut whole, &mut single] {
                    e.vector.vtype = (2 << 3) | 3; // e32, LMUL=8, 32 lanes
                    e.f[16] = 0xffffffff80000000;
                    e.fcsr = 1;
                    e.instruction = (op << 26)
                        | (u32::from(!masked) << 25)
                        | (8 << 20)
                        | (16 << 15)
                        | (kind << 12)
                        | (vd << 7)
                        | 0x57;
                }
                whole.vector.vstart = start;
                whole.vector.vl = 31;
                whole.vector_float().unwrap();
                for i in start..whole.vector.vl {
                    single.vector.vstart = i;
                    single.vector.vl = i + 1;
                    single.vector_float().unwrap();
                }
                assert_eq!(
                    whole.vector.registers, single.vector.registers,
                    "op {op}, vd {vd}, start {start}"
                );
                assert_eq!(whole.fcsr, single.fcsr, "op {op}, vd {vd}, start {start}");
            }
        }
    }
}

#[test]
fn scalar_gather_broadcast_preserves_inactive_lanes_and_snapshots_its_source() {
    let mut e = engine(true);
    for (sew, bits) in [(0, 8), (1, 16), (2, 32), (3, 64)] {
        e.vector.vtype = (sew << 3) | 2;
        let capacity = e.vector.vlmax();
        for kind in [3, 4] {
            for masked in [false, true] {
                for (vd, start, selected) in [(4, 0, 1), (8, 1, 3), (8, 0, capacity), (4, capacity, 0)] {
                    for (i, byte) in e.vector.registers.iter_mut().enumerate() {
                        *byte = (i as u8).wrapping_mul(29).wrapping_add(0x53);
                    }
                    let rs1 = if kind == 3 { selected.min(31) } else { 1 };
                    e.x[1] = selected as u64;
                    let index = if kind == 3 { rs1 } else { selected };
                    e.vector.vl = capacity - 1;
                    e.vector.vstart = start;
                    let value = if index < capacity {
                        e.vector.read(4, index, bits)
                    } else {
                        0
                    };
                    let mut expected = e.vector.registers.clone();
                    for lane in start..e.vector.vl {
                        if !masked || e.vector.mask(0, lane) {
                            let offset = vd * e.vector.vlen / 8 + lane * bits / 8;
                            expected[offset..offset + bits / 8].copy_from_slice(&value.to_le_bytes()[..bits / 8]);
                        }
                    }
                    e.instruction = (12 << 26)
                        | (u32::from(!masked) << 25)
                        | (4 << 20)
                        | ((rs1 as u32) << 15)
                        | (kind << 12)
                        | ((vd as u32) << 7)
                        | 0x57;
                    e.vector_integer().unwrap();
                    assert_eq!(
                        e.vector.registers, expected,
                        "bits={bits} kind={kind} start={start} index={index}"
                    );
                }
            }
        }
    }
}

#[test]
fn vector_merge_preserves_masked_source_selection_and_undisturbed_tails() {
    let mut e = engine(true);
    e.vector.vtype = (2 << 3) | 3; // e32, LMUL=8
    for kind in [0, 3, 4] {
        for (vd, vs2, rs1, masked) in [
            (8, 8, 16, true),
            (16, 8, 16, true),
            (24, 8, 16, true),
            (0, 0, 16, false),
        ] {
            for (start, end) in [(0, 32), (8, 29), (1, 25), (31, 16)] {
                for (i, word) in e.vector.registers.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    *word = (0xfadb7211u32.wrapping_mul(i as u32)).to_le_bytes();
                }
                e.vector.registers[..4].copy_from_slice(&0xc783199du32.to_le_bytes());
                e.x[rs1] = 0x12345678abcd5678;
                e.vector.vstart = start;
                e.vector.vl = end;
                let mut expected = e.vector.registers.clone();
                for lane in start..end {
                    let val = if masked && !e.vector.mask(0, lane) {
                        e.vector.read(vs2, lane, 32)
                    } else {
                        match kind {
                            0 => e.vector.read(rs1, lane, 32),
                            3 => ((rs1 as i64) << 59 >> 59) as u64,
                            4 => e.x[rs1],
                            _ => unreachable!(),
                        }
                    };
                    let offset = vd * e.vector.vlen / 8 + lane * 4;
                    expected[offset..offset + 4].copy_from_slice(&(val as u32).to_le_bytes());
                }
                e.instruction = (0x17 << 26)
                    | (u32::from(!masked) << 25)
                    | ((vs2 as u32) << 20)
                    | ((rs1 as u32) << 15)
                    | (kind << 12)
                    | ((vd as u32) << 7)
                    | 0x57;
                e.vector_integer().unwrap();
                assert_eq!(
                    e.vector.registers, expected,
                    "kind={kind}, vd={vd}, vstart={start}, vl={end}"
                );
            }
        }
    }
}

#[test]
fn vector_integer_to_float_preserves_rounding_flags_mask_and_tails() {
    use rustc_apfloat::{ieee::Single, Float, Round};
    let mut e = engine(true);
    e.vector.vtype = (2 << 3) | 3;
    let edges = [
        0u32, 1, 0x80000000, 0x7fffffff, 0xffffffff, 0xffffff01, 0x01000000, 0x01000001, 0x01000003, 0xff000001,
        0xff000000, 0x40000040, 0x80000001,
    ];
    for (convert, dest, masked, first, mask) in [
        (2, 16, false, 0, 0u32),
        (2, 8, true, 8, 0x50020080),
        (3, 16, true, 0, 0x3873217f),
        (3, 8, false, 1, u32::MAX),
        (3, 8, true, 0, 0),
    ] {
        for (mode, rounding) in [(0, Round::NearestTiesToEven), (3, Round::TowardPositive)] {
            for (pattern, prior) in [(0, 0u8), (1, 0), (2, 0), (3, 0), (3, 1), (3, 16)] {
                e.vector.vstart = first;
                e.vector.vl = 31;
                e.fcsr = (mode << 5) | prior;
                for (i, word) in e.vector.registers.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let value = match pattern {
                        0 => i as u32,
                        1 => u32::MAX,
                        2 => 0x80000000,
                        _ => edges[i % edges.len()],
                    };
                    *word = value.to_le_bytes();
                }
                e.vector.registers[..4].copy_from_slice(&mask.to_le_bytes());
                let mut expected = e.vector.registers.clone();
                let mut status = e.fcsr;
                for lane in first..e.vector.vl {
                    if masked && !e.vector.mask(0, lane) {
                        continue;
                    }
                    let raw = e.vector.read(8, lane, 32) as u32;
                    let reference = if convert == 2 {
                        Single::from_u128_r(raw as u128, rounding)
                    } else {
                        Single::from_i128_r(raw as i32 as i128, rounding)
                    };
                    let offset = dest * e.vector.vlen / 8 + lane * 4;
                    expected[offset..offset + 4].copy_from_slice(&(reference.value.to_bits() as u32).to_le_bytes());
                    status |= u8::from(reference.status.contains(rustc_apfloat::Status::INEXACT));
                }
                e.instruction = (0x12 << 26)
                    | (u32::from(!masked) << 25)
                    | (8 << 20)
                    | (convert << 15)
                    | (1 << 12)
                    | ((dest as u32) << 7)
                    | 0x57;
                e.vector_float().unwrap();
                assert_eq!(e.vector.registers, expected);
                assert_eq!(e.fcsr, status, "selector {convert}, mode {mode}, pattern {pattern}");
            }
        }
    }
}

#[test]
fn loaded_scalar_products_preserve_result_bits_flags_and_cycles() {
    let mut loaded = engine(true);
    let mut reference = engine(true);
    let mut memory = TestMemory {
        value: 0,
        reads: 0,
        writes: 0,
    };
    let move_double = |fd: u32, rs: u32| (0x79 << 25) | (rs << 15) | (fd << 7) | 0x53;
    let write_fcsr = (3 << 20) | (13 << 15) | (1 << 12) | 0x73;
    let mut seed = 0x93c5_12ab_734d_26efu64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for opcode in [0x43u32, 0x0200_0043, 0x1200_0053] {
        let single = opcode == 0x43;
        for i in 0..3072 {
            let rd = 1 + i % 4;
            let rm = if (i / 8) % 2 == 0 { 0 } else { 7 };
            let third = if opcode & 127 == 0x43 { 3 << 27 } else { 0 };
            let instruction = opcode | third | (2 << 20) | (1 << 15) | (rm << 12) | (rd << 7);
            let words = [
                move_double(1, 10),
                move_double(2, 11),
                move_double(3, 12),
                write_fcsr,
                instruction,
            ];
            let text: Vec<u8> = words.into_iter().flat_map(u32::to_le_bytes).collect();
            loaded.load_program(0, &text);
            let mut operands: [u64; 3] = std::array::from_fn(|_| next());
            if single {
                for value in &mut operands {
                    *value |= 0xffff_ffff_0000_0000;
                }
                if i % 17 == 0 {
                    operands[1] &= 0x0000_0000_ffff_ffff;
                }
            }
            if i % 19 == 0 {
                operands[0] = if single {
                    0xffff_ffff_7f80_0001
                } else {
                    0x7ff0_0000_0000_0001
                };
                operands[2] = 0;
            }
            let flags = (((i / 16) % 8) as u8) << 5 | (i % 32) as u8;
            reference.pc = 16;
            reference.f = [0; 32];
            reference.f[1..4].copy_from_slice(&operands);
            reference.fcsr = flags;
            reference.instruction = instruction;
            let expected = reference.scalar_float();
            let args = [operands[0], operands[1], operands[2], u64::from(flags), 0, 0, 0, 0];
            assert_eq!(loaded.run(0, 0, 20, args, 0, &mut memory), expected);
            assert_eq!(loaded.f, reference.f);
            assert_eq!(loaded.fcsr, reference.fcsr);
            assert_eq!(loaded.cycles, 11);
            assert_eq!(loaded.pc, if expected.is_ok() { 20 } else { 16 });
        }
    }
    let mut single_only = engine(false);
    let fma_double = 0x0200_0043u32;
    single_only.load_program(0, &fma_double.to_le_bytes());
    assert_eq!(single_only.run(0, 0, 4, [0; 8], 0, &mut memory).unwrap_err().cause, 2);
}
