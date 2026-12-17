//! Row-major float32 matrices: decoding them from the asset files, and the few products the
//! spaces need.

/// Inputs per float16 scale in a 4-bit matrix.
pub(crate) const INT4_GROUP: usize = 32;
/// A stored nibble is the weight's integer `q` (`-7..=7`) plus this.
const INT4_NIBBLE_OFFSET: i8 = 8;
/// `2^-24`, the value of one unit in a float16 subnormal.
const F16_SUBNORMAL_UNIT: f32 = 1.0 / 16_777_216.0;
/// How far below its own original diagonal a Cholesky pivot may fall before the matrix counts
/// as singular. The shrink matrices' Gram matrices have condition numbers near 3.
const SINGULAR_PIVOT_RATIO: f64 = 1e-10;

/// A row-major `rows × cols` float32 matrix.
#[derive(Debug, Clone)]
pub(crate) struct Matrix {
    pub(crate) rows: usize,
    pub(crate) cols: usize,
    pub(crate) values: Vec<f32>,
}

impl Matrix {
    fn row(&self, index: usize) -> &[f32] {
        &self.values[index * self.cols..(index + 1) * self.cols]
    }

    /// `self · x`. The caller checks that `x` has `cols` numbers.
    pub(crate) fn apply(&self, x: &[f32]) -> Vec<f32> {
        self.values
            .chunks_exact(self.cols)
            .map(|row| dot(row, x))
            .collect()
    }

    /// The values as little-endian bytes, the form the manifest hashes.
    pub(crate) fn to_le_bytes(&self) -> Vec<u8> {
        self.values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }
}

pub(crate) fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// `x / ‖x‖`; a zero vector stays zero.
pub fn normalize(mut x: Vec<f32>) -> Vec<f32> {
    let norm = dot(&x, &x).sqrt();
    if norm > 0.0 {
        x.iter_mut().for_each(|v| *v /= norm);
    }
    x
}

/// Decodes a float32 matrix stored row-major, little-endian. `None` if the size is wrong.
pub(crate) fn decode_f32(bytes: &[u8], rows: usize, cols: usize) -> Option<Matrix> {
    if bytes.len() != rows * cols * 4 {
        return None;
    }
    let values = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect();
    Some(Matrix { rows, cols, values })
}

/// Decodes a 4-bit matrix: `rows × cols / 2` weight bytes (two neighbouring inputs of a row per
/// byte, the even column in the low nibble, each nibble `q + 8`), then one little-endian float16
/// scale per 32 inputs, ordered (row, group). Each weight is `q × scale`, computed in float32
/// exactly as the exporter computes it. `None` if the size or shape doesn't fit the layout.
pub(crate) fn decode_int4(bytes: &[u8], rows: usize, cols: usize) -> Option<Matrix> {
    if cols == 0 || !cols.is_multiple_of(INT4_GROUP) {
        return None;
    }
    let groups_per_row = cols / INT4_GROUP;
    let weight_bytes = rows * cols / 2;
    if bytes.len() != weight_bytes + rows * groups_per_row * 2 {
        return None;
    }
    let (weights, scale_bytes) = bytes.split_at(weight_bytes);
    let scales: Vec<f32> = scale_bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| f16_to_f32(u16::from_le_bytes(*b)))
        .collect();
    let mut values = Vec::with_capacity(rows * cols);
    for (row, packed_row) in weights.chunks_exact(cols / 2).enumerate() {
        let row_scales = &scales[row * groups_per_row..(row + 1) * groups_per_row];
        for (pair, byte) in packed_row.iter().enumerate() {
            for (offset, nibble) in [byte & 0x0F, byte >> 4].into_iter().enumerate() {
                let column = 2 * pair + offset;
                let q = nibble as i8 - INT4_NIBBLE_OFFSET;
                values.push(f32::from(q) * row_scales[column / INT4_GROUP]);
            }
        }
    }
    Some(Matrix { rows, cols, values })
}

