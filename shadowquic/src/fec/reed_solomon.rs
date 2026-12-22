use crate::error::SError;

/// Primitive polynomial for GF(2^8): x^8 + x^4 + x^3 + x^2 + 1.
const GF_POLY: u16 = 0x11d;

struct GfTables {
    exp: [u8; 512],
    log: [u8; 256],
    mul: [[u8; 256]; 256],
}

const fn build_gf_tables() -> GfTables {
    let mut exp = [0u8; 512];
    let mut log = [0u8; 256];
    let mut x: u16 = 1;
    let mut i = 0;
    while i < 255 {
        exp[i] = x as u8;
        exp[i + 255] = x as u8;
        log[x as usize] = i as u8;
        x <<= 1;
        if (x & 0x100) != 0 {
            x ^= GF_POLY;
        }
        i += 1;
    }
    exp[510] = 1;

    let mut mul = [[0u8; 256]; 256];
    let mut a = 1;
    while a < 256 {
        let log_a = log[a] as usize;
        let mut b = 1;
        while b < 256 {
            let log_b = log[b] as usize;
            mul[a][b] = exp[log_a + log_b];
            b += 1;
        }
        a += 1;
    }

    GfTables { exp, log, mul }
}

static GF: GfTables = build_gf_tables();

#[inline]
pub(crate) fn gf_mul(a: u8, b: u8) -> u8 {
    GF.mul[a as usize][b as usize]
}

#[inline]
pub(crate) fn gf_inv(a: u8) -> u8 {
    debug_assert!(a != 0);
    GF.exp[255 - GF.log[a as usize] as usize]
}

#[inline]
pub(crate) fn gf_div(a: u8, b: u8) -> u8 {
    debug_assert!(b != 0);
    if a == 0 {
        0
    } else {
        GF.exp[GF.log[a as usize] as usize + 255 - GF.log[b as usize] as usize]
    }
}

/// Computes `dst[i] ^= coeff * src[i]` over GF(2^8).
#[inline]
pub(crate) fn mul_add_slice(dst: &mut [u8], src: &[u8], coeff: u8) {
    debug_assert_eq!(dst.len(), src.len());
    if coeff == 0 {
        return;
    }
    if coeff == 1 {
        for (d, &s) in dst.iter_mut().zip(src.iter()) {
            *d ^= s;
        }
        return;
    }
    let table = &GF.mul[coeff as usize];
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        *d ^= table[s as usize];
    }
}

/// Computes `dst[i] = coeff * src[i]` over GF(2^8).
#[inline]
pub(crate) fn mul_slice(dst: &mut [u8], src: &[u8], coeff: u8) {
    debug_assert_eq!(dst.len(), src.len());
    if coeff == 0 {
        dst.fill(0);
        return;
    }
    if coeff == 1 {
        dst.copy_from_slice(src);
        return;
    }
    let table = &GF.mul[coeff as usize];
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        *d = table[s as usize];
    }
}

/// Systematic RS(n, k) codebook over GF(2^8) using a normalized Cauchy parity matrix.
///
/// Symbols `0..k` are systematic source symbols and symbols `k..n` are parity symbols.
/// Shortened blocks with `1 <= k_eff <= k` implicitly set virtual source symbols
/// `k_eff..k` to zero, preserving the MDS property for any subset of `k_eff` symbols.
#[derive(Clone, Debug)]
pub struct ReedSolomonCodebook {
    n: u8,
    k: u8,
    /// Row-major `(n - k) x k` parity generator submatrix `P`.
    parity_matrix: Vec<u8>,
}

impl ReedSolomonCodebook {
    pub fn new(n: u8, k: u8) -> Result<Self, SError> {
        if k == 0 || k >= n {
            return Err(SError::InvalidConfig(format!(
                "invalid reed-solomon parameters: require 1 <= k < n <= 255, got n={n}, k={k}"
            )));
        }
        let m = (n - k) as usize;
        let k_usize = k as usize;
        let mut parity_matrix = vec![0u8; m * k_usize];
        let x0 = k;
        for j in 0..m {
            let x_j = k + (j as u8);
            for i in 0..k_usize {
                let y_i = i as u8;
                // Column-scaled Cauchy entry: (x_0 ^ y_i) / (x_j ^ y_i).
                // Row 0 is all 1s (pure XOR), and every square submatrix remains invertible.
                parity_matrix[j * k_usize + i] = gf_div(x0 ^ y_i, x_j ^ y_i);
            }
        }
        Ok(Self {
            n,
            k,
            parity_matrix,
        })
    }

    #[inline]
    pub fn n(&self) -> u8 {
        self.n
    }

    #[inline]
    pub fn k(&self) -> u8 {
        self.k
    }

    #[inline]
    pub fn max_parity(&self) -> u8 {
        self.n - self.k
    }

    #[inline]
    pub(crate) fn parity_coeff(&self, parity_row: usize, src_col: usize) -> u8 {
        self.parity_matrix[parity_row * (self.k as usize) + src_col]
    }

    /// Invert the `r x r` submatrix `P[parity_rows, missing_cols]` over GF(2^8).
    pub(crate) fn invert_submatrix(
        &self,
        parity_rows: &[usize],
        missing_cols: &[usize],
    ) -> Result<Vec<u8>, SError> {
        let r = missing_cols.len();
        if r != parity_rows.len() {
            return Err(SError::ProtocolViolation);
        }
        if r == 0 {
            return Ok(Vec::new());
        }
        if r == 1 {
            let entry = self.parity_coeff(parity_rows[0], missing_cols[0]);
            if entry == 0 {
                return Err(SError::ProtocolViolation);
            }
            return Ok(vec![gf_inv(entry)]);
        }

        let mut mat = vec![0u8; r * r];
        let mut inv = vec![0u8; r * r];
        for (row, &p_row) in parity_rows.iter().enumerate() {
            for (col, &s_col) in missing_cols.iter().enumerate() {
                mat[row * r + col] = self.parity_coeff(p_row, s_col);
            }
            inv[row * r + row] = 1;
        }

        for col in 0..r {
            let Some(pivot) = (col..r).find(|&row| mat[row * r + col] != 0) else {
                return Err(SError::ProtocolViolation);
            };
            if pivot != col {
                for c in 0..r {
                    mat.swap(col * r + c, pivot * r + c);
                    inv.swap(col * r + c, pivot * r + c);
                }
            }

            let pivot_val = mat[col * r + col];
            if pivot_val != 1 {
                let scale = gf_inv(pivot_val);
                for c in col..r {
                    mat[col * r + c] = gf_mul(mat[col * r + c], scale);
                }
                for c in 0..r {
                    inv[col * r + c] = gf_mul(inv[col * r + c], scale);
                }
            }

            for row in 0..r {
                if row == col {
                    continue;
                }
                let factor = mat[row * r + col];
                if factor == 0 {
                    continue;
                }
                for c in col..r {
                    mat[row * r + c] ^= gf_mul(factor, mat[col * r + c]);
                }
                for c in 0..r {
                    inv[row * r + c] ^= gf_mul(factor, inv[col * r + c]);
                }
            }
        }

        Ok(inv)
    }
}
