use rustc_apfloat::{
    ieee::{Double, IeeeFloat, Semantics, Single},
    Float, FloatConvert, Round, Status, StatusAnd,
};

struct WideSingleSemantics;
impl Semantics for WideSingleSemantics {
    const BITS: usize = 39;
    const EXP_BITS: usize = 15;
}
struct WideDoubleSemantics;
impl Semantics for WideDoubleSemantics {
    const BITS: usize = 68;
    const EXP_BITS: usize = 15;
}
type WideSingle = IeeeFloat<WideSingleSemantics>;
type WideDouble = IeeeFloat<WideDoubleSemantics>;

fn calculate<T: Float>(a: T, b: T, c: T, operation: u32, rm: Round) -> StatusAnd<T> {
    match operation {
        0 => a.add_r(b, rm),
        4 => a.sub_r(b, rm),
        8 => a.mul_r(b, rm),
        12 => a.div_r(b, rm),
        0x43 => a.mul_add_r(b, c, rm),
        0x47 => a.mul_add_r(b, -c, rm),
        0x4b => (-a).mul_add_r(b, c, rm),
        0x4f => (-a).mul_add_r(b, -c, rm),
        _ => unreachable!(),
    }
}

fn arithmetic_format<T, W>(a: u64, b: u64, c: u64, operation: u32, rm: Round) -> StatusAnd<u64>
where
    T: Float + FloatConvert<W>,
    W: Float,
{
    let a = T::from_bits(a.into());
    let b = T::from_bits(b.into());
    let c = T::from_bits(c.into());
    let mut result = calculate(a, b, c, operation, rm);
    // IEEE range exceptions use destination precision with an unbounded exponent.
    // APFloat misses tininess rounded to minnormal and directed finite overflow.
    if result.status.contains(Status::INEXACT)
        && (result.value.abs() == T::smallest_normalized() || result.value.abs() == T::largest())
    {
        let wide = |value: T| value.convert_r(Round::NearestTiesToEven, &mut false).value;
        let rounded = calculate(wide(a), wide(b), wide(c), operation, rm).value.abs();
        if rounded < wide(T::smallest_normalized()) {
            result.status |= Status::UNDERFLOW;
        }
        if rounded > wide(T::largest()) {
            result.status |= Status::OVERFLOW;
        }
    }
    result.map(|value| value.to_bits() as u64)
}

/// With RNE and a sticky NX flag, a finite result strictly inside the normal range
/// needs no exception calculation: none of NV, DZ, OF or UF can produce it.
#[inline]
pub(crate) fn normal_result(a: u64, b: u64, c: u64, op: u32) -> Option<u64> {
    let a = f32::from_bits(a as u32);
    let b = f32::from_bits(b as u32);
    let c = f32::from_bits(c as u32);
    let value = match op {
        0 => a + b,
        4 => a - b,
        8 => a * b,
        12 => a / b,
        0x43 => a.mul_add(b, c),
        0x47 => a.mul_add(b, -c),
        0x4b => (-a).mul_add(b, c),
        0x4f => (-a).mul_add(b, -c),
        _ => unreachable!(),
    };
    let bits = value.to_bits();
    let magnitude = bits & 0x7fffffff;
    // An addition or subtraction of finite singles that rounds to zero is exact.
    ((0x00800001..0x7f7fffff).contains(&magnitude) || magnitude == 0 && matches!(op, 0 | 4)).then_some(u64::from(bits))
}

