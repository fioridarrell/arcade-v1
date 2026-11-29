//! Measures what docs/ARCADECHAIN.md §3.4 estimates: the cost of sealing and unsealing, on one core,
//! for the fixed-width field code and the first num-bigint version (sloth::slow).
//! Run: cargo run --release -p arcade-arc --example sealbench

use arcade_arc::sloth::{seal_leaf, slow, unseal_leaf, DATA_LEAF, SEALED_LEAF};
use std::time::Instant;

type Seal = fn(&[u8; 32], &[u8; 32], u64, &[u8; DATA_LEAF]) -> [u8; SEALED_LEAF];

fn main() {
    let (owner, seg) = ([7u8; 32], [3u8; 32]);
    let n = 2_000u64;
    let leaves: Vec<[u8; DATA_LEAF]> = (0..n).map(|i| [(i % 251) as u8 ^ 0x5a; DATA_LEAF]).collect();
    let per_gib = (1u64 << 30) as f64 / DATA_LEAF as f64;

    let time = |f: Seal| {
        let t = Instant::now();
        let sealed: Vec<_> = leaves.iter().enumerate().map(|(i, d)| f(&owner, &seg, i as u64, d)).collect();
        (t.elapsed().as_secs_f64() / n as f64, sealed)
    };
    let (old_s, old_sealed) = time(slow::seal_leaf);
    let (seal_s, sealed) = time(seal_leaf);
    assert_eq!(old_sealed, sealed, "both versions seal to the same bytes");

    let t = Instant::now();
    for _ in 0..20 {
        for (i, s) in sealed.iter().enumerate() {
            assert_eq!(&unseal_leaf(&owner, &seg, i as u64, s).unwrap(), &leaves[i]);
        }
    }
    let unseal_s = t.elapsed().as_secs_f64() / (20 * n) as f64;

    println!("seal (old): {:.0} ns per leaf  -> {:.2} core-hours per GiB", old_s * 1e9, old_s * per_gib / 3600.0);
    println!("seal (new): {:.0} ns per leaf  -> {:.2} core-hours per GiB  ({:.2}x faster)", seal_s * 1e9, seal_s * per_gib / 3600.0, old_s / seal_s);
    println!("unseal:     {:.0} ns per leaf  -> {:.1} s per GiB on one core", unseal_s * 1e9, unseal_s * per_gib);
    println!("ratio:      {:.0}x", seal_s / unseal_s);
}
