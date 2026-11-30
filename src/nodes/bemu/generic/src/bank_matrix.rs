#![allow(dead_code)]

use crate::banks::TrackedBanks;

const I8_ROW_STRIDE: usize = 16;
const I32_ROW_STRIDE: usize = 64;

pub fn read_i8_nn(banks: &TrackedBanks<'_>, p: usize, n: usize) -> Vec<Vec<i8>> {
    (0..n)
        .map(|i| (0..n).map(|j| banks[p][i * I8_ROW_STRIDE + j] as i8).collect())
        .collect()
}

pub fn read_i8_nn_at(banks: &TrackedBanks<'_>, p: usize, base: usize, n: usize) -> Vec<Vec<i8>> {
    (0..n)
        .map(|i| (0..n).map(|j| banks[p][(base + i) * I8_ROW_STRIDE + j] as i8).collect())
        .collect()
}

pub fn read_i8_k_rows(banks: &TrackedBanks<'_>, p: usize, rows: usize, width: usize) -> Vec<Vec<i8>> {
    (0..rows)
        .map(|i| (0..width).map(|j| banks[p][i * I8_ROW_STRIDE + j] as i8).collect())
        .collect()
}

pub fn read_i32_nn(banks: &TrackedBanks<'_>, p: usize, n: usize) -> Vec<Vec<i32>> {
    (0..n)
        .map(|i| {
            (0..n)
                .map(|j| {
                    let off = i * I32_ROW_STRIDE + j * 4;
                    i32::from_le_bytes(banks[p][off..off + 4].try_into().unwrap())
                })
                .collect()
        })
        .collect()
}

pub fn read_i32_nn_at(banks: &TrackedBanks<'_>, p: usize, base: usize, n: usize) -> Vec<Vec<i32>> {
    (0..n)
        .map(|i| {
            (0..n)
                .map(|j| {
                    let off = (base + i) * I32_ROW_STRIDE + j * 4;
                    i32::from_le_bytes(banks[p][off..off + 4].try_into().unwrap())
                })
                .collect()
        })
        .collect()
}

pub fn write_i32_nn(banks: &mut TrackedBanks<'_>, p: usize, mat: &[Vec<i32>], n: usize) {
    for (i, row) in mat.iter().enumerate().take(n) {
        for (j, v) in row.iter().enumerate().take(n) {
            let off = i * I32_ROW_STRIDE + j * 4;
            banks[p][off..off + 4].copy_from_slice(&v.to_le_bytes());
        }
    }
}

pub fn read_i32_nn_groups(banks: &TrackedBanks<'_>, ps: &[usize], n: usize) -> Vec<Vec<i32>> {
    (0..n)
        .map(|i| {
            (0..n)
                .map(|j| {
                    let group = j / 4;
                    let lane = j % 4;
                    let off = i * I8_ROW_STRIDE + lane * 4;
                    i32::from_le_bytes(banks[ps[group]][off..off + 4].try_into().unwrap())
                })
                .collect()
        })
        .collect()
}

pub fn read_i32_nn_groups_at(banks: &TrackedBanks<'_>, ps: &[usize], base: usize, n: usize) -> Vec<Vec<i32>> {
    (0..n)
        .map(|i| {
            (0..n)
                .map(|j| {
                    let off = (base + i) * I8_ROW_STRIDE + (j % 4) * 4;
                    i32::from_le_bytes(banks[ps[j / 4]][off..off + 4].try_into().unwrap())
                })
                .collect()
        })
        .collect()
}

pub fn write_i32_nn_groups(banks: &mut TrackedBanks<'_>, ps: &[usize], mat: &[Vec<i32>], n: usize) {
    for (i, row) in mat.iter().enumerate().take(n) {
        for (j, v) in row.iter().enumerate().take(n) {
            let group = j / 4;
            let lane = j % 4;
            let off = i * I8_ROW_STRIDE + lane * 4;
            banks[ps[group]][off..off + 4].copy_from_slice(&v.to_le_bytes());
        }
    }
}

pub fn write_i32_nn_groups_at(banks: &mut TrackedBanks<'_>, ps: &[usize], base: usize, mat: &[Vec<i32>], n: usize) {
    for (i, row) in mat.iter().enumerate().take(n) {
        for (j, v) in row.iter().enumerate().take(n) {
            let off = (base + i) * I8_ROW_STRIDE + (j % 4) * 4;
            banks[ps[j / 4]][off..off + 4].copy_from_slice(&v.to_le_bytes());
        }
    }
}

