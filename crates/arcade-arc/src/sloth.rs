//! Sealing a leaf (docs/ARCADECHAIN.md §3.3): one modular square root to seal, one squaring to
//! unseal. Each leaf stands alone, so the only way to get a sealed leaf without storing it is
//! to take the square root again.
//!
//! The prime is `p = 2^1024 - 105`, the largest prime below 2^1024 with `p ≡ 3 (mod 4)`.
//! "Sloth" (Lenstra & Wesolowski 2015) makes the square root a permutation of `[0, p)`:
//! a square maps to its even root; a non-square `x` maps to the odd root of `-x`.

use num_bigint::BigUint;
use num_traits::{One, Zero};
use sha2::{Digest, Sha512};
use std::sync::OnceLock;

/// Bytes of raw data in one leaf.
pub const DATA_LEAF: usize = 127;
/// Bytes of one sealed leaf.
pub const SEALED_LEAF: usize = 128;
/// `p = 2^1024 - P_SUB`.
pub const P_SUB: u32 = 105;

const MASK_TAG: &[u8] = b"ARCADE/seal/v1";

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SealError {
    #[error("sealed leaf is not below the prime")]
    OutOfRange,
    #[error("sealed leaf doesn't unseal to a data leaf")]
    NotData,
}

pub struct Field {
    pub p: BigUint,
    /// `(p + 1) / 4`: raising to it takes a square root.
    root_exp: BigUint,
}

pub fn field() -> &'static Field {
    static F: OnceLock<Field> = OnceLock::new();
    F.get_or_init(|| {
        let p = (BigUint::one() << 1024usize) - BigUint::from(P_SUB);
        let root_exp = (&p + BigUint::one()) >> 2usize;
        Field { p, root_exp }
    })
}

fn is_odd(x: &BigUint) -> bool {
    x.bit(0)
}

/// Arithmetic mod `p = 2^1024 - 105` on 16 little-endian 64-bit limbs. A value is kept below
/// 2^1024 (not always below p) between steps; [`fp::canon`] makes it the number below p. Same
/// steps for every input (no data-dependent branches inside the loops).
mod fp {
    pub const N: usize = 16;
    pub type Fe = [u64; N];
    /// `2^1024 ≡ C (mod p)`.
    const C: u64 = super::P_SUB as u64;
    pub const P: Fe = {
        let mut p = [u64::MAX; N];
        p[0] = u64::MAX - (C - 1);
        p
    };

    /// A 128-bit accumulator with a spare word on top (Comba columns).
    #[derive(Clone, Copy)]
    struct Acc {
        lo: u128,
        hi: u64,
    }

    impl Acc {
        #[inline(always)]
        fn add(&mut self, v: u128) {
            let (s, o) = self.lo.overflowing_add(v);
            self.lo = s;
            self.hi += o as u64;
        }
    }

    /// `w mod p`, up to the final subtract: `lo + hi·105`, folded until it fits 1024 bits. The
    /// 16 products `hi_i·105` don't wait on each other; one carry chain adds them in.
    #[inline(always)]
    fn reduce(w: &[u64; 2 * N]) -> Fe {
        let (mut lo, mut hi) = ([0u64; N], [0u64; N + 1]);
        for i in 0..N {
            let v = w[i] as u128 + (w[i + N] as u128) * (C as u128);
            lo[i] = v as u64;
            hi[i + 1] = (v >> 64) as u64;
        }
        let mut r = [0u64; N];
        let mut c = false;
        for i in 0..N {
            let (s, o1) = lo[i].overflowing_add(hi[i]);
            let (s, o2) = s.overflowing_add(c as u64);
            r[i] = s;
            c = o1 | o2;
        }
        // What spilled over 2^1024 is at most 105: fold it·105 (< 2^14) back in.
        let mut c = (hi[N] + c as u64) * C;
        for limb in r.iter_mut() {
            let (s, o) = limb.overflowing_add(c);
            *limb = s;
            c = o as u64;
        }
        // If that wrapped, what's left is below 2^14, so adding 105 once more can't wrap.
        r[0] += c * C;
        r
    }