/// Single precision rounded to nearest even, on the host's arithmetic: the host rounds as
/// IEEE 754 does, and whether its result is exact is the inexact flag. None where a special
/// value or another flag can come up (a non-finite operand, a result that is not a normal
/// number strictly inside the format's range, an inexact zero): the soft float decides those.
pub(crate) fn single(a: u64, b: u64, c: u64, operation: u32) -> Option<StatusAnd<u64>> {
    let a = f32::from_bits(a as u32);
    let b = f32::from_bits(b as u32);
    if !a.is_finite() || !b.is_finite() {
        return None;
    }
    let (value, exact) = match operation {
        0 | 4 => {
            let b = if operation == 4 { -b } else { b };
            let sum = a + b;
            // The rounding error of a sum is itself a float (two-sum).
            let rest = sum - a;
            (sum, (a - (sum - rest)) + (b - rest) == 0.0)
        }
        // The product of two singles is exact in a double.
        8 => {
            let product = a as f64 * b as f64;
            (product as f32, (product as f32) as f64 == product)
        }
        12 => {
            if b == 0.0 {
                return None;
            }
            let quotient = a / b;
            (quotient, quotient as f64 * b as f64 == a as f64)
        }
        0x43 | 0x47 | 0x4b | 0x4f => {
            let c = f32::from_bits(c as u32);
            if !c.is_finite() {
                return None;
            }
            let a = if operation & 8 != 0 { -a } else { a };
            let c = if operation & 4 != 0 { -c } else { c };
            let value = a.mul_add(b, c);
            let product = a as f64 * b as f64;
            let sum = product + c as f64;
            let rest = sum - product;
            let exact = (product - (sum - rest)) + (c as f64 - rest) == 0.0 && value as f64 == sum;
            (value, exact)
        }
        _ => unreachable!(),
    };
    let inside = value.is_normal() && value.abs() > f32::MIN_POSITIVE && value.abs() < f32::MAX;
    if !inside && !(value == 0.0 && exact) {
        return None;
    }
    let status = if exact { Status::OK } else { Status::INEXACT };
    Some(status.and(value.to_bits() as u64))
}

#[inline(always)]
pub(crate) fn compare32(a: u32, b: u32, funct: u32) -> StatusAnd<u64> {
    let nan = |bits: u32| bits & 0x7fffffff > 0x7f800000;
    let invalid = (nan(a) && (funct != 2 || a & 0x400000 == 0)) || (nan(b) && (funct != 2 || b & 0x400000 == 0));
    let (a, b) = (f32::from_bits(a), f32::from_bits(b));
    let value = match funct {
        0 => a <= b,
        1 => a < b,
        2 => a == b,
        _ => unreachable!(),
    };
    (if invalid { Status::INVALID_OP } else { Status::OK }).and(u64::from(value))
}

#[inline]
pub(crate) fn minmax32(a: u32, b: u32, maximum: bool) -> StatusAnd<u64> {
    let mag_a = a & 0x7fffffff;
    let mag_b = b & 0x7fffffff;
    let status = if (0x7f800001..0x7fc00000).contains(&mag_a) || (0x7f800001..0x7fc00000).contains(&mag_b) {
        Status::INVALID_OP
    } else {
        Status::OK
    };
    // Compare in IEEE total order so min(-0,+0) is -0 and max is +0.
    let key = |bits: u32| bits ^ (((bits as i32 >> 31) as u32) | 0x80000000);
    let take_b = mag_a > 0x7f800000 || mag_b <= 0x7f800000 && ((key(a) > key(b)) == !maximum);
    status.and(u64::from(if take_b { b } else { a }))
}