/// Accumulate packed MXINT8 rows into FP32 output. A row holds its signed codes followed
/// by one biased exponent per 32 codes. The order of the FP32 additions is architectural.
pub fn mxint8_product(lhs: &[u8], rhs: &[u8], stride: usize, k: usize, sums: &mut [f32], n: usize) {
    #[cfg(all(target_arch = "x86_64", target_feature = "avx512vnni"))]
    if n >= 16 && lhs.len() >= stride * 4 {
        // Packing is shared among the activation rows of this matrix.
        unsafe { mxint8_panel(lhs, rhs, stride, k, sums, n) };
        return;
    }
    mxint8_rows(lhs, rhs, stride, k, sums, n);
}

#[cfg(not(all(
    target_arch = "x86_64",
    target_feature = "avx2",
    target_feature = "avx512vl",
    target_feature = "avx512f"
)))]
fn mxint8_rows(lhs: &[u8], rhs: &[u8], stride: usize, k: usize, sums: &mut [f32], n: usize) {
    for (a, out) in lhs.chunks_exact(stride).zip(sums.chunks_exact_mut(n)) {
        for (weights, out) in rhs.chunks_exact(4 * stride).zip(out.chunks_exact_mut(4)) {
            let mut accum = [out[0], out[1], out[2], out[3]];
            for (block, x) in a[..k].as_chunks::<32>().0.iter().enumerate() {
                for (col, sum) in accum.iter_mut().enumerate() {
                    let start = col * stride + block * 32;
                    let y: &[u8; 32] = weights[start..start + 32].try_into().unwrap();
                    let dot: i32 = x
                        .iter()
                        .zip(y)
                        .map(|(&x, &y)| i32::from(x as i8) * i32::from(y as i8))
                        .sum();
                    let exponent = i32::from(a[k + block]) + i32::from(weights[col * stride + k + block]) - 254;
                    let term = (f64::from(dot) * f64::from_bits(((exponent + 1023) as u64) << 52)) as f32;
                    *sum += term;
                }
            }
            // An infinite term or intermediate sum can never become finite on later additions.
            assert!(accum.iter().all(|s| s.is_finite()), "MXINT8 product overflows FP32");
            out.copy_from_slice(&accum);
        }
    }
}

/// Four output columns are already contiguous along K. Short matrices can
/// form their signed dots directly without building a transposed panel.
#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx2",
    target_feature = "avx512vl",
    target_feature = "avx512f"
))]
fn mxint8_rows(lhs: &[u8], rhs: &[u8], stride: usize, k: usize, sums: &mut [f32], n: usize) {
    use std::arch::x86_64::*;
    for (a, row) in lhs.chunks_exact(stride).zip(sums.chunks_exact_mut(n)) {
        for (weights, out) in rhs.chunks_exact(4 * stride).zip(row.as_chunks_mut::<4>().0) {
            let cols: [&[u8]; 4] = std::array::from_fn(|j| &weights[j * stride..(j + 1) * stride]);
            // Each activation and each column have exactly 32 accessible bytes per block.
            unsafe {
                let mut acc = _mm_loadu_ps(out.as_ptr());
                for (b, x) in a[..k].as_chunks::<32>().0.iter().enumerate() {
                    let xlo = _mm256_cvtepi8_epi16(_mm_loadu_si128(x.as_ptr().cast()));
                    let xhi = _mm256_cvtepi8_epi16(_mm_loadu_si128(x.as_ptr().add(16).cast()));
                    let dots = cols.map(|col| {
                        let y = &col[b * 32..b * 32 + 32];
                        let lo = _mm256_cvtepi8_epi16(_mm_loadu_si128(y.as_ptr().cast()));
                        let hi = _mm256_cvtepi8_epi16(_mm_loadu_si128(y.as_ptr().add(16).cast()));
                        _mm256_add_epi32(_mm256_madd_epi16(xlo, lo), _mm256_madd_epi16(xhi, hi))
                    });
                    let pairs =
                        _mm256_hadd_epi32(_mm256_hadd_epi32(dots[0], dots[1]), _mm256_hadd_epi32(dots[2], dots[3]));
                    let reduced = _mm_add_epi32(_mm256_castsi256_si128(pairs), _mm256_extracti128_si256::<1>(pairs));
                    let exponent = cols.map(|c| f32::from(a[k + b]) + f32::from(c[k + b]) - 254.0);
                    acc = _mm_add_ps(
                        acc,
                        _mm_scalef_ps(_mm_cvtepi32_ps(reduced), _mm_loadu_ps(exponent.as_ptr())),
                    );
                }
                _mm_storeu_ps(out.as_mut_ptr(), acc);
                assert!(out.iter().all(|s| s.is_finite()), "MXINT8 product overflows FP32");
            }
        }
    }
}