    /// `a·b mod p` (both below 2^1024; the result is below 2^1024).
    pub fn mul(a: &Fe, b: &Fe) -> Fe {
        let mut w = [0u64; 2 * N];
        let mut carry: u128 = 0;
        for k in 0..2 * N - 1 {
            let mut acc = Acc { lo: carry, hi: 0 };
            let lo = if k >= N { k + 1 - N } else { 0 };
            let hi = if k < N { k } else { N - 1 };
            for i in lo..=hi {
                acc.add(a[i] as u128 * b[k - i] as u128);
            }
            w[k] = acc.lo as u64;
            carry = (acc.lo >> 64) | ((acc.hi as u128) << 64);
        }
        w[2 * N - 1] = carry as u64;
        reduce(&w)
    }

    /// Column `k` of a square (Comba): each cross product `a_i·a_j` (i < j) once, split over two
    /// accumulators so the adds don't wait on each other, doubled, plus `a_d²` on even columns,
    /// plus the carry from column k-1. Written out per column: the compiler keeps it all in registers.
    macro_rules! sq_col {
        ($a:ident, $w:ident, $c:ident; $k:literal: [$($i:literal * $j:literal),*] [$($i2:literal * $j2:literal),*] $(+ $d:literal)?) => {{
            #[allow(unused_mut)] // the empty columns
            let (mut x, mut y) = (Acc { lo: 0, hi: 0 }, Acc { lo: 0, hi: 0 });
            $( x.add($a[$i] as u128 * $a[$j] as u128); )*
            $( y.add($a[$i2] as u128 * $a[$j2] as u128); )*
            x.add(y.lo);
            x.hi += y.hi;
            x.hi = (x.hi << 1) | (x.lo >> 127) as u64;
            x.lo <<= 1;
            $( x.add($a[$d] as u128 * $a[$d] as u128); )?
            x.add($c);
            $w[$k] = x.lo as u64;
            $c = (x.lo >> 64) | ((x.hi as u128) << 64);
        }};
    }