#[inline]
pub(crate) fn from_integer(bits: u64, kind: usize, single: bool, round: Round) -> StatusAnd<u64> {
    let bits = match kind {
        0 => bits as i32 as i64 as u64,
        1 => bits as u32 as u64,
        2 | 3 => bits,
        _ => unreachable!(),
    };
    let signed = kind & 1 == 0;
    let magnitude = if signed { (bits as i64).unsigned_abs() } else { bits };
    let precision = if single { 24 } else { 53 };
    let inexact = magnitude != 0 && 64 - magnitude.leading_zeros() - magnitude.trailing_zeros() > precision;
    // An integer fits exactly when its nonzero bits fit the significand.
    // All 64-bit integers are in range for both floating-point formats.
    if !inexact || round == Round::NearestTiesToEven {
        let value = match (single, signed) {
            (true, true) => (bits as i64 as f32).to_bits() as u64,
            (true, false) => (bits as f32).to_bits() as u64,
            (false, true) => (bits as i64 as f64).to_bits(),
            (false, false) => (bits as f64).to_bits(),
        };
        return (if inexact { Status::INEXACT } else { Status::OK }).and(value);
    }
    match (single, signed) {
        (true, true) => Single::from_i128_r(bits as i64 as i128, round).map(|v| v.to_bits() as u64),
        (true, false) => Single::from_u128_r(bits as u128, round).map(|v| v.to_bits() as u64),
        (false, true) => Double::from_i128_r(bits as i64 as i128, round).map(|v| v.to_bits() as u64),
        (false, false) => Double::from_u128_r(bits as u128, round).map(|v| v.to_bits() as u64),
    }
}

/// Convert an IEEE binary32 to a RISC-V integer, with the guest's rounding and exception flags.
pub(crate) fn single_to_int(bits: u32, width: usize, signed: bool, rm: Round) -> StatusAnd<u64> {
    let x = f32::from_bits(bits);
    let rounded = match rm {
        Round::NearestTiesToEven => x.round_ties_even(),
        Round::NearestTiesToAway => x.round(),
        Round::TowardZero => x.trunc(),
        Round::TowardPositive => x.ceil(),
        Round::TowardNegative => x.floor(),
    };
    // Both endpoints are exact powers of two. A NaN takes the positive saturation value.
    let exponent = width - usize::from(signed);
    let limit = f32::from_bits(((127 + exponent) as u32) << 23);
    let min = if signed { -limit } else { 0.0 };
    if !(min..limit).contains(&rounded) {
        let value = if rounded < min {
            if signed {
                (-(1i128 << exponent)) as u64
            } else {
                0
            }
        } else {
            ((1u128 << exponent) - 1) as u64
        };
        return Status::INVALID_OP.and(value);
    }
    let value = if signed {
        (rounded as i64) as u64
    } else {
        rounded as u64
    };
    (if rounded == x { Status::OK } else { Status::INEXACT }).and(value)
}

pub(crate) fn fast_double(a_bits: u64, b_bits: u64, c_bits: u64, op: u32, rm: Round) -> Option<StatusAnd<u64>> {
    // These exponent bounds keep products and rounding residuals normal.
    let bounded = |x: u64| x & 0x7fffffffffffffff == 0 || (767..=1279).contains(&((x >> 52) & 2047));
    let sig = |x: u64| ((x & 0x000fffffffffffff) | (1 << 52)) as u128;
    let inexact = |x: u128| x != 0 && 128 - x.leading_zeros() - x.trailing_zeros() > 53;

    if rm != Round::NearestTiesToEven
        || !bounded(a_bits)
        || !bounded(b_bits)
        || (op == 16 && !bounded(c_bits))
        || (op == 12 && b_bits & 0x7fffffffffffffff == 0)
    {
        return None;
    }
    let a = f64::from_bits(a_bits);
    let b = f64::from_bits(b_bits);
    let c = f64::from_bits(c_bits);
    let value = match op {
        0 => a + b,
        4 => a - b,
        8 => a * b,
        12 => a / b,
        16 => a.mul_add(b, c),
        _ => unreachable!(),
    };
    let nx = match op {
        0 | 4 => {
            let rhs = if op == 4 { -b } else { b };
            let z = value - a;
            (a - (value - z)) + (rhs - z) != 0.0
        }
        8 => a != 0.0 && b != 0.0 && inexact(sig(a_bits) * sig(b_bits)),
        12 => value.mul_add(b, -a) != 0.0,
        16 => {
            if a == 0.0 || b == 0.0 {
                false
            } else if c == 0.0 {
                inexact(sig(a_bits) * sig(b_bits))
            } else {
                let exponent = |x: u64| ((x >> 52) & 2047) as i32 - 1023;
                let shift = exponent(c_bits) - exponent(a_bits) - exponent(b_bits) + 52;
                // Leave room for the sign and the carry of the exact i128 sum.
                if shift > 73 {
                    // The addend dominates the product by at least 20 exponent bits.
                    // The rounded result and c have the same sign and are within a factor of two,
                    // so value - c is exact. The bounded inputs also keep a nonzero residual normal.
                    let residual = a.mul_add(b, -(value - c));
                    let flags = if residual == 0.0 { Status::OK } else { Status::INEXACT };
                    return Some(flags.and(value.to_bits()));
                }
                if shift < -20 {
                    return None;
                }
                let mut product = sig(a_bits) * sig(b_bits);
                let mut addend = sig(c_bits);
                if shift >= 0 {
                    addend <<= shift;
                } else {
                    product <<= -shift;
                }
                let product = if (a_bits ^ b_bits) >> 63 != 0 {
                    -(product as i128)
                } else {
                    product as i128
                };
                let addend = if c_bits >> 63 != 0 {
                    -(addend as i128)
                } else {
                    addend as i128
                };
                inexact((product + addend).unsigned_abs())
            }
        }
        _ => unreachable!(),
    };
    Some((if nx { Status::INEXACT } else { Status::OK }).and(value.to_bits()))
}

