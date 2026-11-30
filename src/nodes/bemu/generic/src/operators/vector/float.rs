use super::super::{Engine, Fault};
use rustc_apfloat::{
    ieee::{Double, Single},
    Float, Round, Status, StatusAnd,
};

fn arithmetic_operands(op: u32, a: u64, b: u64, old: u64) -> Option<(u64, u64, u64, u32)> {
    match op {
        0 => Some((a, b, old, 0)),
        2 => Some((a, b, old, 4)),
        0x20 => Some((a, b, old, 12)),
        0x21 => Some((b, a, old, 12)),
        0x24 => Some((a, b, old, 8)),
        0x27 => Some((b, a, old, 4)),
        0x28 => Some((b, old, a, 0x43)),
        0x29 => Some((b, old, a, 0x4f)),
        0x2a => Some((b, old, a, 0x47)),
        0x2b => Some((b, old, a, 0x4b)),
        0x2c => Some((b, a, old, 0x43)),
        0x2d => Some((b, a, old, 0x4f)),
        0x2e => Some((b, a, old, 0x47)),
        0x2f => Some((b, a, old, 0x4b)),
        _ => None,
    }
}

fn calculate<T: Float>(a: u64, b: u64, old: u64, op: u32, conversion: usize, bits: usize, rm: Round) -> StatusAnd<u64> {
    if op == 0x13 {
        return sqrt(a, bits == 32, rm);
    }
    let arithmetic = arithmetic_operands(op, a, b, old);
    if let Some((a, b, c, operation)) = arithmetic {
        return super::super::float::arithmetic(a, b, c, operation, bits, rm);
    }
    let a = T::from_bits(a.into());
    let b = if op == 0x12 { T::ZERO } else { T::from_bits(b.into()) };
    match op {
        4 | 6 => {
            let flags = if a.is_signaling() || b.is_signaling() {
                Status::INVALID_OP
            } else {
                Status::OK
            };
            flags.and(
                if a.is_nan() {
                    b
                } else if b.is_nan() {
                    a
                } else if op == 4 {
                    a.minimum(b)
                } else {
                    a.maximum(b)
                }
                .to_bits() as u64,
            )
        }
        0x18 | 0x19 | 0x1b | 0x1c | 0x1d | 0x1f => {
            let flags =
                if a.is_signaling() || b.is_signaling() || (!matches!(op, 0x18 | 0x1c) && (a.is_nan() || b.is_nan())) {
                    Status::INVALID_OP
                } else {
                    Status::OK
                };
            flags.and(u64::from(match op {
                0x18 => a == b,
                0x19 => a <= b,
                0x1b => a < b,
                0x1c => a != b,
                0x1d => a > b,
                0x1f => a >= b,
                _ => unreachable!(),
            }))
        }
        0x12 if matches!(conversion, 0 | 1 | 6 | 7) => {
            let signed = conversion & 1 != 0;
            let rounding = if conversion >= 6 { Round::TowardZero } else { rm };
            let mut result = if signed {
                a.to_i128_r(bits, rounding, &mut false).map(|v| v as u64)
            } else {
                a.to_u128_r(bits, rounding, &mut false).map(|v| v as u64)
            };
            if result.status.contains(Status::INVALID_OP) {
                let negative = a.is_negative() && !a.is_nan();
                result.value = match (signed, negative) {
                    (true, true) => (-(1i128 << (bits - 1))) as u64,
                    (true, false) => ((1u128 << (bits - 1)) - 1) as u64,
                    (false, true) => 0,
                    (false, false) => u64::MAX >> (64 - bits),
                };
            }
            result
        }
        _ => unreachable!(),
    }
}