    /// `a² mod p` (a below 2^1024; the result is below 2^1024). The sealing loop is ~1,022 of these.
    pub fn sqr(a: &Fe) -> Fe {
        let mut w = [0u64; 2 * N];
        let mut c: u128 = 0;
        sq_col!(a, w, c; 0: [] [] + 0);
        sq_col!(a, w, c; 1: [0 * 1] []);
        sq_col!(a, w, c; 2: [0 * 2] [] + 1);
        sq_col!(a, w, c; 3: [0 * 3] [1 * 2]);
        sq_col!(a, w, c; 4: [0 * 4] [1 * 3] + 2);
        sq_col!(a, w, c; 5: [0 * 5, 2 * 3] [1 * 4]);
        sq_col!(a, w, c; 6: [0 * 6, 2 * 4] [1 * 5] + 3);
        sq_col!(a, w, c; 7: [0 * 7, 2 * 5] [1 * 6, 3 * 4]);
        sq_col!(a, w, c; 8: [0 * 8, 2 * 6] [1 * 7, 3 * 5] + 4);
        sq_col!(a, w, c; 9: [0 * 9, 2 * 7, 4 * 5] [1 * 8, 3 * 6]);
        sq_col!(a, w, c; 10: [0 * 10, 2 * 8, 4 * 6] [1 * 9, 3 * 7] + 5);
        sq_col!(a, w, c; 11: [0 * 11, 2 * 9, 4 * 7] [1 * 10, 3 * 8, 5 * 6]);
        sq_col!(a, w, c; 12: [0 * 12, 2 * 10, 4 * 8] [1 * 11, 3 * 9, 5 * 7] + 6);
        sq_col!(a, w, c; 13: [0 * 13, 2 * 11, 4 * 9, 6 * 7] [1 * 12, 3 * 10, 5 * 8]);
        sq_col!(a, w, c; 14: [0 * 14, 2 * 12, 4 * 10, 6 * 8] [1 * 13, 3 * 11, 5 * 9] + 7);
        sq_col!(a, w, c; 15: [0 * 15, 2 * 13, 4 * 11, 6 * 9] [1 * 14, 3 * 12, 5 * 10, 7 * 8]);
        sq_col!(a, w, c; 16: [1 * 15, 3 * 13, 5 * 11, 7 * 9] [2 * 14, 4 * 12, 6 * 10] + 8);
        sq_col!(a, w, c; 17: [2 * 15, 4 * 13, 6 * 11, 8 * 9] [3 * 14, 5 * 12, 7 * 10]);
        sq_col!(a, w, c; 18: [3 * 15, 5 * 13, 7 * 11] [4 * 14, 6 * 12, 8 * 10] + 9);
        sq_col!(a, w, c; 19: [4 * 15, 6 * 13, 8 * 11] [5 * 14, 7 * 12, 9 * 10]);
        sq_col!(a, w, c; 20: [5 * 15, 7 * 13, 9 * 11] [6 * 14, 8 * 12] + 10);
        sq_col!(a, w, c; 21: [6 * 15, 8 * 13, 10 * 11] [7 * 14, 9 * 12]);
        sq_col!(a, w, c; 22: [7 * 15, 9 * 13] [8 * 14, 10 * 12] + 11);
        sq_col!(a, w, c; 23: [8 * 15, 10 * 13] [9 * 14, 11 * 12]);
        sq_col!(a, w, c; 24: [9 * 15, 11 * 13] [10 * 14] + 12);
        sq_col!(a, w, c; 25: [10 * 15, 12 * 13] [11 * 14]);
        sq_col!(a, w, c; 26: [11 * 15] [12 * 14] + 13);
        sq_col!(a, w, c; 27: [12 * 15] [13 * 14]);
        sq_col!(a, w, c; 28: [13 * 15] [] + 14);
        sq_col!(a, w, c; 29: [14 * 15] []);
        sq_col!(a, w, c; 30: [] [] + 15);
        w[2 * N - 1] = c as u64;
        reduce(&w)
    }

    fn sqn(a: &Fe, n: usize) -> Fe {
        let mut r = *a;
        for _ in 0..n {
            r = sqr(&r);
        }
        r
    }

    /// The number below p for `a` below 2^1024: `a ≥ p` exactly when `a + 105` carries out.
    pub fn canon(a: &Fe) -> Fe {
        let mut t = [0u64; N];
        let mut c = C;
        for i in 0..N {
            let (s, o) = a[i].overflowing_add(c);
            t[i] = s;
            c = o as u64;
        }
        if c == 1 { t } else { *a }
    }

    /// `a + b mod p` for a, b below p.
    pub fn add(a: &Fe, b: &Fe) -> Fe {
        let mut s = [0u64; N];
        let mut c = false;
        for i in 0..N {
            let (x, o1) = a[i].overflowing_add(b[i]);
            let (x, o2) = x.overflowing_add(c as u64);
            s[i] = x;
            c = o1 | o2;
        }
        let (t, borrow) = sub_raw(&s, &P);
        if c || !borrow { t } else { s }
    }

    /// `a - b mod p` for a, b below p.
    pub fn sub(a: &Fe, b: &Fe) -> Fe {
        let (t, borrow) = sub_raw(a, b);
        if !borrow {
            return t;
        }
        let mut r = [0u64; N];
        let mut c = false;
        for i in 0..N {
            let (x, o1) = t[i].overflowing_add(P[i]);
            let (x, o2) = x.overflowing_add(c as u64);
            r[i] = x;
            c = o1 | o2;
        }
        r
    }