pub fn arithmetic(a: u64, b: u64, c: u64, operation: u32, bits: usize, rm: Round) -> StatusAnd<u64> {
    if bits == 32 && rm == Round::NearestTiesToEven {
        if let Some(result) = single(a, b, c, operation) {
            return result;
        }
    }
    if bits == 64 && rm == Round::NearestTiesToEven {
        let sign = 1u64 << 63;
        let (multiplicand, addend, op) = match operation {
            0 | 4 | 8 | 12 => (a, c, operation),
            0x43 => (a, c, 16),
            0x47 => (a, c ^ sign, 16),
            0x4b => (a ^ sign, c, 16),
            0x4f => (a ^ sign, c ^ sign, 16),
            _ => unreachable!(),
        };
        if let Some(result) = fast_double(multiplicand, b, addend, op, rm) {
            return result;
        }
    }
    match bits {
        32 => arithmetic_format::<Single, WideSingle>(a, b, c, operation, rm),
        64 => arithmetic_format::<Double, WideDouble>(a, b, c, operation, rm),
        _ => unreachable!(),
    }
}

pub fn convert(a: u64, source_bits: usize, rm: Round) -> StatusAnd<u64> {
    match source_bits {
        32 if f32::from_bits(a as u32).is_finite() => Status::OK.and((f32::from_bits(a as u32) as f64).to_bits()),
        32 => {
            let result: StatusAnd<Double> = Single::from_bits(a.into()).convert_r(rm, &mut false);
            result.map(|value| value.to_bits() as u64)
        }
        64 => {
            if rm == Round::NearestTiesToEven {
                let x = f64::from_bits(a);
                let bits = (x as f32).to_bits();
                // Tininess and overflow at the finite boundaries still need the wide reference.
                if x == 0.0 || (0x00800001..0x7f7fffff).contains(&(bits & 0x7fffffff)) {
                    let flags = if x == f32::from_bits(bits) as f64 {
                        Status::OK
                    } else {
                        Status::INEXACT
                    };
                    return flags.and(u64::from(bits));
                }
            }
            let input = Double::from_bits(a.into());
            let mut result: StatusAnd<Single> = input.convert_r(rm, &mut false);
            if result.status.contains(Status::INEXACT)
                && (result.value.abs() == Single::smallest_normalized() || result.value.abs() == Single::largest())
            {
                let rounded: StatusAnd<WideSingle> = input.convert_r(rm, &mut false);
                let minimum: StatusAnd<WideSingle> =
                    Single::smallest_normalized().convert_r(Round::NearestTiesToEven, &mut false);
                let maximum: StatusAnd<WideSingle> = Single::largest().convert_r(Round::NearestTiesToEven, &mut false);
                if rounded.value.abs() < minimum.value {
                    result.status |= Status::UNDERFLOW;
                }
                if rounded.value.abs() > maximum.value {
                    result.status |= Status::OVERFLOW;
                }
            }
            result.map(|value| value.to_bits() as u64)
        }
        _ => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The host path agrees with the soft float in value and flags wherever it answers.
    #[test]
    fn single_integer_conversion_matches_guest_rounding_and_saturation() {
        let mut seed = 1u32;
        let edges = [
            0, 0x80000000, 0xbeffffff, 0xbf000000, 0xbf000001, 0x3fc00000, 0x4effffff, 0x4f000000, 0xcf000000,
            0x5f800000, 0x7f800000, 0xff800000, 0x7f800001, 0xffc00000,
        ];
        for bits in edges.into_iter().chain((0..50_000).map(|_| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed
        })) {
            for rm in [
                Round::NearestTiesToEven,
                Round::NearestTiesToAway,
                Round::TowardZero,
                Round::TowardPositive,
                Round::TowardNegative,
            ] {
                let x = Single::from_bits(u128::from(bits));
                for width in [16, 32, 64] {
                    for signed in [false, true] {
                        let mut expected = if signed {
                            x.to_i128_r(width, rm, &mut false).map(|v| v as u64)
                        } else {
                            x.to_u128_r(width, rm, &mut false).map(|v| v as u64)
                        };
                        if expected.status.contains(Status::INVALID_OP) {
                            let exponent = width - usize::from(signed);
                            expected.value = if x.is_negative() && !x.is_nan() {
                                if signed {
                                    (-(1i128 << exponent)) as u64
                                } else {
                                    0
                                }
                            } else {
                                ((1u128 << exponent) - 1) as u64
                            };
                        }
                        assert_eq!(
                            super::single_to_int(bits, width, signed, rm),
                            expected,
                            "bits={bits:08x} width={width} signed={signed} rounding={rm:?}"
                        );
                    }
                }
            }
        }
    }
    #[test]
    fn single_on_host_matches_soft_float() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        // Operands near each other, far apart, tiny, huge, and exact small integers.
        let mut operand = move || {
            let bits = next();
            match bits >> 61 {
                0 => (bits as u32 % 4096) as f32,
                1 => f32::from_bits((bits as u32 & 0x807f_ffff) | 0x3f80_0000),
                2 => f32::from_bits((bits as u32 & 0x80ff_ffff) | 0x0080_0000),
                3 => f32::from_bits((bits as u32 & 0x80ff_ffff) | 0x7e80_0000),
                4 => f32::from_bits(bits as u32 & 0x8000_0fff),
                _ => f32::from_bits(bits as u32),
            }
            .to_bits() as u64
        };
        let mut answered = 0;
        for _ in 0..2_000_000 {
            let (a, b, c) = (operand(), operand(), operand());
            for operation in [0, 4, 8, 12, 0x43, 0x47, 0x4b, 0x4f] {
                let host = single(a, b, c, operation);
                let sticky = super::normal_result(a, b, c, operation);
                if host.is_none() && sticky.is_none() {
                    continue;
                }
                let soft = arithmetic_format::<Single, WideSingle>(a, b, c, operation, Round::NearestTiesToEven);
                if let Some(value) = sticky {
                    assert_eq!(value, soft.value);
                    assert!((soft.status & !Status::INEXACT).is_empty());
                }
                let Some(host) = host else { continue };
                assert_eq!(
                    (host.value, host.status),
                    (soft.value, soft.status),
                    "operation {operation:#x} on {a:#x} {b:#x} {c:#x}"
                );
                answered += 1;
            }
        }
        assert!(answered > 8_000_000);
    }
}