pub fn sqrt(bits: u64, single: bool, round: Round) -> StatusAnd<u64> {
    let (fraction_bits, exponent_mask, bias) = if single { (23, 0xff, 127) } else { (52, 0x7ff, 1023) };
    let fraction = bits & ((1 << fraction_bits) - 1);
    let exponent = (bits >> fraction_bits) & exponent_mask;
    let negative = bits >> if single { 31 } else { 63 } != 0;
    let nan = if single { 0x7fc00000 } else { 0x7ff8000000000000 };
    if exponent == exponent_mask && fraction != 0 {
        let status = if fraction & (1 << (fraction_bits - 1)) == 0 {
            Status::INVALID_OP
        } else {
            Status::OK
        };
        return status.and(nan);
    }
    if exponent == 0 && fraction == 0 {
        return Status::OK.and(bits);
    }
    if negative {
        return Status::INVALID_OP.and(nan);
    }
    if exponent == exponent_mask {
        return Status::OK.and(bits);
    }
    let mut significand = fraction;
    let mut power = exponent as i32 - bias;
    if exponent == 0 {
        let shift = fraction.leading_zeros() - (63 - fraction_bits);
        significand <<= shift;
        power = 1 - bias - shift as i32;
    } else {
        significand |= 1 << fraction_bits;
    }
    if power & 1 != 0 {
        significand <<= 1;
        power -= 1;
    }
    let radicand = (significand as u128) << fraction_bits;
    let mut root = radicand.isqrt();
    let remainder = radicand - root * root;
    if remainder != 0
        && match round {
            Round::TowardPositive => true,
            Round::TowardZero | Round::TowardNegative => false,
            // (root + 1/2)^2 is non-integral, so a midpoint tie is impossible.
            Round::NearestTiesToEven | Round::NearestTiesToAway => remainder > root,
        }
    {
        root += 1;
    }
    let mut encoded_exponent = power / 2 + bias;
    if root == 1 << (fraction_bits + 1) {
        root >>= 1;
        encoded_exponent += 1;
    }
    let value = (encoded_exponent as u64) << fraction_bits | (root as u64 & ((1 << fraction_bits) - 1));
    (if remainder == 0 { Status::OK } else { Status::INEXACT }).and(value)
}

#[cfg(all(target_arch = "x86_64", target_feature = "avx512f"))]
#[target_feature(enable = "avx512f")]
fn compare_fp32_lanes(
    a: std::arch::x86_64::__m512i,
    b: std::arch::x86_64::__m512i,
    op: u32,
    active: u16,
) -> (u16, bool) {
    use std::arch::x86_64::*;

    let magnitude = _mm512_set1_epi32(i32::MAX);
    let infinity = _mm512_set1_epi32(0x7f800000);
    let zero = _mm512_setzero_si512();
    let abs_a = _mm512_and_si512(a, magnitude);
    let abs_b = _mm512_and_si512(b, magnitude);
    let nan_a = _mm512_cmpgt_epi32_mask(abs_a, infinity);
    let nan_b = _mm512_cmpgt_epi32_mask(abs_b, infinity);
    let unordered = nan_a | nan_b;
    let invalid = if unordered & active == 0 {
        false
    } else if matches!(op, 0x18 | 0x1c) {
        // Equality and inequality raise invalid only for a signaling NaN.
        let quiet_bit = _mm512_set1_epi32(0x00400000);
        let signaling = (nan_a & _mm512_cmpeq_epi32_mask(_mm512_and_si512(a, quiet_bit), zero))
            | (nan_b & _mm512_cmpeq_epi32_mask(_mm512_and_si512(b, quiet_bit), zero));
        signaling & active != 0
    } else {
        true
    };
    // Integer comparisons preserve subnormals independent of the host FP mode.
    let both_zero = _mm512_cmpeq_epi32_mask(_mm512_or_si512(abs_a, abs_b), zero);
    let equal = (_mm512_cmpeq_epi32_mask(a, b) | both_zero) & !unordered;
    let ordered_key = |x| _mm512_xor_si512(x, _mm512_and_si512(_mm512_srai_epi32::<31>(x), magnitude));
    let (ka, kb) = (ordered_key(a), ordered_key(b));
    let less = _mm512_cmplt_epi32_mask(ka, kb) & !(both_zero | unordered);
    let greater = _mm512_cmpgt_epi32_mask(ka, kb) & !(both_zero | unordered);
    let result = match op {
        0x18 => equal,
        0x19 => less | equal,
        0x1b => less,
        0x1c => !equal,
        0x1d => greater,
        0x1f => greater | equal,
        _ => unreachable!(),
    };
    (result, invalid)
}