    /// `a - b mod 2^1024` and whether it borrowed.
    pub fn sub_raw(a: &Fe, b: &Fe) -> (Fe, bool) {
        let mut r = [0u64; N];
        let mut bw = false;
        for i in 0..N {
            let (x, o1) = a[i].overflowing_sub(b[i]);
            let (x, o2) = x.overflowing_sub(bw as u64);
            r[i] = x;
            bw = o1 | o2;
        }
        (r, bw)
    }

    pub fn is_zero(a: &Fe) -> bool {
        a.iter().all(|&l| l == 0)
    }

    pub fn is_odd(a: &Fe) -> bool {
        a[0] & 1 == 1
    }

    /// `x^((p+1)/4) = x^(2^1022 - 26)`: in binary 1,017 ones then 00110, so
    /// `(x^(2^1017 - 1))^32 · x^6`. 1,022 squarings and 17 multiplications.
    pub fn root_pow(x: &Fe) -> Fe {
        // t_k = x^(2^k - 1); t_{m+n} = t_m^(2^n) · t_n.
        let t1 = *x;
        let t2 = mul(&sqr(&t1), &t1);
        let t4 = mul(&sqn(&t2, 2), &t2);
        let t8 = mul(&sqn(&t4, 4), &t4);
        let t16 = mul(&sqn(&t8, 8), &t8);
        let t32 = mul(&sqn(&t16, 16), &t16);
        let t64 = mul(&sqn(&t32, 32), &t32);
        let t128 = mul(&sqn(&t64, 64), &t64);
        let t256 = mul(&sqn(&t128, 128), &t128);
        let t512 = mul(&sqn(&t256, 256), &t256);
        let mut t = mul(&sqn(&t512, 256), &t256); // 768
        t = mul(&sqn(&t, 128), &t128); // 896
        t = mul(&sqn(&t, 64), &t64); // 960
        t = mul(&sqn(&t, 32), &t32); // 992
        t = mul(&sqn(&t, 16), &t16); // 1008
        t = mul(&sqn(&t, 8), &t8); // 1016
        t = mul(&sqr(&t), &t1); // 1017
        t = sqn(&t, 5); // x^(2^1022 - 32)
        mul(&t, &sqr(&t2)) // · x^6
    }

    /// The sloth square root of x (below p), as the number below p.
    pub fn seal(x: &Fe) -> Fe {
        let y = canon(&root_pow(x));
        let square = canon(&sqr(&y)) == *x;
        // A square takes its even root; a non-square takes the odd root of its negative.
        if is_zero(&y) || is_odd(&y) != square { y } else { sub_raw(&P, &y).0 }
    }

    /// One squaring, the inverse of [`seal`] (y below p).
    pub fn unseal(y: &Fe) -> Fe {
        let sq = canon(&sqr(y));
        if is_odd(y) && !is_zero(&sq) { sub_raw(&P, &sq).0 } else { sq }
    }

    /// Big-endian bytes (up to 128) as a number below 2^1024.
    pub fn from_be(b: &[u8]) -> Fe {
        debug_assert!(b.len() <= 8 * N);
        let mut full = [0u8; 8 * N];
        full[8 * N - b.len()..].copy_from_slice(b);
        let mut r = [0u64; N];
        for (i, limb) in r.iter_mut().enumerate() {
            let at = 8 * (N - 1 - i);
            *limb = u64::from_be_bytes(full[at..at + 8].try_into().unwrap());
        }
        r
    }

    /// 128 big-endian bytes.
    pub fn to_be(a: &Fe) -> [u8; 8 * N] {
        let mut out = [0u8; 8 * N];
        for (i, limb) in a.iter().enumerate() {
            let at = 8 * (N - 1 - i);
            out[at..at + 8].copy_from_slice(&limb.to_be_bytes());
        }
        out
    }
}

fn to_fe(x: &BigUint) -> Option<fp::Fe> {
    let d = x.to_u64_digits();
    if d.len() > fp::N {
        return None;
    }
    let mut r = [0u64; fp::N];
    r[..d.len()].copy_from_slice(&d);
    Some(r)
}