/// IEEE 754 half precision to single precision; exact for every value.
pub(crate) fn f16_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits & 0x8000) << 16;
    let exponent = u32::from((bits >> 10) & 0x1F);
    let mantissa = u32::from(bits & 0x03FF);
    match exponent {
        0 => {
            let magnitude = f32::from(bits & 0x03FF) * F16_SUBNORMAL_UNIT;
            if sign == 0 { magnitude } else { -magnitude }
        }
        0x1F => f32::from_bits(sign | 0x7F80_0000 | (mantissa << 13)),
        _ => f32::from_bits(sign | ((exponent + 112) << 23) | (mantissa << 13)),
    }
}

/// `Mᵀ (M Mᵀ)⁻¹ R` for a shrink matrix `M` (`k × n`) and a rotation `R` (`k × k`): the lift,
/// `n × k`. Computed in f64 through a Cholesky factorisation of `M Mᵀ`. `None` when `M` lacks
/// full row rank, so `M Mᵀ` can't be inverted.
pub(crate) fn pseudo_inverse_times(m: &Matrix, r: &Matrix) -> Option<Matrix> {
    let k = m.rows;
    let mut gram = gram_matrix(m);
    cholesky_in_place(&mut gram, k)?;
    let solved = solve_columns(&gram, k, r);
    let mut lift = vec![0f64; m.cols * k];
    for i in 0..k {
        let solved_row = &solved[i * k..(i + 1) * k];
        for (j, weight) in m.row(i).iter().enumerate() {
            let weight = f64::from(*weight);
            let out = &mut lift[j * k..(j + 1) * k];
            for (o, s) in out.iter_mut().zip(solved_row) {
                *o += weight * s;
            }
        }
    }
    Some(Matrix {
        rows: m.cols,
        cols: k,
        values: lift.into_iter().map(|v| v as f32).collect(),
    })
}

/// `M Mᵀ` in f64, `k × k`, row-major.
fn gram_matrix(m: &Matrix) -> Vec<f64> {
    let k = m.rows;
    let mut gram = vec![0f64; k * k];
    for i in 0..k {
        for j in 0..=i {
            let value: f64 = m
                .row(i)
                .iter()
                .zip(m.row(j))
                .map(|(a, b)| f64::from(*a) * f64::from(*b))
                .sum();
            gram[i * k + j] = value;
            gram[j * k + i] = value;
        }
    }
    gram
}

/// Replaces the lower triangle of the symmetric `k × k` matrix `a` with `L`, where `L Lᵀ = a`.
/// `None` if `a` isn't positive definite.
fn cholesky_in_place(a: &mut [f64], k: usize) -> Option<()> {
    for j in 0..k {
        let original = a[j * k + j];
        let pivot = original - (0..j).map(|p| a[j * k + p] * a[j * k + p]).sum::<f64>();
        if pivot <= original * SINGULAR_PIVOT_RATIO {
            return None;
        }
        let diagonal = pivot.sqrt();
        a[j * k + j] = diagonal;
        for i in j + 1..k {
            let off_diagonal =
                a[i * k + j] - (0..j).map(|p| a[i * k + p] * a[j * k + p]).sum::<f64>();
            a[i * k + j] = off_diagonal / diagonal;
        }
    }
    Some(())
}