impl Engine {
    pub fn vector_float(&mut self) -> Result<(), Fault> {
        let insn = self.instruction;
        let illegal = self.illegal();
        let vd = ((insn >> 7) & 31) as usize;
        let kind = (insn >> 12) & 7;
        let vs1 = ((insn >> 15) & 31) as usize;
        let vs2 = ((insn >> 20) & 31) as usize;
        let masked = insn & (1 << 25) == 0;
        let op = insn >> 26;
        let vector = &self.vector;
        let bits = vector.sew();
        let integer_widen = bits == 16 && op == 0x12 && matches!(vs1, 10 | 11);
        if !integer_widen && (bits != 32 || (op == 0x12 && !matches!(vs1, 0..=3 | 6..=9 | 14 | 15 | 18 | 19))) {
            return Err(illegal);
        }
        if op == 0x10 && kind == 1 && vs1 == 0 && !masked {
            self.f[vd] = vector.read(vs2, 0, bits) | 0xffffffff00000000;
            return Ok(());
        }
        if op == 0x10 && kind == 5 {
            if masked || vs2 != 0 {
                return Err(illegal);
            }
            if vector.vstart < vector.vl {
                let value = if self.f[vs1] >> 32 != u32::MAX as u64 {
                    0x7fc00000
                } else {
                    self.f[vs1]
                };
                self.vector.write(vd, 0, bits, value);
            }
            return Ok(());
        }
        if kind == 1 && matches!(op, 3 | 7) {
            if vector.vstart != 0 || !vector.group(vs2, bits) {
                return Err(illegal);
            }
            let rm = match self.fcsr >> 5 {
                0 => Round::NearestTiesToEven,
                1 => Round::TowardZero,
                2 => Round::TowardNegative,
                3 => Round::TowardPositive,
                4 => Round::NearestTiesToAway,
                _ => return Err(illegal),
            };
            if vector.vl == 0 {
                return Ok(());
            }
            let mut value = vector.read(vs1, 0, bits);
            let mut flags = Status::OK;
            let nearest = rm == Round::NearestTiesToEven;
            let mut inexact = self.fcsr & 1 != 0;
            for index in 0..vector.vl {
                if masked && !vector.mask(0, index) {
                    continue;
                }
                let input = vector.read(vs2, index, bits);
                let result = if op == 7 {
                    super::super::float::minmax32(value as u32, input as u32, true)
                } else {
                    if nearest && inexact {
                        if let Some(sum) = super::super::float::normal_result(value, input, 0, 0) {
                            value = sum;
                            continue;
                        }
                    }
                    let result = super::super::float::arithmetic(value, input, 0, 0, 32, rm);
                    inexact |= result.status.contains(Status::INEXACT);
                    result
                };
                flags |= result.status;
                value = result.value;
                if (value as u32 & 0x7fffffff) > 0x7f800000 {
                    value = 0x7fc00000;
                }
            }
            self.fcsr |= (u8::from(flags.contains(Status::INVALID_OP)) << 4)
                | (u8::from(flags.contains(Status::DIV_BY_ZERO)) << 3)
                | (u8::from(flags.contains(Status::OVERFLOW)) << 2)
                | (u8::from(flags.contains(Status::UNDERFLOW)) << 1)
                | u8::from(flags.contains(Status::INEXACT));
            self.vector.write(vd, 0, bits, value);
            return Ok(());
        }

        let compare = matches!(op, 0x18 | 0x19 | 0x1b | 0x1c | 0x1d | 0x1f);
        let merge = op == 0x17;
        let source_bits = if op == 0x12 && (16..=23).contains(&vs1) {
            bits * 2
        } else {
            bits
        };
        let destination_bits = if op == 0x12 && (8..=15).contains(&vs1) {
            bits * 2
        } else {
            bits
        };
        if source_bits > vector.elen
            || destination_bits > vector.elen
            || !vector.group(vs2, source_bits)
            || (!compare && !vector.group(vd, destination_bits))
            || (kind == 1 && op != 0x12 && !vector.group(vs1, bits))
            || (masked && vd == 0 && !compare)
            || (merge && (kind != 5 || (!masked && vs2 != 0)))
            || (op == 0x12 && kind != 1)
            || (op == 0x13 && (kind != 1 || vs1 != 0))
            || !matches!(op, 0 | 2 | 4 | 6 | 8..=10 | 0x12 | 0x13 | 0x17 | 0x18 | 0x19 | 0x1b..=0x1d | 0x1f..=0x21 | 0x24 | 0x27..=0x2f)
        {
            return Err(illegal);
        }
        let rm = match self.fcsr >> 5 {
            0 => Round::NearestTiesToEven,
            1 => Round::TowardZero,
            2 => Round::TowardNegative,
            3 => Round::TowardPositive,
            4 => Round::NearestTiesToAway,
            _ => return Err(illegal),
        };
        let scalar = if self.f[vs1] >> 32 == u32::MAX as u64 {
            self.f[vs1] & 0xffffffff
        } else {
            0x7fc00000
        };
        let mut start = vector.vstart;
        let length = vector.vl;
        let mut flags = Status::OK;
        #[cfg(all(target_arch = "x86_64", target_feature = "avx512f"))]
        if bits == 32 && start % 8 == 0 && (compare || matches!(op, 8..=10)) {
            use std::arch::x86_64::*;

            let row = self.vector.vlen / 8;
            while length.saturating_sub(start) >= 16 {
                let a_offset = vs2 * row + start * 4;
                let b_offset = vs1 * row + start * 4;
                let dest = vd * row + if compare { start / 8 } else { start * 4 };
                let size = if compare { 2 } else { 64 };
                // Preserve lane-by-lane behavior when a write can change a later input.
                let overlaps = |src| src < dest + size && dest < src + 64 && (compare || src != dest);
                if overlaps(a_offset) || (kind == 1 && overlaps(b_offset)) {
                    break;
                }
                let rf = &mut self.vector.registers;
                let active = if masked {
                    u16::from_le_bytes(rf[start / 8..start / 8 + 2].try_into().unwrap())
                } else {
                    u16::MAX
                };
                if active != 0 {
                    // SAFETY: each unaligned load and store is bounded by its 64-byte register slice.
                    unsafe {
                        let a = _mm512_loadu_si512(rf[a_offset..a_offset + 64].as_ptr().cast());
                        let b = if kind == 1 {
                            _mm512_loadu_si512(rf[b_offset..b_offset + 64].as_ptr().cast())
                        } else {
                            _mm512_set1_epi32(scalar as i32)
                        };
                        if compare {
                            let (result, invalid) = compare_fp32_lanes(a, b, op, active);
                            if invalid {
                                flags |= Status::INVALID_OP;
                            }
                            let old = u16::from_le_bytes(rf[dest..dest + 2].try_into().unwrap());
                            rf[dest..dest + 2].copy_from_slice(&((old & !active) | (result & active)).to_le_bytes());
                        } else {
                            let sign = _mm512_set1_epi32(i32::MIN);
                            let source = match op {
                                8 => b,
                                9 => _mm512_xor_si512(b, sign),
                                10 => _mm512_xor_si512(a, b),
                                _ => unreachable!(),
                            };
                            let value = _mm512_or_si512(_mm512_andnot_si512(sign, a), _mm512_and_si512(source, sign));
                            _mm512_mask_storeu_epi32(rf[dest..dest + 64].as_mut_ptr().cast(), active, value);
                        }
                    }
                }
                start += 16;
            }
        }
        #[cfg(all(target_arch = "x86_64", target_feature = "avx512f"))]
        if op == 0x12 && matches!(vs1, 2 | 3) && bits == 32 && rm == Round::NearestTiesToEven && start % 8 == 0 {
            use std::arch::x86_64::*;
            const RN: i32 = _MM_FROUND_TO_NEAREST_INT | _MM_FROUND_NO_EXC;
            const RZ: i32 = _MM_FROUND_TO_ZERO | _MM_FROUND_NO_EXC;
            let unsigned = vs1 == 2;
            let row = self.vector.vlen / 8;
            let mut check_inexact = self.fcsr & 1 == 0;
            while length.saturating_sub(start) >= 16 {
                let rf = &mut self.vector.registers;
                let active = if masked {
                    u16::from_le_bytes(rf[start / 8..start / 8 + 2].try_into().unwrap())
                } else {
                    u16::MAX
                };
                if active != 0 {
                    let src = vs2 * row + start * 4;
                    let dest = vd * row + start * 4;
                    // SAFETY: each unaligned access stays within its 64-byte register slice.
                    unsafe {
                        let input = _mm512_loadu_si512(rf[src..src + 64].as_ptr().cast());
                        let result = if unsigned {
                            _mm512_cvt_roundepu32_ps::<RN>(input)
                        } else {
                            _mm512_cvt_roundepi32_ps::<RN>(input)
                        };
                        // Integer conversion can only raise NX. A round trip recovers
                        // the original integer exactly when it fits binary32 precision.
                        if check_inexact {
                            let restored = if unsigned {
                                _mm512_cvt_roundps_epu32::<RZ>(result)
                            } else {
                                _mm512_cvt_roundps_epi32::<RZ>(result)
                            };
                            let mut inexact = _mm512_cmpneq_epi32_mask(input, restored);
                            if unsigned {
                                // 2^32 converts back to the indefinite value u32::MAX.
                                inexact |=
                                    _mm512_cmpeq_epi32_mask(_mm512_castps_si512(result), _mm512_set1_epi32(0x4f800000));
                            }
                            if inexact & active != 0 {
                                flags |= Status::INEXACT;
                                check_inexact = false;
                            }
                        }
                        _mm512_mask_storeu_ps(rf[dest..dest + 64].as_mut_ptr().cast(), active, result);
                    }
                }
                start += 16;
            }
        }
        let sticky_inexact = self.fcsr & 1 != 0 && rm == Round::NearestTiesToEven && bits == 32;
        #[cfg(all(target_arch = "x86_64", target_feature = "avx512f"))]
        // With NX already set, a normal result strictly inside the FP32 range can
        // add no exception. For zero, check the operands too. Leave exceptional
        // groups to the scalar path that computes every guest exception flag.
        if sticky_inexact && start % 8 == 0 && matches!(op, 0 | 2 | 0x20 | 0x21 | 0x24 | 0x27 | 0x28 | 0x2c) {
            use std::arch::x86_64::*;
            const RN: i32 = _MM_FROUND_TO_NEAREST_INT | _MM_FROUND_NO_EXC;
            let row = self.vector.vlen / 8;
            while length.saturating_sub(start) >= 16 {
                let offset = start * 4;
                let active = if masked {
                    u16::from_le_bytes(self.vector.registers[start / 8..start / 8 + 2].try_into().unwrap())
                } else {
                    u16::MAX
                };
                if active != 0 {
                    // Each slice covers 16 valid lanes. The masked store preserves
                    // inactive lanes, including when a source group aliases vd.
                    unsafe {
                        let read = |reg: usize| {
                            _mm512_loadu_ps(
                                self.vector.registers[reg * row + offset..reg * row + offset + 64]
                                    .as_ptr()
                                    .cast(),
                            )
                        };
                        let a = read(vs2);
                        let b = if kind == 1 {
                            read(vs1)
                        } else {
                            _mm512_set1_ps(f32::from_bits(scalar as u32))
                        };
                        let old = if matches!(op, 0x28 | 0x2c) {
                            read(vd)
                        } else {
                            _mm512_setzero_ps()
                        };
                        let v = match op {
                            0 => _mm512_add_round_ps::<RN>(a, b),
                            2 => _mm512_sub_round_ps::<RN>(a, b),
                            0x20 => _mm512_div_round_ps::<RN>(a, b),
                            0x21 => _mm512_div_round_ps::<RN>(b, a),
                            0x24 => _mm512_mul_round_ps::<RN>(a, b),
                            0x27 => _mm512_sub_round_ps::<RN>(b, a),
                            0x28 => _mm512_fmadd_round_ps::<RN>(b, old, a),
                            _ => _mm512_fmadd_round_ps::<RN>(b, a, old),
                        };
                        let abs = |v| _mm512_and_si512(_mm512_castps_si512(v), _mm512_set1_epi32(i32::MAX));
                        let mag = abs(v);
                        let normal = _mm512_cmpgt_epi32_mask(mag, _mm512_set1_epi32(0x00800000))
                            & _mm512_cmplt_epi32_mask(mag, _mm512_set1_epi32(0x7f7fffff));
                        if normal & active != active {
                            let zero = |v| _mm512_cmpeq_epi32_mask(abs(v), _mm512_setzero_si512());
                            let exact_zero = match op {
                                0 | 2 | 0x27 => u16::MAX,
                                0x20 => zero(a) & _mm512_cmplt_epi32_mask(abs(b), _mm512_set1_epi32(0x7f800000)),
                                0x21 => zero(b) & _mm512_cmplt_epi32_mask(abs(a), _mm512_set1_epi32(0x7f800000)),
                                0x24 => zero(a) | zero(b),
                                0x28 => (zero(b) | zero(old)) & zero(a),
                                _ => (zero(b) | zero(a)) & zero(old),
                            };
                            if (normal | (zero(v) & exact_zero)) & active != active {
                                break;
                            }
                        }
                        _mm512_mask_storeu_ps(
                            self.vector.registers[vd * row + offset..vd * row + offset + 64]
                                .as_mut_ptr()
                                .cast(),
                            active,
                            v,
                        );
                    }
                }
                start += 16;
            }
        }
        // Process a contiguous unmasked FP32 group together when only the already
        // sticky inexact flag can be raised. Exceptional values use the ordinary lane path.
        if sticky_inexact && !masked && matches!(op, 0 | 2 | 0x24 | 0x28 | 0x2c) {
            while start + 8 <= length {
                let read = |reg: usize| -> [f32; 8] {
                    let offset = reg * self.vector.vlen / 8 + start * 4;
                    let words = self.vector.registers[offset..offset + 32].as_chunks::<4>().0;
                    std::array::from_fn(|i| f32::from_le_bytes(words[i]))
                };
                let a = read(vs2);
                let b = if kind == 1 {
                    read(vs1)
                } else {
                    [f32::from_bits(scalar as u32); 8]
                };
                let old = if matches!(op, 0x28 | 0x2c) { read(vd) } else { [0.0; 8] };
                let values: [f32; 8] = match op {
                    0 => std::array::from_fn(|i| a[i] + b[i]),
                    2 => std::array::from_fn(|i| a[i] - b[i]),
                    0x24 => std::array::from_fn(|i| a[i] * b[i]),
                    0x28 => std::array::from_fn(|i| b[i].mul_add(old[i], a[i])),
                    _ => std::array::from_fn(|i| b[i].mul_add(a[i], old[i])),
                };
                if !values.iter().enumerate().all(|(i, v)| {
                    let mag = v.to_bits() & 0x7fffffff;
                    (0x00800001..0x7f7fffff).contains(&mag)
                        || mag == 0
                            && match op {
                                0 | 2 => true,
                                0x24 => a[i] == 0.0 || b[i] == 0.0,
                                0x28 => (b[i] == 0.0 || old[i] == 0.0) && a[i] == 0.0,
                                _ => (b[i] == 0.0 || a[i] == 0.0) && old[i] == 0.0,
                            }
                }) {
                    break;
                }
                let offset = vd * self.vector.vlen / 8 + start * 4;
                for (word, value) in self.vector.registers[offset..offset + 32]
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(values)
                {
                    *word = value.to_le_bytes();
                }
                start += 8;
            }
        }
        for index in start..length {
            let vector = &mut self.vector;
            let selected = !masked || vector.mask(0, index);
            if masked && !selected && !merge {
                continue;
            }
            let a = vector.read(vs2, index, source_bits);
            let b = if kind == 1 && op != 0x12 {
                vector.read(vs1, index, bits)
            } else {
                scalar
            };
            let old = if matches!(op, 0x28..=0x2f) {
                vector.read(vd, index, bits)
            } else {
                0
            };
            if sticky_inexact {
                if let Some((x, y, z, operation)) = arithmetic_operands(op, a, b, old) {
                    if let Some(value) = super::super::float::normal_result(x, y, z, operation) {
                        vector.write(vd, index, bits, value);
                        continue;
                    }
                }
            }
            let sign = 1u64 << (bits - 1);
            let result = if merge {
                Status::OK.and(if !masked || selected { b } else { a })
            } else if matches!(op, 8..=10) {
                let sign_value = match op {
                    8 => b,
                    9 => !b,
                    10 => a ^ b,
                    _ => unreachable!(),
                };
                Status::OK.and((a & !sign) | (sign_value & sign))
            } else if op == 0x12 && source_bits == 32 && matches!(vs1 & 7, 0 | 1 | 6 | 7) {
                let rm = if vs1 & 7 >= 6 { Round::TowardZero } else { rm };
                super::super::float::single_to_int(a as u32, destination_bits, vs1 & 1 != 0, rm)
            } else if op == 0x12 && matches!(vs1, 12 | 20) {
                super::super::float::convert(a, source_bits, rm)
            } else if op == 0x12 && matches!(vs1 & 7, 2 | 3) {
                let signed = vs1 & 7 == 3;
                let input = if signed && source_bits == 16 {
                    a as i16 as i64 as u64
                } else {
                    a
                };
                let kind = usize::from(!signed) + if source_bits == 64 { 2 } else { 0 };
                super::super::float::from_integer(input, kind, destination_bits == 32, rm)
            } else if source_bits == 32 && compare {
                let (a, b) = if matches!(op, 0x1d | 0x1f) { (b, a) } else { (a, b) };
                let funct = match op {
                    0x18 | 0x1c => 2,
                    0x1b | 0x1d => 1,
                    _ => 0,
                };
                super::super::float::compare32(a as u32, b as u32, funct).map(|value| value ^ u64::from(op == 0x1c))
            } else if source_bits == 32 && matches!(op, 4 | 6) {
                super::super::float::minmax32(a as u32, b as u32, op == 6)
            } else {
                let conversion = vs1 & 7;
                if source_bits == 64 {
                    calculate::<Double>(a, b, old, op, conversion, destination_bits, rm)
                } else {
                    calculate::<Single>(a, b, old, op, conversion, destination_bits, rm)
                }
            };
            flags |= result.status;
            let vector = &mut self.vector;
            if compare {
                vector.write_mask(vd, index, result.value != 0);
            } else {
                let integer_result = op == 0x12 && matches!(vs1 & 7, 0 | 1 | 6 | 7);
                let preserve = merge || matches!(op, 8..=10) || integer_result;
                let mut value = result.value;
                if !preserve {
                    if destination_bits == 32 && (value as u32 & 0x7fffffff) > 0x7f800000 {
                        value = 0x7fc00000;
                    }
                    if destination_bits == 64 && (value & 0x7fffffffffffffff) > 0x7ff0000000000000 {
                        value = 0x7ff8000000000000;
                    }
                }
                vector.write(vd, index, destination_bits, value);
            }
        }
        self.fcsr |= (u8::from(flags.contains(Status::INVALID_OP)) << 4)
            | (u8::from(flags.contains(Status::DIV_BY_ZERO)) << 3)
            | (u8::from(flags.contains(Status::OVERFLOW)) << 2)
            | (u8::from(flags.contains(Status::UNDERFLOW)) << 1)
            | u8::from(flags.contains(Status::INEXACT));
        Ok(())
    }
}