fn from_fe(a: &fp::Fe) -> BigUint {
    BigUint::from_bytes_be(&fp::to_be(a))
}

/// The slow direction: about 1,022 modular squarings.
pub fn seal_value(x: &BigUint) -> BigUint {
    debug_assert!(x < &field().p);
    match to_fe(x) {
        Some(v) if fp::canon(&v) == v => from_fe(&fp::seal(&v)),
        // Not below p: not a sealing input; answer exactly as the reference does.
        _ => slow::seal_value(x),
    }
}

/// The fast direction: one modular squaring.
pub fn unseal_value(y: &BigUint) -> BigUint {
    match to_fe(y) {
        Some(v) if fp::canon(&v) == v => from_fe(&fp::unseal(&v)),
        _ => slow::unseal_value(y),
    }
}

/// The 1024-bit mask bytes for leaf `index`.
fn mask_bytes(owner: &[u8; 32], segment: &[u8; 32], index: u64) -> [u8; 128] {
    let mut wide = [0u8; 128];
    for (ctr, half) in wide.chunks_mut(64).enumerate() {
        let mut h = Sha512::new();
        h.update(MASK_TAG);
        h.update(owner);
        h.update(segment);
        h.update(index.to_le_bytes());
        h.update([ctr as u8]);
        half.copy_from_slice(&h.finalize()[..]);
    }
    wide
}

fn mask_fe(owner: &[u8; 32], segment: &[u8; 32], index: u64) -> fp::Fe {
    fp::canon(&fp::from_be(&mask_bytes(owner, segment, index)))
}

/// The per-leaf mask `H(owner key ‖ segment id ‖ i)`, as a number below `p`.
pub fn mask(owner: &[u8; 32], segment: &[u8; 32], index: u64) -> BigUint {
    from_fe(&mask_fe(owner, segment, index))
}

/// Seal one data leaf under an owner key.
pub fn seal_leaf(owner: &[u8; 32], segment: &[u8; 32], index: u64, data: &[u8; DATA_LEAF]) -> [u8; SEALED_LEAF] {
    let x = fp::add(&fp::from_be(data), &mask_fe(owner, segment, index));
    fp::to_be(&fp::seal(&x))
}

/// Unseal one leaf. Fails when the bytes aren't a sealed data leaf for this owner and place.
pub fn unseal_leaf(
    owner: &[u8; 32],
    segment: &[u8; 32],
    index: u64,
    sealed: &[u8; SEALED_LEAF],
) -> Result<[u8; DATA_LEAF], SealError> {
    let y = fp::from_be(sealed);
    if fp::canon(&y) != y {
        return Err(SealError::OutOfRange);
    }
    let d = fp::sub(&fp::unseal(&y), &mask_fe(owner, segment, index));
    let bytes = fp::to_be(&d);
    if bytes[..SEALED_LEAF - DATA_LEAF].iter().any(|&b| b != 0) {
        return Err(SealError::NotData);
    }
    let mut out = [0u8; DATA_LEAF];
    out.copy_from_slice(&bytes[SEALED_LEAF - DATA_LEAF..]);
    Ok(out)
}

/// The first, num-bigint version of sealing: the reference the fixed-width code above is
/// tested against (and timed against by examples/sealbench.rs). Not for use on a hot path.
#[doc(hidden)]
pub mod slow {
    use super::*;

    pub fn seal_value(x: &BigUint) -> BigUint {
        let f = field();
        let y = x.modpow(&f.root_exp, &f.p);
        let square = (&y * &y) % &f.p == *x;
        if y.is_zero() || is_odd(&y) != square {
            y
        } else {
            &f.p - y
        }
    }

    pub fn unseal_value(y: &BigUint) -> BigUint {
        let f = field();
        let sq = (y * y) % &f.p;
        if is_odd(y) && !sq.is_zero() {
            &f.p - sq
        } else {
            sq
        }
    }