/// Turn eight adjacent groups of four signed weights per column into eight
/// vectors, each of which contains one group from all eight columns.
#[cfg(all(target_arch = "x86_64", target_feature = "avx512vnni"))]
#[inline]
unsafe fn transpose_eight(rows: &[u8], stride: usize, base: usize) -> [std::arch::x86_64::__m256i; 8] {
    use std::arch::x86_64::*;
    let r: [__m256i; 8] = std::array::from_fn(|j| {
        let col = &rows[j * stride + base..j * stride + base + 32];
        _mm256_loadu_si256(col.as_ptr().cast())
    });
    let pairs: [__m256i; 8] = std::array::from_fn(|j| {
        if j % 2 == 0 {
            _mm256_unpacklo_epi32(r[j], r[j + 1])
        } else {
            _mm256_unpackhi_epi32(r[j - 1], r[j])
        }
    });
    let quads: [__m256i; 8] = std::array::from_fn(|j| {
        let first = (j & 4) + (j % 4) / 2;
        if j % 2 == 0 {
            _mm256_unpacklo_epi64(pairs[first], pairs[first + 2])
        } else {
            _mm256_unpackhi_epi64(pairs[first], pairs[first + 2])
        }
    });
    std::array::from_fn(|j| {
        if j < 4 {
            _mm256_permute2x128_si256::<0x20>(quads[j], quads[j + 4])
        } else {
            _mm256_permute2x128_si256::<0x31>(quads[j - 4], quads[j])
        }
    })
}