/// `(L Lᵀ)⁻¹ R`, column by column, given the factor `L` in the lower triangle of `factor`.
fn solve_columns(factor: &[f64], k: usize, r: &Matrix) -> Vec<f64> {
    let mut solved = vec![0f64; k * k];
    let mut column = vec![0f64; k];
    for c in 0..k {
        for (i, slot) in column.iter_mut().enumerate() {
            *slot = f64::from(r.values[i * k + c]);
        }
        for i in 0..k {
            let known: f64 = (0..i).map(|p| factor[i * k + p] * column[p]).sum();
            column[i] = (column[i] - known) / factor[i * k + i];
        }
        for i in (0..k).rev() {
            let known: f64 = (i + 1..k).map(|p| factor[p * k + i] * column[p]).sum();
            column[i] = (column[i] - known) / factor[i * k + i];
        }
        for (i, value) in column.iter().enumerate() {
            solved[i * k + c] = *value;
        }
    }
    solved
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn normalize_scales_to_length_one_and_keeps_zero() {
        assert_eq!(normalize(vec![3.0, 4.0]), vec![0.6, 0.8]);
        assert_eq!(normalize(vec![0.0, 0.0]), vec![0.0, 0.0]);
    }

    /// Packs integer weights (`-7..=7`) with one scale per group of 32, in the exporter's layout.
    pub(crate) fn encode_int4(q: &[Vec<i8>], scale_bits: u16) -> Vec<u8> {
        let mut bytes: Vec<u8> = q
            .iter()
            .flat_map(|row| {
                row.as_chunks::<2>().0.iter().map(|[even, odd]| {
                    let low = (even + INT4_NIBBLE_OFFSET) as u8;
                    let high = (odd + INT4_NIBBLE_OFFSET) as u8;
                    low | (high << 4)
                })
            })
            .collect();
        let scales = q.len() * (q[0].len() / INT4_GROUP);
        for _ in 0..scales {
            bytes.extend_from_slice(&scale_bits.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn half_precision_decodes_exactly() {
        assert_eq!(f16_to_f32(0x3C00), 1.0);
        assert_eq!(f16_to_f32(0xC000), -2.0);
        assert_eq!(f16_to_f32(0x3800), 0.5);
        assert_eq!(f16_to_f32(0x7BFF), 65504.0);
        assert_eq!(f16_to_f32(0x0001), 2f32.powi(-24));
        assert_eq!(f16_to_f32(0x8000), -0.0);
        assert!(f16_to_f32(0x7C00).is_infinite());
        assert!(f16_to_f32(0x7E00).is_nan());
    }

    #[test]
    fn int4_decodes_low_nibble_first_with_its_group_scale() {
        let q = vec![(0..64).map(|j| (j % 15) as i8 - 7).collect::<Vec<i8>>()];
        let matrix = decode_int4(&encode_int4(&q, 0x3800), 1, 64).expect("valid layout");
        let expected: Vec<f32> = q[0].iter().map(|v| f32::from(*v) * 0.5).collect();
        assert_eq!(matrix.values, expected);
    }

    #[test]
    fn int4_refuses_a_wrong_size() {
        let q = vec![vec![1i8; 32]];
        let mut bytes = encode_int4(&q, 0x3C00);
        bytes.pop();
        assert!(decode_int4(&bytes, 1, 32).is_none());
        assert!(decode_int4(&encode_int4(&q, 0x3C00), 1, 30).is_none());
    }

    #[test]
    fn pseudo_inverse_is_a_right_inverse() {
        let m = Matrix {
            rows: 2,
            cols: 3,
            values: vec![1.0, 2.0, 0.0, 0.0, 1.0, 3.0],
        };
        let identity = Matrix {
            rows: 2,
            cols: 2,
            values: vec![1.0, 0.0, 0.0, 1.0],
        };
        let inverse = pseudo_inverse_times(&m, &identity).expect("full row rank");
        for column in 0..2 {
            let x: Vec<f32> = (0..3).map(|j| inverse.values[j * 2 + column]).collect();
            let back = m.apply(&x);
            for (row, value) in back.iter().enumerate() {
                let expected = if row == column { 1.0 } else { 0.0 };
                assert!(
                    (value - expected).abs() < 1e-6,
                    "M M⁺ at ({row}, {column}) = {value}"
                );
            }
        }
    }

    #[test]
    fn pseudo_inverse_refuses_a_rank_deficient_matrix() {
        let m = Matrix {
            rows: 2,
            cols: 2,
            values: vec![1.0, 2.0, 2.0, 4.0],
        };
        let identity = Matrix {
            rows: 2,
            cols: 2,
            values: vec![1.0, 0.0, 0.0, 1.0],
        };
        assert!(pseudo_inverse_times(&m, &identity).is_none());
    }
}