    pub fn mask(owner: &[u8; 32], segment: &[u8; 32], index: u64) -> BigUint {
        BigUint::from_bytes_be(&mask_bytes(owner, segment, index)) % &field().p
    }

    fn to_sealed(v: &BigUint) -> [u8; SEALED_LEAF] {
        let raw = v.to_bytes_be();
        let mut out = [0u8; SEALED_LEAF];
        out[SEALED_LEAF - raw.len()..].copy_from_slice(&raw);
        out
    }

    pub fn seal_leaf(owner: &[u8; 32], segment: &[u8; 32], index: u64, data: &[u8; DATA_LEAF]) -> [u8; SEALED_LEAF] {
        let f = field();
        let x = (BigUint::from_bytes_be(data) + mask(owner, segment, index)) % &f.p;
        to_sealed(&seal_value(&x))
    }

    pub fn unseal_leaf(
        owner: &[u8; 32],
        segment: &[u8; 32],
        index: u64,
        sealed: &[u8; SEALED_LEAF],
    ) -> Result<[u8; DATA_LEAF], SealError> {
        let f = field();
        let y = BigUint::from_bytes_be(sealed);
        if y >= f.p {
            return Err(SealError::OutOfRange);
        }
        let x = unseal_value(&y);
        let d = (x + &f.p - mask(owner, segment, index)) % &f.p;
        if d.bits() > (DATA_LEAF * 8) as u64 {
            return Err(SealError::NotData);
        }
        let raw = d.to_bytes_be();
        let mut out = [0u8; DATA_LEAF];
        out[DATA_LEAF - raw.len()..].copy_from_slice(&raw);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rnd(seed: u64, n: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let mut ctr = 0u64;
        while out.len() < n {
            let mut h = Sha512::new();
            h.update(seed.to_le_bytes());
            h.update(ctr.to_le_bytes());
            out.extend_from_slice(&h.finalize()[..]);
            ctr += 1;
        }
        out.truncate(n);
        out
    }

    #[test]
    fn the_prime_is_prime_and_3_mod_4() {
        let p = &field().p;
        assert_eq!(p % BigUint::from(4u32), BigUint::from(3u32));
        assert_eq!(p.bits(), 1024);
        // Miller-Rabin with fixed bases.
        let one = BigUint::one();
        let pm1 = p - &one;
        let s = pm1.trailing_zeros().unwrap();
        let d = &pm1 >> s;
        for a in [2u32, 3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37] {
            let mut x = BigUint::from(a).modpow(&d, p);
            if x == one || x == pm1 {
                continue;
            }
            let mut ok = false;
            for _ in 1..s {
                x = (&x * &x) % p;
                if x == pm1 {
                    ok = true;
                    break;
                }
            }
            assert!(ok, "base {a} says composite");
        }
    }

    #[test]
    fn seal_and_unseal_are_inverse_permutations() {
        let p = &field().p;
        let mut edge = vec![BigUint::zero(), BigUint::one(), BigUint::from(2u32), p - 1u32, p - 2u32];
        for i in 0..40 {
            edge.push(BigUint::from_bytes_be(&rnd(i, 128)) % p);
        }
        let (mut even, mut odd) = (0, 0);
        for x in &edge {
            let y = seal_value(x);
            assert!(&y < p);
            assert_eq!(&unseal_value(&y), x, "unseal(seal(x)) = x");
            assert_eq!(&seal_value(&unseal_value(x)), x, "seal(unseal(y)) = y");
            if is_odd(&y) { odd += 1 } else { even += 1 }
        }
        assert!(even > 5 && odd > 5, "both squares and non-squares were covered");
    }

    #[test]
    fn leaves_round_trip_and_depend_on_owner_segment_and_place() {
        let (o1, o2) = ([1u8; 32], [2u8; 32]);
        let seg = [9u8; 32];
        for i in 0..20u64 {
            let mut d = [0u8; DATA_LEAF];
            d.copy_from_slice(&rnd(100 + i, DATA_LEAF));
            let s = seal_leaf(&o1, &seg, i, &d);
            assert_eq!(unseal_leaf(&o1, &seg, i, &s).unwrap(), d);
            assert_ne!(s, seal_leaf(&o2, &seg, i, &d), "another owner's copy differs");
            assert_ne!(s, seal_leaf(&o1, &[8u8; 32], i, &d), "another segment differs");
            assert_ne!(s, seal_leaf(&o1, &seg, i + 1, &d), "another place differs");
            // Under the wrong owner it unseals to something else, or to nothing.
            assert_ne!(unseal_leaf(&o2, &seg, i, &s).ok(), Some(d));
        }
        for d in [[0u8; DATA_LEAF], [0xffu8; DATA_LEAF]] {
            let s = seal_leaf(&o1, &seg, 7, &d);
            assert_eq!(unseal_leaf(&o1, &seg, 7, &s).unwrap(), d);
        }
    }

    #[test]
    fn bytes_that_are_not_a_sealed_leaf_are_refused() {
        assert_eq!(unseal_leaf(&[1; 32], &[9; 32], 0, &[0xff; SEALED_LEAF]), Err(SealError::OutOfRange));
        // Random bytes below p almost never unseal to a 127-byte leaf (chance 1 in 256).
        let mut refused = 0;
        for i in 0..64u64 {
            let mut s = [0u8; SEALED_LEAF];
            s.copy_from_slice(&rnd(900 + i, SEALED_LEAF));
            s[0] &= 0x7f;
            if unseal_leaf(&[1; 32], &[9; 32], i, &s) == Err(SealError::NotData) {
                refused += 1;
            }
        }
        assert!(refused >= 60);
    }

    /// 128 bytes where each limb is random, 0, all ones, or small: carries run the whole width.
    fn shaped(seed: u64) -> [u8; 128] {
        let r = rnd(seed, 128 + 16);
        let mut out = [0u8; 128];
        for i in 0..16 {
            let limb = &mut out[8 * i..8 * i + 8];
            match r[128 + i] % 6 {
                0 => limb.fill(0),
                1 => limb.fill(0xff),
                2 => limb[7] = r[8 * i],
                _ => limb.copy_from_slice(&r[8 * i..8 * i + 8]),
            }
        }
        out
    }

    fn edge_values() -> Vec<BigUint> {
        let p = &field().p;
        let two = BigUint::from(2u32);
        let mut v: Vec<BigUint> = (0u32..6).map(BigUint::from).collect();
        for k in 1u32..8 {
            v.push(p - k);
        }
        v.push((p - 1u32) / &two);
        v.push((p + 1u32) / &two);
        v.push(BigUint::one() << 1023usize);
        v.push((BigUint::one() << 1016usize) - 1u32);
        v.push(BigUint::one() << 1016usize);
        v.push(p - (BigUint::one() << 64usize));
        v.push(BigUint::from(u64::MAX));
        v.push(BigUint::one() << 64usize);
        v
    }

    fn below_p(seed: u64) -> BigUint {
        let b = if seed % 2 == 0 { rnd(seed, 128) } else { shaped(seed).to_vec() };
        BigUint::from_bytes_be(&b) % &field().p
    }

    #[test]
    fn fast_field_matches_bignum_on_everything_below_2_1024() {
        let p = &field().p;
        // Values at and above p (up to 2^1024 - 1) too: the field code keeps those between steps.
        let mut vals = edge_values();
        for k in 0u32..=105 {
            vals.push((BigUint::one() << 1024usize) - 1u32 - k);
        }
        for i in 0..3000u64 {
            let b = if i % 2 == 0 { rnd(50_000 + i, 128) } else { shaped(50_000 + i).to_vec() };
            vals.push(BigUint::from_bytes_be(&b));
        }
        let root_exp = (p + 1u32) >> 2usize;
        for (n, a) in vals.iter().enumerate() {
            let fa = to_fe(a).unwrap();
            let b = &vals[(n * 7 + 3) % vals.len()];
            let fb = to_fe(b).unwrap();
            assert_eq!(from_fe(&fp::canon(&fa)), a % p, "canon");
            assert_eq!(from_fe(&fp::canon(&fp::sqr(&fa))), (a * a) % p, "sqr");
            assert_eq!(from_fe(&fp::canon(&fp::mul(&fa, &fb))), (a * b) % p, "mul");
            if n % 10 == 0 {
                assert_eq!(from_fe(&fp::canon(&fp::root_pow(&fa))), a.modpow(&root_exp, p), "root_pow");
            }
            let (ca, cb) = (fp::canon(&fa), fp::canon(&fb));
            assert_eq!(from_fe(&fp::add(&ca, &cb)), (a % p + b % p) % p, "add");
            assert_eq!(from_fe(&fp::sub(&ca, &cb)), (a % p + p - b % p) % p, "sub");
        }
    }

    #[test]
    fn fast_seal_matches_the_bignum_seal() {
        let p = &field().p;
        let mut vals = edge_values();
        for i in 0..20_000u64 {
            vals.push(below_p(1_000_000 + i));
        }
        for x in &vals {
            assert!(x < p);
            let y = seal_value(x);
            assert_eq!(y, slow::seal_value(x), "seal {x:x}");
            assert_eq!(unseal_value(x), slow::unseal_value(x), "unseal {x:x}");
            assert_eq!(&unseal_value(&y), x);
        }
        // Not below p: still the reference's answer.
        for y in [p.clone(), p + 1u32, (BigUint::one() << 1024usize) - 1u32, BigUint::one() << 1030usize] {
            assert_eq!(unseal_value(&y), slow::unseal_value(&y));
        }
    }

    #[test]
    fn fast_leaves_match_the_bignum_leaves() {
        let mut datas: Vec<[u8; DATA_LEAF]> = vec![[0; DATA_LEAF], [0xff; DATA_LEAF]];
        for i in 0..2000u64 {
            let src = if i % 2 == 0 { rnd(200_000 + i, DATA_LEAF) } else { shaped(200_000 + i)[1..].to_vec() };
            datas.push(src.try_into().unwrap());
        }
        for (i, d) in datas.iter().enumerate() {
            let (o, seg) = (rnd(300_000 + i as u64, 32).try_into().unwrap(), rnd(400_000 + i as u64, 32).try_into().unwrap());
            let at = (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            assert_eq!(mask(&o, &seg, at), slow::mask(&o, &seg, at));
            let s = seal_leaf(&o, &seg, at, d);
            assert_eq!(s, slow::seal_leaf(&o, &seg, at, d), "leaf {i}");
            assert_eq!(unseal_leaf(&o, &seg, at, &s), Ok(*d));
            // Other bytes: refused (or not) exactly as before.
            let other: [u8; SEALED_LEAF] = if i % 2 == 0 { rnd(500_000 + i as u64, SEALED_LEAF).try_into().unwrap() } else { shaped(500_000 + i as u64) };
            assert_eq!(unseal_leaf(&o, &seg, at, &other), slow::unseal_leaf(&o, &seg, at, &other));
        }
        let o = [1u8; 32];
        let p = fp::to_be(&fp::P);
        let mut p1 = p;
        p1[SEALED_LEAF - 1] -= 1;
        for s in [p, p1, [0xff; SEALED_LEAF], [0; SEALED_LEAF]] {
            assert_eq!(unseal_leaf(&o, &o, 3, &s), slow::unseal_leaf(&o, &o, 3, &s));
        }
        // A mask's 1024 bits at or above p.
        for w in [p, [0xff; 128]] {
            assert_eq!(from_fe(&fp::canon(&fp::from_be(&w))), BigUint::from_bytes_be(&w) % &field().p);
        }
    }
}