/// Pack a panel of weight columns once. Each VNNI lane accumulates four signed products at a time.
#[cfg(all(target_arch = "x86_64", target_feature = "avx512vnni"))]
unsafe fn mxint8_panel(lhs: &[u8], rhs: &[u8], stride: usize, k: usize, sums: &mut [f32], n: usize) {
    use std::arch::x86_64::*;
    // Every active gather lane and 32-byte load must stay inside its packed row.
    assert!(k <= stride && k / 32 <= stride - k);
    let rhs = &rhs[..n.checked_mul(stride).expect("weight matrix size exceeds address space")];
    let block_count = k / 32;
    // VNNI multiplies unsigned weights (w + 128) by signed activations. Subtract
    // 128 * sum(x) once per activation block, shared by all output columns.
    let mut corrections = Vec::with_capacity(lhs.len() / stride * block_count);
    for activation in lhs.chunks_exact(stride) {
        for block in activation[..k].as_chunks::<32>().0 {
            let x = _mm256_loadu_si256(block.as_ptr().cast());
            let biased = _mm256_xor_si256(x, _mm256_set1_epi8(-128));
            let sums = _mm256_sad_epu8(biased, _mm256_setzero_si256());
            let mut partial = [0u64; 4];
            _mm256_storeu_si256(partial.as_mut_ptr().cast(), sums);
            let signed_sum = partial.iter().sum::<u64>() as i32 - 32 * 128;
            corrections.push(-128 * signed_sum);
        }
    }
    let offsets: [i32; 16] = std::array::from_fn(|lane| i32::try_from(lane * stride).unwrap());
    let offsets = _mm512_loadu_si512(offsets.as_ptr().cast());
    let mut blocks = Vec::with_capacity(k / 32);
    for column in (0..n).step_by(16) {
        let count = (n - column).min(16);
        let mask = u16::MAX >> (16 - count);
        let panel = &rhs[column * stride..];
        blocks.clear();
        for block in 0..block_count {
            let words: [__m512i; 8] = if count == 16 {
                let lo = transpose_eight(panel, stride, block * 32);
                let hi = transpose_eight(&panel[8 * stride..], stride, block * 32);
                std::array::from_fn(|q| _mm512_inserti64x4::<1>(_mm512_castsi256_si512(lo[q]), hi[q]))
            } else {
                std::array::from_fn(|q| {
                    let address = panel[block * 32 + q * 4..].as_ptr().cast();
                    _mm512_mask_i32gather_epi32::<1>(_mm512_setzero_si512(), mask, offsets, address)
                })
            };
            let words = words.map(|w| _mm512_xor_si512(w, _mm512_set1_epi8(-128)));
            let mut exponents = [0.0f32; 16];
            for (lane, exp) in exponents[..count].iter_mut().enumerate() {
                *exp = f32::from(panel[lane * stride + k + block]) - 254.0;
            }
            blocks.push((words, _mm512_loadu_ps(exponents.as_ptr())));
        }
        for (row_index, (a, row)) in lhs.chunks_exact(stride).zip(sums.chunks_exact_mut(n)).enumerate() {
            let out = row[column..].as_mut_ptr();
            let mut acc = _mm512_maskz_loadu_ps(mask, out);
            for (block, (weights, exp)) in blocks.iter().enumerate() {
                let mut dot = _mm512_set1_epi32(corrections[row_index * block_count + block]);
                let x = &a[block * 32..block * 32 + 32];
                for (word, &weight) in x.as_chunks::<4>().0.iter().zip(weights) {
                    // The four activation bytes are read once and broadcast to all 16 columns.
                    std::arch::asm!(
                        "vpdpbusd {dot}, {weight}, dword ptr [{word}]{{1to16}}",
                        dot = inout(zmm_reg) dot, weight = in(zmm_reg) weight, word = in(reg) word.as_ptr(),
                        options(pure, readonly, nostack, preserves_flags),
                    );
                }
                let scale = _mm512_add_ps(_mm512_set1_ps(f32::from(a[k + block])), *exp);
                // The integer dot fits exactly in FP32. Scaling by a power of two has a single rounding.
                let term = _mm512_scalef_ps(_mm512_cvtepi32_ps(dot), scale);
                acc = _mm512_add_ps(acc, term);
            }
            let magnitude = _mm512_and_si512(_mm512_castps_si512(acc), _mm512_set1_epi32(i32::MAX));
            assert_eq!(
                _mm512_cmpge_epi32_mask(magnitude, _mm512_set1_epi32(0x7f800000)) & mask,
                0,
                "MXINT8 product overflows FP32"
            );
            _mm512_mask_storeu_ps(out, mask, acc);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::mxint8_product;

    #[test]
    fn packed_columns_match_scalar_block_rounding() {
        for (m, n) in [(1, 4), (1, 32), (2, 12), (5, 4), (5, 16), (5, 20), (5, 32)] {
            for k in [32, 96, 512] {
                let stride = k + (k / 32usize).next_multiple_of(16);
                let mut state = 90210u32;
                let mut byte = || {
                    state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                    (state >> 24) as u8
                };
                let mut a: Vec<u8> = (0..m * stride).map(|_| byte()).collect();
                let mut b: Vec<u8> = (0..n * stride).map(|_| byte()).collect();
                for row in a.chunks_exact_mut(stride).chain(b.chunks_exact_mut(stride)) {
                    for e in &mut row[k..] {
                        *e = 47 + byte() % 112;
                    }
                }
                let mut sums = vec![0.0; m * n];
                let mut expected = sums.clone();
                for (r, x) in a.chunks_exact(stride).enumerate() {
                    for (c, y) in b.chunks_exact(stride).enumerate() {
                        for block in 0..k / 32 {
                            let dot: i32 = (block * 32..block * 32 + 32)
                                .map(|i| i32::from(x[i] as i8) * i32::from(y[i] as i8))
                                .sum();
                            let exp = i32::from(x[k + block]) + i32::from(y[k + block]) - 254;
                            expected[r * n + c] += (f64::from(dot) * 2f64.powi(exp)) as f32;
                        }
                    }
                }
                mxint8_product(&a, &b, stride, k, &mut sums, n);
                assert!(sums.iter().zip(expected).all(|(a, b)| a.to_bits() == b.to_bits()));
            }
        }
    }
}
