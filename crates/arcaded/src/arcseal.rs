//! Sealed copies (docs/ARCADECHAIN.md §3, build step 3): this arcade seals a confirmed segment
//! of a chain it keeps with its own key, keeps only the sealed copy, and reads (and proves)
//! leaves from it.
//!
//! Files, under <home>/arc/<net>/sealed/<segment id hex>/:
//!   sealed.bin     every leaf sealed (sloth::seal_leaf), 128 bytes each, in leaf order
//!   tree.cache     the two Merkle trees' subtree roots (a few KB). The replica root is over the
//!                  sealed leaves; the catalog root is over the data leaves (one unsealing each,
//!                  with the owner's key). Both are fixed by sealed.bin, so the per-leaf hash
//!                  files are not kept: a proof rebuilds one chunk of them (merkle::SUBTREE_BLOCK
//!                  leaves) and reads the rest from here.
//!   replica.json   {chain, family, first, last, bytes, leaves, segment, root, replica_root, sealed_at}
//! A segment sealed earlier may still have sealed.hashes and data.hashes, one hash per leaf.
//! Those are checked against replica.json, written out as tree.cache, read back, and only then
//! removed. A file that doesn't match is left where it is.
//! A segment is of a family: 0 the blocks, others an index's journals (arcade_chaindb::journal).
//! While sealing, the segment's bytes are written to data.bin first (it goes once sealed: one
//! copy on disk). The work is split over every core.

use crate::node::Node;
use arcade_arc::block::Opened;
use arcade_arc::merkle::{self, Hash, RootBuilder, SubtreeBuilder, SubtreeCache};
use arcade_arc::params::Net;
use arcade_arc::sloth::{self, DATA_LEAF, SEALED_LEAF};
use arcade_chain::params::ChainParams;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

/// A replica this arcade holds.
#[derive(Clone, Debug)]
pub struct Replica {
    pub chain: String,
    pub family: u8,
    pub first: u64,
    pub last: u64,
    pub bytes: u64,
    pub leaves: u64,
    pub segment: Hash,
    pub root: Hash,
    pub replica_root: Hash,
    /// The segment's place (block::slot): every leaf is sealed under it.
    pub mask: Hash,
    pub dir: PathBuf,
}

/// What a sealing run is doing: (what, done, in all, which heights). `what` is the segment id hex (arc.seal) or a
/// text such as "pep blocks 0..=999" (the automatic sealer); which heights it is on, when known, so a status can
/// match it to a listed segment whatever the text says.
static SEALING: Mutex<Option<Busy>> = Mutex::new(None);

/// The heights a sealing run is on: (chain key, family, first, last).
pub type SealAt = (String, u8, u64, u64);
/// A sealing run: (what, done, in all, which heights).
pub type Busy = (String, u64, u64, Option<SealAt>);

/// Positioned read/write. Linux uses the kernel's `pread`/`pwrite`. Windows has the same
/// operations under different names (`seek_read` / `seek_write`).
pub(crate) fn read_exact_at(f: &std::fs::File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::FileExt::read_exact_at(f, buf, offset)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let mut rest = &mut *buf;
        let mut at = offset;
        while !rest.is_empty() {
            let n = f.seek_read(rest, at)?;
            if n == 0 {
                return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "short read"));
            }
            at += n as u64;
            rest = &mut rest[n..];
        }
        Ok(())
    }
}

fn write_all_at(f: &std::fs::File, buf: &[u8], offset: u64) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::FileExt::write_all_at(f, buf, offset)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let mut rest = buf;
        let mut at = offset;
        while !rest.is_empty() {
            let n = f.seek_write(rest, at)?;
            if n == 0 {
                return Err(std::io::Error::new(std::io::ErrorKind::WriteZero, "short write"));
            }
            at += n as u64;
            rest = &rest[n..];
        }
        Ok(())
    }
}

pub fn dir_of(node: &Node, net: &Net, segment: &Hash) -> PathBuf {
    node.home.join("arc").join(net.key).join("sealed").join(hex::encode(segment))
}

fn hash_hex(s: &str) -> Option<Hash> {
    hex::decode(s).ok()?.try_into().ok()
}

fn read_replica(dir: &std::path::Path) -> Option<Replica> {
    let v: Value = serde_json::from_slice(&std::fs::read(dir.join("replica.json")).ok()?).ok()?;
    Some(Replica {
        chain: v["chain"].as_str()?.to_string(),
        family: v["family"].as_u64().unwrap_or(0) as u8,
        first: v["first"].as_u64()?,
        last: v["last"].as_u64()?,
        bytes: v["bytes"].as_u64()?,
        leaves: v["leaves"].as_u64()?,
        segment: hash_hex(v["segment"].as_str()?)?,
        root: hash_hex(v["root"].as_str()?)?,
        replica_root: hash_hex(v["replica_root"].as_str()?)?,
        // A replica sealed before leaves were masked by the segment's place has none: it isn't read (sealed again).
        mask: hash_hex(v["mask"].as_str()?)?,
        dir: dir.to_path_buf(),
    })
}

/// Every finished replica this arcade holds on `net` (kept in memory; read again after a seal).
pub fn replicas(node: &Node, net: &Net) -> Vec<Replica> {
    if let Some(v) = CACHE.lock().unwrap().clone() {
        return v;
    }
    let v = replicas_on_disk(node, net);
    *CACHE.lock().unwrap() = Some(v.clone());
    v
}

static CACHE: Mutex<Option<Vec<Replica>>> = Mutex::new(None);

/// The replica list changed (a seal finished, a chain was removed).
pub fn forget_cache() {
    *CACHE.lock().unwrap() = None;
}

fn replicas_on_disk(node: &Node, net: &Net) -> Vec<Replica> {
    let base = node.home.join("arc").join(net.key).join("sealed");
    let Ok(rd) = std::fs::read_dir(&base) else { return Vec::new() };
    let mut out: Vec<Replica> = rd.filter_map(|e| read_replica(&e.ok()?.path())).collect();
    out.sort_by_key(|r| (r.chain.clone(), r.family, r.first));
    // Old leaf-hash files are folded in here, once, so the disk comes back without waiting for
    // each segment to be opened. A segment whose files don't check out is left as it was.
    for r in &out {
        if r.dir.join("data.hashes").exists() || r.dir.join("sealed.hashes").exists() {
            if let Err(e) = migrate_hash_files(r) {
                eprintln!(
                    "arc: leaf hashes of {} stayed in place: {e}",
                    hex::encode(&r.segment[..8])
                );
            }
        }
    }
    out
}

pub fn set_sealing(v: Option<(String, u64, u64)>) {
    *SEALING.lock().unwrap() = v.map(|(w, d, o)| (w, d, o, None));
}

/// A sealing run, with the heights it is on.
pub fn set_sealing_at(what: String, done: u64, of: u64, at: SealAt) {
    *SEALING.lock().unwrap() = Some((what, done, of, Some(at)));
}

pub fn sealing() -> Option<(String, u64, u64)> {
    SEALING.lock().unwrap().clone().map(|(w, d, o, _)| (w, d, o))
}

/// A sealing run and the heights it is on (None while not known yet).
pub fn sealing_at() -> Option<Busy> {
    SEALING.lock().unwrap().clone()
}

/// Seal one segment (its catalog entry's fields) under this arcade's key. Blocks the caller
/// for as long as it takes (run it on its own thread). The replica, or why not.
#[allow(clippy::too_many_arguments)]
pub fn seal(node: &Node, net: &Net, p: &ChainParams, family: u8, segment: Hash, first: u64, last: u64, bytes: u64, root: Hash) -> Result<Replica, String> {
    let dir = dir_of(node, net, &segment);
    if let Some(r) = read_replica(&dir) {
        return Ok(r);
    }
    {
        let mut s = SEALING.lock().unwrap();
        if s.is_some() {
            return Err("another segment is being sealed".into());
        }
        *s = Some((hex::encode(segment), 0, bytes.div_ceil(DATA_LEAF as u64), Some((p.key.to_string(), family, first, last))));
    }
    let r = seal_into(node, p, family, &dir, segment, first, last, bytes, root);
    *SEALING.lock().unwrap() = None;
    forget_cache();
    if r.is_err() {
        let _ = std::fs::remove_dir_all(&dir);
    }
    r
}

#[allow(clippy::too_many_arguments)]
fn seal_into(node: &Node, p: &ChainParams, family: u8, dir: &std::path::Path, segment: Hash, first: u64, last: u64, bytes: u64, root: Hash) -> Result<Replica, String> {
    let io = |e: std::io::Error| format!("{}: {e}", dir.display());
    std::fs::create_dir_all(dir).map_err(io)?;
    let mask = arcade_arc::block::slot(&crate::arcsvc::defined_net().map(|d| d.0).ok_or("no ARCADE chain here")?, p.key, family, first);
    // 1. The segment's bytes as one file (blocks, then the table), checked against the root.
    let data_path = dir.join("data.bin");
    {
        let mut sizes = Vec::new();
        let mut f = std::io::BufWriter::new(std::fs::File::create(&data_path).map_err(io)?);
        use std::io::Write;
        for h in first..=last {
            let u = unit(node, p, family, h)?;
            sizes.push(u.len() as u64);
            f.write_all(&u).map_err(io)?;
        }
        f.write_all(&arcade_arc::segment::table(&sizes)).map_err(io)?;
        f.flush().map_err(io)?;
    }
    let data = std::fs::File::open(&data_path).map_err(io)?;
    let have = data.metadata().map_err(io)?.len();
    if have != bytes {
        return Err(format!("the blocks make {have} bytes, the catalog says {bytes}"));
    }
    let leaves = bytes.div_ceil(DATA_LEAF as u64);
    let leaf_at = |i: u64| -> std::io::Result<[u8; DATA_LEAF]> {
        let mut l = [0u8; DATA_LEAF];
        let at = i * DATA_LEAF as u64;
        let n = (bytes - at).min(DATA_LEAF as u64) as usize;
        read_exact_at(&data, &mut l[..n], at)?;
        Ok(l)
    };
    // 2. Seal every leaf, on the cores the CPU level allows (crate::cpu); each leaf goes to its place in sealed.bin.
    let me = node.identity.verifying_key().to_bytes();
    let sealed = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(dir.join("sealed.bin")).map_err(io)?;
    sealed.set_len(leaves * SEALED_LEAF as u64).map_err(io)?;
    let done = AtomicU64::new(0);
    let next = AtomicU64::new(0);
    let threads = crate::cpu::cores();
    const CHUNK: u64 = 256;
    let failed: Mutex<Option<String>> = Mutex::new(None);
    std::thread::scope(|sc| {
        for _ in 0..threads {
            sc.spawn(|| loop {
                arcade_chaindb::cpushare::pace();
                let start = next.fetch_add(CHUNK, Ordering::Relaxed);
                if start >= leaves || failed.lock().unwrap().is_some() {
                    return;
                }
                let end = (start + CHUNK).min(leaves);
                let mut out = Vec::with_capacity(((end - start) as usize) * SEALED_LEAF);
                // This core's time on the seals alone (the seal speed sysinfo.rs reports, measured).
                let mut busy = std::time::Duration::ZERO;
                for i in start..end {
                    match leaf_at(i) {
                        Ok(l) => {
                            let t = std::time::Instant::now();
                            let s = sloth::seal_leaf(&me, &mask, i, &l);
                            busy += t.elapsed();
                            out.extend_from_slice(&s);
                        }
                        Err(e) => {
                            *failed.lock().unwrap() = Some(e.to_string());
                            return;
                        }
                    }
                }
                crate::sysinfo::note_seal((end - start) * DATA_LEAF as u64, busy.as_nanos() as u64);
                if let Err(e) = write_all_at(&sealed, &out, start * SEALED_LEAF as u64) {
                    *failed.lock().unwrap() = Some(e.to_string());
                    return;
                }
                let d = done.fetch_add(end - start, Ordering::Relaxed) + end - start;
                if let Some(s) = SEALING.lock().unwrap().as_mut() {
                    s.1 = d;
                }
            });
        }
    });
    if let Some(e) = failed.into_inner().unwrap() {
        return Err(format!("sealing: {e}"));
    }
    sealed.sync_all().map_err(io)?;
    // 3. Both trees' roots, and the subtree cache a proof rebuilds from. The per-leaf hashes are
    //    not written: each one is the hash of a sealed leaf, or of that leaf unsealed.
    let mut data_tree = TreePass::new(leaves)?;
    let mut sealed_tree = TreePass::new(leaves)?;
    let mut s = [0u8; SEALED_LEAF];
    for i in 0..leaves {
        data_tree.push(merkle::leaf_hash(&leaf_at(i).map_err(io)?))?;
        read_exact_at(&sealed, &mut s, i * SEALED_LEAF as u64).map_err(io)?;
        sealed_tree.push(merkle::leaf_hash(&s))?;
    }
    let (data_root, data_cache) = data_tree.finish()?;
    if data_root != root {
        return Err("the blocks here don't make the catalog's root".into());
    }
    let (replica_root, sealed_cache) = sealed_tree.finish()?;
    commit_cache(dir, &encode_cache(&data_cache, &sealed_cache)?)?;
    // 4. One copy on disk: the unsealed bytes go.
    drop(data);
    std::fs::remove_file(&data_path).map_err(io)?;
    let v = json!({"chain": p.key, "family": family, "first": first, "last": last, "bytes": bytes, "leaves": leaves, "segment": hex::encode(segment),
                   "root": hex::encode(root), "replica_root": hex::encode(replica_root), "mask": hex::encode(mask), "sealed_at": arcade_app::now()});
    std::fs::write(dir.join("replica.json"), v.to_string()).map_err(io)?;
    read_replica(dir).ok_or_else(|| "replica.json unreadable".into())
}

fn unit(node: &Node, p: &ChainParams, family: u8, h: u64) -> Result<Vec<u8>, String> {
    crate::arcseg::unit_bytes(node, p, family, h as u32).ok_or_else(|| format!("{} block {h} (family {family}) isn't here", p.name))
}

fn hashes(path: &std::path::Path) -> Result<Vec<Hash>, String> {
    let b = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(b.chunks_exact(32).map(|c| c.try_into().unwrap()).collect())
}

// ---------------- subtree cache (tree.cache) ----------------
//
// A segment used to keep every leaf hash of both trees: data.hashes for the catalog root and
// sealed.hashes for the replica root, 32 bytes a leaf, about a third of the sealed bytes. Those
// hashes are public and fixed by sealed.bin (a sealed leaf hashes as it stands; a data leaf is
// one unsealing, then the same hash). tree.cache keeps the root of each RFC 6962 subtree of at
// most merkle::SUBTREE_BLOCK leaves, for both trees. An opening recomputes that one chunk.

const TREE_CACHE: &str = "tree.cache";
const TREE_MAGIC: &[u8; 8] = b"ARC1TREE";
const TREE_VERSION: u32 = 1;
/// One writer of tree.cache at a time (a seal finishing and a migration of another segment).
static TREE_WRITE: Mutex<()> = Mutex::new(());
/// Hash files that don't match a verified cache, so they are not read again this run.
static HASH_LEFT: Mutex<std::collections::BTreeSet<PathBuf>> =
    Mutex::new(std::collections::BTreeSet::new());

/// Both roots, built one leaf at a time: the full root, and the subtree cache that must make it.
struct TreePass {
    full: RootBuilder,
    sub: SubtreeBuilder,
}

impl TreePass {
    fn new(leaves: u64) -> Result<Self, String> {
        Ok(Self {
            full: RootBuilder::new(),
            sub: SubtreeBuilder::new(leaves, merkle::SUBTREE_BLOCK).map_err(|e| e.to_string())?,
        })
    }

    fn push(&mut self, hash: Hash) -> Result<(), String> {
        self.full.push_hash(hash);
        self.sub.push_hash(hash).map_err(|e| e.to_string())?;
        Ok(())
    }

    fn finish(self) -> Result<(Hash, SubtreeCache), String> {
        let root = self.full.finish().map_err(|e| e.to_string())?;
        let cache = self.sub.finish().map_err(|e| e.to_string())?;
        if cache.root().map_err(|e| e.to_string())? != root {
            return Err("the subtree roots don't make the tree's root".into());
        }
        Ok((root, cache))
    }
}

fn encode_cache(data: &SubtreeCache, sealed: &SubtreeCache) -> Result<Vec<u8>, String> {
    if data.leaves != sealed.leaves
        || data.block != sealed.block
        || data.ranges != sealed.ranges
        || data.block != merkle::SUBTREE_BLOCK
    {
        return Err("the two trees don't cover the same leaves".into());
    }
    let n = data.ranges.len();
    if data.roots.len() != n || sealed.roots.len() != n || n > u32::MAX as usize {
        return Err("a tree's roots don't match its ranges".into());
    }
    let mut v = Vec::with_capacity(28 + n * 76);
    v.extend_from_slice(TREE_MAGIC);
    v.extend_from_slice(&TREE_VERSION.to_le_bytes());
    v.extend_from_slice(&data.leaves.to_le_bytes());
    v.extend_from_slice(&(data.block as u32).to_le_bytes());
    v.extend_from_slice(&(n as u32).to_le_bytes());
    for i in 0..n {
        let (start, len) = data.ranges[i];
        v.extend_from_slice(&start.to_le_bytes());
        v.extend_from_slice(&len.to_le_bytes());
        v.extend_from_slice(&data.roots[i]);
        v.extend_from_slice(&sealed.roots[i]);
    }
    Ok(v)
}

fn decode_cache(bytes: &[u8]) -> Result<(SubtreeCache, SubtreeCache), String> {
    if bytes.len() < 28 || &bytes[..8] != TREE_MAGIC {
        return Err("not a tree cache".into());
    }
    let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    if version != TREE_VERSION {
        return Err(format!("tree cache version {version}"));
    }
    let leaves = u64::from_le_bytes(bytes[12..20].try_into().unwrap());
    let block = u32::from_le_bytes(bytes[20..24].try_into().unwrap()) as u64;
    let count = u32::from_le_bytes(bytes[24..28].try_into().unwrap()) as usize;
    let need = count
        .checked_mul(76)
        .and_then(|n| n.checked_add(28))
        .ok_or("tree cache too large")?;
    if bytes.len() != need {
        return Err("tree cache has the wrong length".into());
    }
    if block != merkle::SUBTREE_BLOCK {
        return Err("tree cache was built for a different chunk size".into());
    }
    let expect = merkle::subtree_ranges(leaves, block);
    if expect.len() != count {
        return Err("tree cache doesn't cover this many leaves".into());
    }
    let mut ranges = Vec::with_capacity(count);
    let mut data_roots = Vec::with_capacity(count);
    let mut sealed_roots = Vec::with_capacity(count);
    for i in 0..count {
        let at = 28 + i * 76;
        let start = u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
        let len = u32::from_le_bytes(bytes[at + 8..at + 12].try_into().unwrap());
        if (start, len) != expect[i] {
            return Err("tree cache ranges are not this tree's".into());
        }
        let mut data = [0u8; 32];
        let mut sealed = [0u8; 32];
        data.copy_from_slice(&bytes[at + 12..at + 44]);
        sealed.copy_from_slice(&bytes[at + 44..at + 76]);
        ranges.push((start, len));
        data_roots.push(data);
        sealed_roots.push(sealed);
    }
    Ok((
        SubtreeCache {
            leaves,
            block,
            ranges: ranges.clone(),
            roots: data_roots,
        },
        SubtreeCache {
            leaves,
            block,
            ranges,
            roots: sealed_roots,
        },
    ))
}

/// Write `bytes` as tree.cache and read it back before returning. The caller deletes any old
/// hash files only after this says the cache is the bytes it wrote.
fn commit_cache(dir: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = dir.join("tree.cache.tmp");
    {
        let mut f = std::fs::File::create(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
        use std::io::Write;
        f.write_all(bytes).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
    }
    rename_retrying(&tmp, &dir.join(TREE_CACHE), MOVE_TRIES, &mut fs_rename)
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    let got = std::fs::read(dir.join(TREE_CACHE)).map_err(|e| e.to_string())?;
    if got != bytes {
        return Err("tree.cache didn't read back".into());
    }
    Ok(())
}

fn read_valid_cache(r: &Replica) -> Option<(SubtreeCache, SubtreeCache)> {
    let (data, sealed) = decode_cache(&std::fs::read(r.dir.join(TREE_CACHE)).ok()?).ok()?;
    if data.leaves != r.leaves || sealed.leaves != r.leaves {
        return None;
    }
    (data.root().ok()? == r.root && sealed.root().ok()? == r.replica_root).then_some((data, sealed))
}

/// One old hash file, checked chunk by chunk against [`merkle::root`] of those leaves.
fn cache_from_hash_file(path: &Path, leaves: u64) -> Result<(SubtreeCache, Hash), String> {
    let f = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    let expect = leaves.checked_mul(32).ok_or("too many leaves")?;
    if len != expect {
        return Err(format!(
            "{} has {len} bytes, not {leaves} leaf hashes",
            path.display()
        ));
    }
    let mut builder =
        SubtreeBuilder::new(leaves, merkle::SUBTREE_BLOCK).map_err(|e| e.to_string())?;
    let mut full = RootBuilder::new();
    for (start, n) in merkle::subtree_ranges(leaves, merkle::SUBTREE_BLOCK) {
        let mut buf = vec![0u8; n as usize * 32];
        read_exact_at(&f, &mut buf, start * 32).map_err(|e| format!("{}: {e}", path.display()))?;
        let hashes: Vec<Hash> = buf
            .chunks_exact(32)
            .map(|c| c.try_into().unwrap())
            .collect();
        let want = merkle::root(&hashes).map_err(|e| e.to_string())?;
        let mut finished = None;
        for h in &hashes {
            full.push_hash(*h);
            finished = builder.push_hash(*h).map_err(|e| e.to_string())?;
        }
        if finished != Some(want) {
            return Err(format!(
                "{}: a subtree root doesn't match its leaves",
                path.display()
            ));
        }
    }
    let cache = builder.finish().map_err(|e| e.to_string())?;
    let root = full.finish().map_err(|e| e.to_string())?;
    if cache.root().map_err(|e| e.to_string())? != root {
        return Err(format!(
            "{}: the subtree roots don't make the file's root",
            path.display()
        ));
    }
    Ok((cache, root))
}

/// Delete `path` only when it is exactly `cache` (the same roots). A file that isn't is left,
/// and not read again this run.
fn remove_if_same(path: &Path, cache: &SubtreeCache, root: Hash) -> Result<(), String> {
    if !path.exists() || HASH_LEFT.lock().unwrap().contains(path) {
        return Ok(());
    }
    match cache_from_hash_file(path, cache.leaves) {
        Ok((got, file_root)) if got == *cache && file_root == root => {
            std::fs::remove_file(path).map_err(|e| format!("{}: {e}", path.display()))
        }
        _ => {
            if HASH_LEFT.lock().unwrap().insert(path.to_path_buf()) {
                eprintln!(
                    "arc: {} doesn't match tree.cache; left in place",
                    path.display()
                );
            }
            Ok(())
        }
    }
}

/// Fold data.hashes and sealed.hashes into tree.cache, when both are here and they are this
/// replica's trees. Ok(None) when there is nothing to fold. A file is removed only after the
/// cache has been read back and the file matches it. Ok holds the cache now on disk.
fn migrate_hash_files(r: &Replica) -> Result<Option<(SubtreeCache, SubtreeCache)>, String> {
    let _g = TREE_WRITE.lock().unwrap();
    let data_path = r.dir.join("data.hashes");
    let sealed_path = r.dir.join("sealed.hashes");
    let have_data = data_path.exists();
    let have_sealed = sealed_path.exists();
    if !have_data && !have_sealed {
        return Ok(None);
    }
    if let Some((data, sealed)) = read_valid_cache(r) {
        remove_if_same(&data_path, &data, r.root)?;
        remove_if_same(&sealed_path, &sealed, r.replica_root)?;
        return Ok(Some((data, sealed)));
    }
    if !have_data || !have_sealed {
        return Err("only one of data.hashes and sealed.hashes is here".into());
    }
    let (data, data_root) = cache_from_hash_file(&data_path, r.leaves)?;
    let (sealed, sealed_root) = cache_from_hash_file(&sealed_path, r.leaves)?;
    if data_root != r.root || sealed_root != r.replica_root {
        return Err("the leaf hash files don't make this replica's roots".into());
    }
    let bytes = encode_cache(&data, &sealed)?;
    commit_cache(&r.dir, &bytes)?;
    let (data2, sealed2) =
        decode_cache(&std::fs::read(r.dir.join(TREE_CACHE)).map_err(|e| e.to_string())?)?;
    if data2 != data
        || sealed2 != sealed
        || data2.root().map_err(|e| e.to_string())? != r.root
        || sealed2.root().map_err(|e| e.to_string())? != r.replica_root
    {
        return Err("tree.cache didn't read back".into());
    }
    // Both files made the cache, and the cache read back as those roots. Only now do they go.
    let old = data_path.metadata().map(|m| m.len()).unwrap_or(0)
        + sealed_path.metadata().map(|m| m.len()).unwrap_or(0);
    std::fs::remove_file(&data_path).map_err(|e| format!("{}: {e}", data_path.display()))?;
    std::fs::remove_file(&sealed_path).map_err(|e| format!("{}: {e}", sealed_path.display()))?;
    eprintln!(
        "arc: leaf hashes of {} folded into tree.cache ({old} bytes -> {} bytes)",
        hex::encode(&r.segment[..8]),
        bytes.len()
    );
    Ok(Some((data2, sealed2)))
}

/// The old files, when they really are this replica's trees (a cache that couldn't be written).
fn full_hashes_matching(r: &Replica) -> Option<(Vec<Hash>, Vec<Hash>)> {
    let data = hashes(&r.dir.join("data.hashes")).ok()?;
    let sealed = hashes(&r.dir.join("sealed.hashes")).ok()?;
    if data.len() as u64 != r.leaves || sealed.len() as u64 != r.leaves {
        return None;
    }
    if merkle::root(&data).ok()? != r.root || merkle::root(&sealed).ok()? != r.replica_root {
        return None;
    }
    Some((sealed, data))
}

enum Trees {
    /// Subtree roots of the sealed leaves, then of the data leaves.
    Cache(SubtreeCache, SubtreeCache),
    /// Every leaf hash, sealed then data: the files, used only when the cache couldn't be written.
    Full(Vec<Hash>, Vec<Hash>),
}

/// The segment id a catalog entry for these heights would carry (the mask of every leaf).
/// The segment id a catalog entry for these heights would carry (the mask of every leaf).
pub fn segment_id(net: &Net, chain: &str, family: u8, first: u64, last: u64, bytes: u64, root: Hash) -> Hash {
    arcade_arc::block::CatalogEntry { chain: chain.to_string(), family, first, last, bytes, manifest: [0; 32], root, poster: [0; 32], sig: [0; 64] }
        .segment(net)
}

impl Replica {
    /// Bytes `at .. at + len` of the segment, unsealing only the leaves that hold them.
    pub fn read(&self, owner: &[u8; 32], at: u64, len: u64) -> Result<Vec<u8>, String> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let (first, count) = arcade_arc::segment::leaves_of(at, len);
        let f = std::fs::File::open(self.dir.join("sealed.bin")).map_err(|e| e.to_string())?;
        let mut sealed = vec![0u8; count as usize * SEALED_LEAF];
        read_exact_at(&f, &mut sealed, first * SEALED_LEAF as u64).map_err(|e| e.to_string())?;
        let mut out = Vec::with_capacity(count as usize * DATA_LEAF);
        for (k, s) in sealed.chunks_exact(SEALED_LEAF).enumerate() {
            let s: &[u8; SEALED_LEAF] = s.try_into().unwrap();
            out.extend_from_slice(&sloth::unseal_leaf(owner, &self.mask, first + k as u64, s).map_err(|e| format!("{e:?}"))?);
        }
        let skip = (at - first * DATA_LEAF as u64) as usize;
        Ok(out[skip..skip + len as usize].to_vec())
    }

    /// Height `height`'s unit of the segment: a block as its chain sends it, or that block's
    /// journal record.
    pub fn block(&self, owner: &[u8; 32], height: u64) -> Result<Vec<u8>, String> {
        if height < self.first || height > self.last {
            return Err("not in this segment".into());
        }
        let block_bytes = self.bytes - arcade_arc::segment::table_bytes(self.last - self.first + 1);
        let row = |h: u64| -> Result<u64, String> { Ok(u64::from_le_bytes(self.read(owner, arcade_arc::segment::row_at(block_bytes, self.first, h), 8)?.try_into().unwrap())) };
        let start = row(height)?;
        let end = if height == self.last { block_bytes } else { row(height + 1)? };
        self.read(owner, start, end.checked_sub(start).ok_or("a bad table row")?)
    }
}

/// The chain store's reader of sealed blocks (set at start): a pruned block of a coin this
/// arcade holds sealed comes back from its replica.
pub fn reader(node: std::sync::Weak<Node>) -> arcade_chaindb::db::SealedReader {
    std::sync::Arc::new(move |c, hash| {
        let node = node.upgrade()?;
        let net = crate::arcsvc::defined_net()?.0;
        // The ARCADE chain's own segments hold its blocks as the chain writes them: given back
        // in the store's shape.
        let arcade = crate::arcsvc::defined().filter(|d| d.chain_no == c);
        let key = match arcade {
            Some(d) => d.key,
            None => arcade_chain::params::ALL_CHAINS.iter().find(|p| p.chain_no == c)?.key,
        };
        let h = node.chain.header(c, hash).ok()??.height as u64;
        let raw = sealed_unit(&node, &net, key, arcade_arc::segment::FAMILY_BLOCKS, h)?;
        match arcade {
            Some(_) => {
                let b = arcade_arc::block::Block::decode(&raw).ok()?;
                (b.id() == *hash).then(|| arcade_arc::store::stored_block(&b).encode())
            }
            None => Some(raw),
        }
    })
}

/// The chain store's reader of sealed index journals (set at start).
pub fn journal_reader(node: std::sync::Weak<Node>) -> arcade_chaindb::db::SealedJournalReader {
    std::sync::Arc::new(move |c, family, h| {
        let node = node.upgrade()?;
        let net = crate::arcsvc::defined_net()?.0;
        let p = arcade_chain::params::ALL_CHAINS.iter().find(|p| p.chain_no == c)?;
        sealed_unit(&node, &net, p.key, family, h as u64)
    })
}

impl Replica {
    /// Leaf `i` of the data, read from the sealed copy (one squaring).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn data_leaf(&self, owner: &[u8; 32], i: u64) -> Result<[u8; DATA_LEAF], String> {
        let mut s = [0u8; SEALED_LEAF];
        let f = std::fs::File::open(self.dir.join("sealed.bin")).map_err(|e| e.to_string())?;
        read_exact_at(&f, &mut s, i * SEALED_LEAF as u64).map_err(|e| e.to_string())?;
        sloth::unseal_leaf(owner, &self.mask, i, &s).map_err(|e| format!("leaf {i} doesn't unseal: {e:?}"))
    }

    /// Leaves `picks` opened: each sealed leaf with its path to the replica root, and its data
    /// with its path to the catalog root. The same bytes as reading both full hash files.
    pub fn open(&self, owner: &[u8; 32], picks: &[u64]) -> Result<Vec<Opened>, String> {
        let f = std::fs::File::open(self.dir.join("sealed.bin")).map_err(|e| e.to_string())?;
        match self.trees(owner)? {
            Trees::Full(sh, dh) => picks
                .iter()
                .map(|&i| {
                    let mut sealed = [0u8; SEALED_LEAF];
                    read_exact_at(&f, &mut sealed, i * SEALED_LEAF as u64)
                        .map_err(|e| e.to_string())?;
                    let data = sloth::unseal_leaf(owner, &self.mask, i, &sealed)
                        .map_err(|e| format!("leaf {i} doesn't unseal: {e:?}"))?;
                    Ok(Opened {
                        sealed,
                        sealed_path: merkle::path(&sh, i).map_err(|e| e.to_string())?,
                        data,
                        data_path: merkle::path(&dh, i).map_err(|e| e.to_string())?,
                    })
                })
                .collect(),
            Trees::Cache(sealed_tree, data_tree) => {
                let mut sealed_chunks = std::collections::HashMap::<usize, Vec<Hash>>::new();
                let mut data_chunks = std::collections::HashMap::<usize, Vec<Hash>>::new();
                let mut out = Vec::with_capacity(picks.len());
                for &i in picks {
                    let (ci, start, len) = data_tree.chunk(i).map_err(|e| e.to_string())?;
                    if !data_chunks.contains_key(&ci) {
                        let (dh, sh) = self.leaf_hashes(owner, &f, start, len as u64)?;
                        data_chunks.insert(ci, dh);
                        sealed_chunks.insert(ci, sh);
                    }
                    let mut sealed = [0u8; SEALED_LEAF];
                    read_exact_at(&f, &mut sealed, i * SEALED_LEAF as u64)
                        .map_err(|e| e.to_string())?;
                    let data = sloth::unseal_leaf(owner, &self.mask, i, &sealed)
                        .map_err(|e| format!("leaf {i} doesn't unseal: {e:?}"))?;
                    out.push(Opened {
                        sealed,
                        sealed_path: sealed_tree
                            .path(i, &sealed_chunks[&ci])
                            .map_err(|e| e.to_string())?,
                        data,
                        data_path: data_tree
                            .path(i, &data_chunks[&ci])
                            .map_err(|e| e.to_string())?,
                    });
                }
                Ok(out)
            }
        }
    }

    /// One page of data-leaf hashes, the bytes a fraud-check "h" answer carries.
    pub(crate) fn data_hash_page(
        &self,
        owner: &[u8; 32],
        first: u64,
        count: u64,
    ) -> Result<Vec<u8>, String> {
        if count == 0 || first.checked_add(count).is_none_or(|end| end > self.leaves) {
            return Err("those leaves aren't in this segment".into());
        }
        match self.trees(owner)? {
            Trees::Full(_, dh) => Ok(dh[first as usize..(first + count) as usize]
                .iter()
                .flatten()
                .copied()
                .collect()),
            Trees::Cache(_, _) => {
                let f =
                    std::fs::File::open(self.dir.join("sealed.bin")).map_err(|e| e.to_string())?;
                let (dh, _) = self.leaf_hashes(owner, &f, first, count)?;
                Ok(dh.into_iter().flatten().collect())
            }
        }
    }

    /// The path beside a run of data leaves, the path a fraud-check "r" answer and a reveal answer carry.
    pub(crate) fn data_run_path(
        &self,
        owner: &[u8; 32],
        first: u64,
        count: u64,
    ) -> Result<Vec<Hash>, String> {
        match self.trees(owner)? {
            Trees::Full(_, dh) => merkle::run_path(&dh, first, count).map_err(|e| e.to_string()),
            Trees::Cache(_, data_tree) => {
                let f =
                    std::fs::File::open(self.dir.join("sealed.bin")).map_err(|e| e.to_string())?;
                let ranges = data_tree
                    .chunks_covering(first, count)
                    .map_err(|e| e.to_string())?;
                let mut owned = Vec::with_capacity(ranges.len());
                for (start, len) in ranges {
                    let (dh, _) = self.leaf_hashes(owner, &f, start, len as u64)?;
                    owned.push((start, dh));
                }
                let parts: Vec<(u64, &[Hash])> =
                    owned.iter().map(|(s, h)| (*s, h.as_slice())).collect();
                data_tree
                    .run_path(first, count, &parts)
                    .map_err(|e| e.to_string())
            }
        }
    }

    /// The trees an opening uses. Old hash files are converted first; a file that doesn't check
    /// out stays on disk, and the trees are rebuilt from sealed.bin.
    fn trees(&self, owner: &[u8; 32]) -> Result<Trees, String> {
        if self.dir.join("data.hashes").exists() || self.dir.join("sealed.hashes").exists() {
            match migrate_hash_files(self) {
                Ok(Some((data, sealed))) => return Ok(Trees::Cache(sealed, data)),
                Ok(None) => {}
                Err(e) => {
                    if let Some((sealed, data)) = full_hashes_matching(self) {
                        eprintln!("arc: tree.cache for {} was not written ({e}); openings use the leaf hash files", hex::encode(&self.segment[..8]));
                        return Ok(Trees::Full(sealed, data));
                    }
                    eprintln!("arc: leaf hashes of {} were not converted ({e}); rebuilding from the sealed copy and leaving the files", hex::encode(&self.segment[..8]));
                }
            }
        }
        if let Some((data, sealed)) = read_valid_cache(self) {
            return Ok(Trees::Cache(sealed, data));
        }
        let (data, sealed) = self.rebuild_cache(owner)?;
        let bytes = encode_cache(&data, &sealed)?;
        {
            let _g = TREE_WRITE.lock().unwrap();
            if let Some((data, sealed)) = read_valid_cache(self) {
                return Ok(Trees::Cache(sealed, data));
            }
            commit_cache(&self.dir, &bytes)?;
        }
        let (data2, sealed2) =
            decode_cache(&std::fs::read(self.dir.join(TREE_CACHE)).map_err(|e| e.to_string())?)?;
        if data2 != data || sealed2 != sealed {
            return Err("tree.cache didn't read back".into());
        }
        Ok(Trees::Cache(sealed2, data2))
    }

    /// Leaf hashes of `[first, first + count)` from sealed.bin: data leaves (one unsealing each), then sealed leaves.
    fn leaf_hashes(
        &self,
        owner: &[u8; 32],
        f: &std::fs::File,
        first: u64,
        count: u64,
    ) -> Result<(Vec<Hash>, Vec<Hash>), String> {
        let bytes = count
            .checked_mul(SEALED_LEAF as u64)
            .ok_or("too many leaves")? as usize;
        let mut buf = vec![0u8; bytes];
        read_exact_at(f, &mut buf, first * SEALED_LEAF as u64).map_err(|e| e.to_string())?;
        let mut data_h = Vec::with_capacity(count as usize);
        let mut sealed_h = Vec::with_capacity(count as usize);
        for (k, s) in buf.chunks_exact(SEALED_LEAF).enumerate() {
            let s: &[u8; SEALED_LEAF] = s.try_into().unwrap();
            let i = first + k as u64;
            let data = sloth::unseal_leaf(owner, &self.mask, i, s)
                .map_err(|e| format!("leaf {i} doesn't unseal: {e:?}"))?;
            data_h.push(merkle::leaf_hash(&data));
            sealed_h.push(merkle::leaf_hash(s));
        }
        Ok((data_h, sealed_h))
    }

    /// Both caches from sealed.bin, checked against the roots this replica was registered with.
    fn rebuild_cache(&self, owner: &[u8; 32]) -> Result<(SubtreeCache, SubtreeCache), String> {
        let f = std::fs::File::open(self.dir.join("sealed.bin")).map_err(|e| e.to_string())?;
        let mut data = TreePass::new(self.leaves)?;
        let mut sealed = TreePass::new(self.leaves)?;
        const BATCH: u64 = 256;
        let mut i = 0u64;
        while i < self.leaves {
            let n = (self.leaves - i).min(BATCH);
            let (dh, sh) = self.leaf_hashes(owner, &f, i, n)?;
            for h in dh {
                data.push(h)?;
            }
            for h in sh {
                sealed.push(h)?;
            }
            i += n;
        }
        let (root, data_c) = data.finish()?;
        let (replica_root, sealed_c) = sealed.finish()?;
        if root != self.root || replica_root != self.replica_root {
            return Err("the sealed copy doesn't make this replica's roots".into());
        }
        Ok((data_c, sealed_c))
    }
}

// ---------------- the open segment: sealed block by block (Martin 2026-11-12) ----------------
//
// Under <home>/arc/<net>/open/<chain>-<family>/:
//   open.json    {chain, family, first, through, bytes}: the last height sealed (none yet: first - 1 as -1) and the
//                bytes of the units sealed so far
//   sealed.bin   the leaves sealed so far, 128 bytes each; the last one, partly filled, is sealed again as bytes come
//   offsets.bin  one u64 (LE) per height from `first`: where its unit starts in the segment (the table, once cut)
// A unit is sealed once it is settled. When a range ends and the units hold a full segment, the table goes on the end and
// the open segment becomes a replica (sealed/<segment id>/); only then do the plain copies of its heights go
// (arcseg::seal_on), so an open segment lost or set aside never loses data.
//
// Closing is durable on every system: every file handle is closed before the folder moves (Windows won't move a
// folder with a file inside held open), the move is tried again for a moment when Windows refuses it (a scanner or a
// reader holding a file), and open.json/offsets.bin go only after the move went. A folder that can't be read as an
// open segment but holds sealed bytes is never deleted: a close whose move didn't go (replica.json there) is finished,
// anything else is moved aside to <home>/arc/<net>/quarantine/.

/// A segment being sealed as its blocks arrive.
#[derive(Clone, Debug)]
pub struct Open {
    pub chain: String,
    pub family: u8,
    pub first: u64,
    /// The last height sealed (None: nothing yet).
    pub through: Option<u64>,
    /// Bytes of the units sealed so far.
    pub bytes: u64,
    pub mask: Hash,
    pub dir: PathBuf,
}

/// <home>/arc/<net>: open/, sealed/ and quarantine/ are under it.
fn arc_dir(node: &Node, net: &Net) -> PathBuf {
    node.home.join("arc").join(net.key)
}

fn open_dir_at(arc: &Path, chain: &str, family: u8) -> PathBuf {
    arc.join("open").join(format!("{chain}-{family}"))
}

/// How many times a folder move is tried before it counts as failed, and the longest wait between tries.
const MOVE_TRIES: u32 = 8;
const MOVE_WAIT_MAX: Duration = Duration::from_secs(2);

/// A refusal that passes: Windows' "Access is denied" (5), sharing violation (32) and lock violation (33), which a virus
/// scanner or another reader holding a file inside gives for a moment.
fn passes(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::PermissionDenied || matches!(e.raw_os_error(), Some(5 | 32 | 33))
}

/// The system's rename.
fn fs_rename(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::rename(from, to)
}

/// Rename `from` to `to` with `rename`, tried again after a growing wait while the refusal is one that passes.
pub(crate) fn rename_retrying(from: &Path, to: &Path, tries: u32, rename: &mut dyn FnMut(&Path, &Path) -> std::io::Result<()>) -> std::io::Result<()> {
    let mut wait = Duration::from_millis(50);
    let mut tried = 0;
    loop {
        tried += 1;
        match rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if tried < tries && passes(&e) => {
                std::thread::sleep(wait);
                wait = (wait * 2).min(MOVE_WAIT_MAX);
            }
            Err(e) => return Err(e),
        }
    }
}

/// Move a folder holding sealed bytes out of the way (never deleted): <arc>/quarantine/<name>-<time>.
fn quarantine(arc: &Path, dir: &Path, rename: &mut dyn FnMut(&Path, &Path) -> std::io::Result<()>) -> Result<PathBuf, String> {
    let q = arc.join("quarantine");
    std::fs::create_dir_all(&q).map_err(|e| format!("{}: {e}", q.display()))?;
    let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "open".into());
    let mut to = q.join(format!("{name}-{}", arcade_app::now()));
    let mut n = 1;
    while to.exists() {
        to = q.join(format!("{name}-{}-{n}", arcade_app::now()));
        n += 1;
    }
    rename_retrying(dir, &to, MOVE_TRIES, rename).map_err(|e| format!("setting {} aside: {e}", dir.display()))?;
    eprintln!("arc: {} couldn't be read as an open segment; its sealed bytes were kept in {}", dir.display(), to.display());
    Ok(to)
}

/// Does a folder hold sealed bytes (or a finished replica) that must not be thrown away?
fn holds_sealed(dir: &Path) -> bool {
    dir.join("sealed.bin").exists() || dir.join("replica.json").exists()
}

/// Move a closed segment's folder (replica.json written) to sealed/<segment id>/; open.json and offsets.bin go only
/// once it's there. The replica as it reads back from its new place.
fn finish_move(arc: &Path, dir: &Path, r: &Replica, rename: &mut dyn FnMut(&Path, &Path) -> std::io::Result<()>) -> Result<Replica, String> {
    let to = arc.join("sealed").join(hex::encode(r.segment));
    if to.exists() {
        if read_replica(&to).is_some_and(|t| t.segment == r.segment) {
            // Already in place (an earlier move went and this is a second copy): keep this one aside, don't delete it.
            quarantine(arc, dir, rename)?;
            forget_cache();
            return read_replica(&to).ok_or_else(|| "replica.json unreadable".into());
        }
        if holds_sealed(&to) {
            quarantine(arc, &to, rename)?;
        } else {
            let _ = std::fs::remove_dir_all(&to);
        }
    }
    let parent = to.parent().ok_or("no sealed folder")?;
    std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    rename_retrying(dir, &to, MOVE_TRIES, rename).map_err(|e| format!("moving {} to {}: {e}", dir.display(), to.display()))?;
    for leftover in ["open.json", "open.json.tmp", "offsets.bin"] {
        let _ = std::fs::remove_file(to.join(leftover));
    }
    forget_cache();
    read_replica(&to).ok_or_else(|| "replica.json unreadable".into())
}

/// Put a family's open folder right before it's used: a close whose move didn't go (replica.json there, written by
/// Open::close before the move) is finished. The replica it finished, if any.
pub fn recover(node: &Node, net: &Net, chain: &str, family: u8) -> Result<Option<Replica>, String> {
    recover_at(&arc_dir(node, net), chain, family, &mut fs_rename)
}

pub(crate) fn recover_at(arc: &Path, chain: &str, family: u8, rename: &mut dyn FnMut(&Path, &Path) -> std::io::Result<()>) -> Result<Option<Replica>, String> {
    let dir = open_dir_at(arc, chain, family);
    match read_replica(&dir).filter(|r| r.chain == chain && r.family == family) {
        Some(r) => {
            let done = finish_move(arc, &dir, &r, rename)?;
            eprintln!("arc: finished moving sealed {chain} {}..={} into place", done.first, done.last);
            Ok(Some(done))
        }
        None => Ok(None),
    }
}

fn read_open(net: &Net, dir: &std::path::Path) -> Option<Open> {
    let v: Value = serde_json::from_slice(&std::fs::read(dir.join("open.json")).ok()?).ok()?;
    let chain = v["chain"].as_str()?.to_string();
    let family = v["family"].as_u64()? as u8;
    let first = v["first"].as_u64()?;
    Some(Open { mask: arcade_arc::block::slot(net, &chain, family, first), chain, family, first, through: v["through"].as_u64(), bytes: v["bytes"].as_u64()?, dir: dir.to_path_buf() })
}

/// chains.remove: a coin's sealed replicas and open segments go with the rest of its data, on every network (they
/// stop answering audits, so the registry removes them the usual way, as fogkeep::release_sealed). Without this a coin
/// removed and installed again found its old seals and never sealed those heights again (2026-11-28). How many went.
pub fn remove_chain(node: &Node, chain: &str) -> usize {
    let n = remove_chain_at(&node.home.join("arc"), chain);
    if n > 0 {
        forget_cache();
    }
    n
}

/// [`remove_chain`] under `<home>/arc`: each folder of sealed/ and open/ whose replica.json or open.json names `chain`.
fn remove_chain_at(arc_root: &Path, chain: &str) -> usize {
    let names = |dir: &Path| {
        ["replica.json", "open.json"].iter().any(|f| {
            std::fs::read(dir.join(f)).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).is_some_and(|v| v["chain"] == chain)
        })
    };
    let Ok(nets) = std::fs::read_dir(arc_root) else { return 0 };
    let mut n = 0;
    for net in nets.flatten() {
        for sub in ["sealed", "open"] {
            let Ok(rd) = std::fs::read_dir(net.path().join(sub)) else { continue };
            for dir in rd.flatten().map(|e| e.path()) {
                if names(&dir) && std::fs::remove_dir_all(&dir).is_ok() {
                    n += 1;
                }
            }
        }
    }
    n
}

/// Every open segment here.
pub fn opens(node: &Node, net: &Net) -> Vec<Open> {
    let base = node.home.join("arc").join(net.key).join("open");
    let Ok(rd) = std::fs::read_dir(&base) else { return Vec::new() };
    rd.filter_map(|e| read_open(net, &e.ok()?.path())).collect()
}

/// Seal `data`, which starts at leaf `start` of a segment, into `file` at that leaf (the last leaf filled with zeros),
/// on the cores the CPU level allows.
fn seal_run(me: &[u8; 32], mask: &Hash, start: u64, data: &[u8], file: &std::fs::File) -> Result<(), String> {
    let leaves = (data.len() as u64).div_ceil(DATA_LEAF as u64);
    let next = AtomicU64::new(0);
    let failed: Mutex<Option<String>> = Mutex::new(None);
    let threads = crate::cpu::cores();
    const CHUNK: u64 = 256;
    std::thread::scope(|sc| {
        for _ in 0..threads {
            sc.spawn(|| loop {
                arcade_chaindb::cpushare::pace();
                let a = next.fetch_add(CHUNK, Ordering::Relaxed);
                if a >= leaves || failed.lock().unwrap().is_some() {
                    return;
                }
                let b = (a + CHUNK).min(leaves);
                let mut out = Vec::with_capacity(((b - a) as usize) * SEALED_LEAF);
                let t = std::time::Instant::now();
                for k in a..b {
                    let mut l = [0u8; DATA_LEAF];
                    let at = (k as usize) * DATA_LEAF;
                    let n = (data.len() - at).min(DATA_LEAF);
                    l[..n].copy_from_slice(&data[at..at + n]);
                    out.extend_from_slice(&sloth::seal_leaf(me, mask, start + k, &l));
                }
                // This core's time on the seals (the seal speed sysinfo.rs reports, measured).
                crate::sysinfo::note_seal((b - a) * DATA_LEAF as u64, t.elapsed().as_nanos() as u64);
                if let Err(e) = write_all_at(&file, &out, (start + a) * SEALED_LEAF as u64) {
                    *failed.lock().unwrap() = Some(e.to_string());
                    return;
                }
            });
        }
    });
    match failed.into_inner().unwrap() {
        Some(e) => Err(format!("sealing: {e}")),
        None => Ok(()),
    }
}

impl Open {
    /// A new open segment from height `first` (one there for another first height is started again).
    /// A folder there that can't be used is never deleted while it holds sealed bytes: a close whose move didn't go is
    /// finished (and the caller asks again next round), anything else is set aside in quarantine/.
    pub fn start(node: &Node, net: &Net, chain: &str, family: u8, first: u64) -> Result<Open, String> {
        Self::start_at(&arc_dir(node, net), net, chain, family, first, &mut fs_rename)
    }

    pub(crate) fn start_at(arc: &Path, net: &Net, chain: &str, family: u8, first: u64, rename: &mut dyn FnMut(&Path, &Path) -> std::io::Result<()>) -> Result<Open, String> {
        let dir = open_dir_at(arc, chain, family);
        if let Some(o) = read_open(net, &dir).filter(|o| o.first == first) {
            return Ok(o);
        }
        if dir.exists() {
            if holds_sealed(&dir) {
                if let Some(r) = read_replica(&dir).filter(|r| r.chain == chain && r.family == family) {
                    let r = finish_move(arc, &dir, &r, rename)?;
                    return Err(format!("finished moving sealed {chain} {}..={} into place; sealing goes on next round", r.first, r.last));
                }
                quarantine(arc, &dir, rename)?;
            } else {
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let o = Open { chain: chain.to_string(), family, first, through: None, bytes: 0, mask: arcade_arc::block::slot(net, chain, family, first), dir };
        o.save()?;
        Ok(o)
    }

    fn save(&self) -> Result<(), String> {
        let v = json!({"chain": self.chain, "family": self.family, "first": self.first, "through": self.through, "bytes": self.bytes});
        let tmp = self.dir.join("open.json.tmp");
        std::fs::write(&tmp, v.to_string()).map_err(|e| e.to_string())?;
        rename_retrying(&tmp, &self.dir.join("open.json"), MOVE_TRIES, &mut fs_rename).map_err(|e| e.to_string())
    }

    fn file(&self) -> Result<std::fs::File, String> {
        std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(self.dir.join("sealed.bin")).map_err(|e| e.to_string())
    }

    /// Bytes `at .. at + len` sealed here so far.
    pub fn read(&self, owner: &[u8; 32], at: u64, len: u64) -> Result<Vec<u8>, String> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let (first, count) = arcade_arc::segment::leaves_of(at, len);
        let f = self.file()?;
        let mut sealed = vec![0u8; count as usize * SEALED_LEAF];
        read_exact_at(&f, &mut sealed, first * SEALED_LEAF as u64).map_err(|e| e.to_string())?;
        let mut out = Vec::with_capacity(count as usize * DATA_LEAF);
        for (k, s) in sealed.chunks_exact(SEALED_LEAF).enumerate() {
            out.extend_from_slice(&sloth::unseal_leaf(owner, &self.mask, first + k as u64, s.try_into().unwrap()).map_err(|e| format!("{e:?}"))?);
        }
        let skip = (at - first * DATA_LEAF as u64) as usize;
        Ok(out[skip..skip + len as usize].to_vec())
    }

    fn offset(&self, h: u64) -> Result<u64, String> {
        let f = std::fs::File::open(self.dir.join("offsets.bin")).map_err(|e| e.to_string())?;
        let mut b = [0u8; 8];
        read_exact_at(&f, &mut b, (h - self.first) * 8).map_err(|e| e.to_string())?;
        Ok(u64::from_le_bytes(b))
    }

    /// Height `h`'s unit, when it is sealed here.
    pub fn unit(&self, owner: &[u8; 32], h: u64) -> Result<Vec<u8>, String> {
        let through = self.through.ok_or("nothing sealed yet")?;
        if h < self.first || h > through {
            return Err("not in this open segment".into());
        }
        let start = self.offset(h)?;
        let end = if h == through { self.bytes } else { self.offset(h + 1)? };
        self.read(owner, start, end.checked_sub(start).ok_or("a bad offset")?)
    }

    /// Seal bytes onto the end (after `self.bytes` bytes of units and `extra` more): the last leaf sealed so far is
    /// unsealed and sealed again with the new bytes after its own.
    fn seal_on(&self, owner: &[u8; 32], at: u64, data: &[u8]) -> Result<(), String> {
        let lead = (at % DATA_LEAF as u64) as usize;
        let leaf = at / DATA_LEAF as u64;
        let mut buf = if lead > 0 { self.read(owner, leaf * DATA_LEAF as u64, lead as u64)? } else { Vec::new() };
        buf.extend_from_slice(data);
        let f = self.file()?;
        seal_run(owner, &self.mask, leaf, &buf, &f)?;
        f.sync_data().map_err(|e| e.to_string())
    }

    /// Seal the next heights' units onto the end. Written in place, then the state, so a run cut short is done again
    /// the same way.
    pub fn append(&mut self, owner: &[u8; 32], units: &[Vec<u8>]) -> Result<(), String> {
        let h0 = self.through.map(|t| t + 1).unwrap_or(self.first);
        let mut offsets = Vec::with_capacity(units.len() * 8);
        let mut at = self.bytes;
        for u in units {
            offsets.extend_from_slice(&at.to_le_bytes());
            at += u.len() as u64;
        }
        self.seal_on(owner, self.bytes, &units.concat())?;
        let of = std::fs::OpenOptions::new().write(true).create(true).truncate(false).open(self.dir.join("offsets.bin")).map_err(|e| e.to_string())?;
        write_all_at(&of, &offsets, (h0 - self.first) * 8).map_err(|e| e.to_string())?;
        of.sync_data().map_err(|e| e.to_string())?;
        self.bytes = at;
        self.through = Some(h0 + units.len() as u64 - 1);
        self.save()
    }

    /// Through a range's end with a full segment's bytes in: the segment ends here, but its close hasn't gone yet (a
    /// close cut short or refused is tried again from this state, which stays readable).
    pub fn is_full(&self, range: u64, full: u64) -> bool {
        self.through.is_some_and(|t| (t + 1) % range == 0) && self.bytes >= full
    }

    /// Cut here: the table goes on the end and the segment becomes a replica (sealed/<segment id>/). Every file is
    /// closed before the folder moves; open.json and offsets.bin go only after the move went, so a close that fails
    /// leaves the open segment as it was (readable, and closed again next round).
    pub fn close(self, node: &Node, net: &Net, owner: &[u8; 32]) -> Result<Replica, String> {
        self.close_at(&arc_dir(node, net), net, owner, &mut fs_rename)
    }

    pub(crate) fn close_at(self, arc: &Path, net: &Net, owner: &[u8; 32], rename: &mut dyn FnMut(&Path, &Path) -> std::io::Result<()>) -> Result<Replica, String> {
        let last = self.through.ok_or("nothing sealed")?;
        let (bytes, leaves, root, replica_root) = self.cut(owner, last)?;
        let segment = segment_id(net, &self.chain, self.family, self.first, last, bytes, root);
        let v = json!({"chain": self.chain, "family": self.family, "first": self.first, "last": last, "bytes": bytes, "leaves": leaves,
                       "segment": hex::encode(segment), "root": hex::encode(root), "replica_root": hex::encode(replica_root),
                       "mask": hex::encode(self.mask), "sealed_at": arcade_app::now()});
        let tmp = self.dir.join("replica.json.tmp");
        std::fs::write(&tmp, v.to_string()).map_err(|e| e.to_string())?;
        rename_retrying(&tmp, &self.dir.join("replica.json"), MOVE_TRIES, &mut fs_rename).map_err(|e| e.to_string())?;
        let r = read_replica(&self.dir).ok_or("replica.json unreadable")?;
        finish_move(arc, &self.dir, &r, rename)
    }

    /// The table on the end, sealed.bin cut to its leaves, tree.cache written: (bytes, leaves, root, replica
    /// root). Every file it opens is closed (and on disk) when it returns.
    fn cut(&self, owner: &[u8; 32], last: u64) -> Result<(u64, u64, Hash, Hash), String> {
        let heights = last - self.first + 1;
        let table = std::fs::read(self.dir.join("offsets.bin")).map_err(|e| e.to_string())?;
        let table = table
            .get(..(heights * 8) as usize)
            .ok_or("the offsets are short")?
            .to_vec();
        self.seal_on(owner, self.bytes, &table)?;
        let bytes = self.bytes + heights * 8;
        let leaves = bytes.div_ceil(DATA_LEAF as u64);
        let f = self.file()?;
        f.set_len(leaves * SEALED_LEAF as u64)
            .map_err(|e| e.to_string())?;
        let io = |e: std::io::Error| e.to_string();
        let mut data_tree = TreePass::new(leaves)?;
        let mut sealed_tree = TreePass::new(leaves)?;
        let mut s = [0u8; SEALED_LEAF];
        for i in 0..leaves {
            read_exact_at(&f, &mut s, i * SEALED_LEAF as u64).map_err(io)?;
            let d = merkle::leaf_hash(
                &sloth::unseal_leaf(owner, &self.mask, i, &s)
                    .map_err(|e| format!("leaf {i} doesn't unseal: {e:?}"))?,
            );
            data_tree.push(d)?;
            sealed_tree.push(merkle::leaf_hash(&s))?;
        }
        // Closed here, on disk first: Windows won't move the folder while a file inside is open.
        f.sync_all().map_err(io)?;
        drop(f);
        let (root, data_cache) = data_tree.finish()?;
        let (replica_root, sealed_cache) = sealed_tree.finish()?;
        commit_cache(&self.dir, &encode_cache(&data_cache, &sealed_cache)?)?;
        Ok((bytes, leaves, root, replica_root))
    }
}

/// A unit sealed here, closed or still open (for the readers).
pub(crate) fn sealed_unit(node: &Node, net: &Net, chain: &str, family: u8, h: u64) -> Option<Vec<u8>> {
    let me = node.identity.verifying_key().to_bytes();
    if let Some(r) = replicas(node, net).into_iter().find(|r| r.chain == chain && r.family == family && r.first <= h && h <= r.last) {
        return r.block(&me, h).ok();
    }
    opens(node, net).into_iter().find(|o| o.chain == chain && o.family == family && o.first <= h && o.through.is_some_and(|t| h <= t))?.unit(&me, h).ok()
}

#[cfg(test)]
mod tests {
    #[test]
    fn remove_chain_takes_only_that_coins_seals() {
        let root = std::env::temp_dir().join(format!("arcseal-rm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mk = |sub: &str, name: &str, file: &str, chain: &str| {
            let d = root.join("arctest").join(sub).join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join(file), format!("{{\"chain\": \"{chain}\"}}")).unwrap();
        };
        mk("sealed", "aa", "replica.json", "pep");
        mk("sealed", "bb", "replica.json", "doge");
        mk("open", "pep-0", "open.json", "pep");
        mk("open", "pep-3", "replica.json", "pep");
        mk("open", "doge-0", "open.json", "doge");
        std::fs::create_dir_all(root.join("arctest/open/pep-9")).unwrap();
        assert_eq!(remove_chain_at(&root, "pep"), 3);
        let left = |sub: &str| { let mut v: Vec<String> = std::fs::read_dir(root.join("arctest").join(sub)).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect(); v.sort(); v };
        assert_eq!(left("sealed"), ["bb"]);
        assert_eq!(left("open"), ["doge-0", "pep-9"], "a folder naming no chain is never deleted");
        let _ = std::fs::remove_dir_all(&root);
    }

    use super::*;

    /// A block reads back from a sealed segment through its table row, unsealing only its leaves.
    #[test]
    fn blocks_read_back_from_a_sealed_segment() {
        let dir = std::env::temp_dir().join(format!("arcseal-read-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (owner, segment) = ([3u8; 32], [4u8; 32]);
        // Heights 100..=104: blocks of different sizes, one crossing many leaves.
        let blocks: Vec<Vec<u8>> = [50usize, 300, 1, 127, 900].iter().enumerate().map(|(i, n)| (0..*n).map(|k| (i * 31 + k) as u8).collect()).collect();
        let mut seg = Vec::new();
        for b in &blocks {
            seg.extend_from_slice(b);
        }
        seg.extend(arcade_arc::segment::table(&blocks.iter().map(|b| b.len() as u64).collect::<Vec<_>>()));
        let leaves = (seg.len() as u64).div_ceil(DATA_LEAF as u64);
        let sealed: Vec<u8> = (0..leaves)
            .flat_map(|i| {
                let mut l = [0u8; DATA_LEAF];
                let at = i as usize * DATA_LEAF;
                let n = (seg.len() - at).min(DATA_LEAF);
                l[..n].copy_from_slice(&seg[at..at + n]);
                sloth::seal_leaf(&owner, &segment, i, &l)
            })
            .collect();
        std::fs::write(dir.join("sealed.bin"), sealed).unwrap();
        let r = Replica { chain: "peptest".into(), family: 0, first: 100, last: 104, bytes: seg.len() as u64, leaves, segment, root: [0; 32], replica_root: [0; 32], mask: segment, dir: dir.clone() };
        for (k, b) in blocks.iter().enumerate() {
            assert_eq!(&r.block(&owner, 100 + k as u64).unwrap(), b, "block {}", 100 + k);
        }
        assert!(r.block(&owner, 99).is_err() && r.block(&owner, 105).is_err());
        assert_ne!(r.block(&[9u8; 32], 101).ok().as_ref(), Some(&blocks[1]), "another key reads nonsense or fails");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// An opened leaf proves itself against both roots, and what unseals is the data.
    #[test]
    fn opened_leaves_prove_against_both_roots() {
        let dir = std::env::temp_dir().join(format!("arcseal-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let owner = [7u8; 32];
        let segment = [9u8; 32];
        let leaves = 37u64;
        let data: Vec<[u8; DATA_LEAF]> = (0..leaves).map(|i| [i as u8; DATA_LEAF]).collect();
        let sealed: Vec<[u8; SEALED_LEAF]> = data.iter().enumerate().map(|(i, d)| sloth::seal_leaf(&owner, &segment, i as u64, d)).collect();
        std::fs::write(dir.join("sealed.bin"), sealed.concat()).unwrap();
        let dh: Vec<Hash> = data.iter().map(|d| merkle::leaf_hash(d)).collect();
        let sh: Vec<Hash> = sealed.iter().map(|s| merkle::leaf_hash(s)).collect();
        std::fs::write(dir.join("data.hashes"), dh.concat()).unwrap();
        std::fs::write(dir.join("sealed.hashes"), sh.concat()).unwrap();
        let r = Replica { chain: "peptest".into(), family: 0, first: 0, last: 9, bytes: leaves * DATA_LEAF as u64, leaves, segment,
                          root: merkle::root(&dh).unwrap(), replica_root: merkle::root(&sh).unwrap(), mask: segment, dir: dir.clone() };
        let opened = r.open(&owner, &[0, 5, 36]).unwrap();
        for (o, i) in opened.iter().zip([0u64, 5, 36]) {
            assert_eq!(o.data, data[i as usize]);
            assert!(merkle::verify(&r.replica_root, leaves, i, &merkle::leaf_hash(&o.sealed), &o.sealed_path));
            assert!(merkle::verify(&r.root, leaves, i, &merkle::leaf_hash(&o.data), &o.data_path));
        }
        assert_eq!(r.data_leaf(&owner, 5).unwrap(), data[5]);
        assert!(r.open(&[8u8; 32], &[1]).is_err(), "another owner's key doesn't unseal it");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Blocks sealed onto an open segment in batches of any size read back exactly, each one and the whole run, though
    /// the last leaf is sealed again every time a batch ends inside it.
    #[test]
    fn an_open_segment_sealed_block_by_block_reads_back() {
        let dir = std::env::temp_dir().join(format!("arcseal-open-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let owner = [5u8; 32];
        let mut o = Open { chain: "peptest".into(), family: 0, first: 200, through: None, bytes: 0, mask: [6u8; 32], dir: dir.clone() };
        let blocks: Vec<Vec<u8>> = [80usize, 1, 127, 300, 46, 0, 999, 128, 7].iter().enumerate().map(|(i, n)| (0..*n).map(|k| (i * 13 + k * 3) as u8).collect()).collect();
        let mut done = 0;
        for take in [1usize, 3, 2, 3] {
            o.append(&owner, &blocks[done..done + take]).unwrap();
            done += take;
            for (k, b) in blocks[..done].iter().enumerate() {
                assert_eq!(&o.unit(&owner, 200 + k as u64).unwrap(), b, "block {} after {done} sealed", 200 + k);
            }
        }
        assert_eq!(o.through, Some(208));
        let all = blocks.concat();
        assert_eq!(o.bytes, all.len() as u64);
        assert_eq!(o.read(&owner, 0, o.bytes).unwrap(), all);
        assert!(o.unit(&owner, 209).is_err() && o.unit(&owner, 199).is_err());
        // Read back as saved: the same.
        o.save().unwrap();
        let net = arcade_arc::params::TESTNET;
        let again = read_open(&net, &dir).unwrap();
        assert_eq!((again.first, again.through, again.bytes), (200, Some(208), all.len() as u64));
        std::fs::remove_dir_all(&dir).unwrap();
    }
    // ---- closing durably (a Windows node lost sealed ranges when the folder move was refused) ----

    fn arc_tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("arcseal-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn some_blocks() -> Vec<Vec<u8>> {
        [80usize, 1, 127, 300, 46, 999, 128, 7].iter().enumerate().map(|(i, n)| (0..*n).map(|k| (i * 17 + k * 5) as u8).collect()).collect()
    }

    /// An open segment from height 0 with `some_blocks` sealed into it.
    fn an_open_segment(arc: &Path, owner: &[u8; 32]) -> (Open, Vec<Vec<u8>>) {
        let net = arcade_arc::params::TESTNET;
        let mut o = Open::start_at(arc, &net, "peptest", 0, 0, &mut fs_rename).unwrap();
        let blocks = some_blocks();
        o.append(owner, &blocks[..3]).unwrap();
        o.append(owner, &blocks[3..]).unwrap();
        (o, blocks)
    }

    fn assert_replica_reads_back(r: &Replica, owner: &[u8; 32], blocks: &[Vec<u8>]) {
        for (h, b) in blocks.iter().enumerate() {
            assert_eq!(&r.block(owner, h as u64).unwrap(), b, "block {h} from the replica");
        }
    }

    fn other_error() -> std::io::Error {
        std::io::Error::other("the move was refused")
    }

    fn refused() -> std::io::Error {
        std::io::Error::from(std::io::ErrorKind::PermissionDenied)
    }

    #[test]
    fn a_refusal_that_passes_is_tried_again_and_others_are_not() {
        let arc = arc_tmp("retry");
        let (a, b) = (arc.join("a"), arc.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        let mut tries = 0;
        rename_retrying(&a, &b, MOVE_TRIES, &mut |x, y| {
            tries += 1;
            if tries <= 3 { Err(refused()) } else { std::fs::rename(x, y) }
        })
        .unwrap();
        assert_eq!(tries, 4);
        assert!(b.exists() && !a.exists());
        let mut tries = 0;
        assert!(rename_retrying(&b, &a, MOVE_TRIES, &mut |_, _| {
            tries += 1;
            Err(other_error())
        })
        .is_err());
        assert_eq!(tries, 1, "an error that doesn't pass isn't tried again");
        let mut tries = 0;
        assert!(rename_retrying(&b, &a, 3, &mut |_, _| {
            tries += 1;
            Err(refused())
        })
        .is_err());
        assert_eq!(tries, 3, "no more than the tries given");
        std::fs::remove_dir_all(&arc).unwrap();
    }

    /// Readers holding the segment's files open while it closes: the close closes its own files first, tries the move
    /// again while it is refused, and the replica reads back from sealed/ with nothing of the open state left there.
    #[test]
    fn a_segment_closes_while_its_files_are_held_open() {
        let arc = arc_tmp("held");
        let owner = [7u8; 32];
        let net = arcade_arc::params::TESTNET;
        let (o, blocks) = an_open_segment(&arc, &owner);
        let dir = o.dir.clone();
        let held = (std::fs::File::open(dir.join("sealed.bin")).unwrap(), std::fs::File::open(dir.join("offsets.bin")).unwrap());
        // Let go a moment later, the way a scanner does.
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(held);
        });
        let mut refusals = 0;
        let r = o
            .close_at(&arc, &net, &owner, &mut |a, b| {
                if refusals < 2 && a.is_dir() {
                    refusals += 1;
                    return Err(refused());
                }
                std::fs::rename(a, b)
            })
            .unwrap();
        t.join().unwrap();
        assert!(!dir.exists(), "the open folder moved");
        assert_eq!(r.dir, arc.join("sealed").join(hex::encode(r.segment)));
        assert!(!r.dir.join("open.json").exists() && !r.dir.join("offsets.bin").exists());
        assert_eq!((r.first, r.last), (0, blocks.len() as u64 - 1));
        assert_replica_reads_back(&r, &owner, &blocks);
        std::fs::remove_dir_all(&arc).unwrap();
    }

    /// The move refused for good: the close fails, the open segment stays exactly as it was (open.json, offsets.bin,
    /// every unit readable), start() gives it back, and the next round finishes the move with no data lost.
    #[test]
    fn a_close_whose_move_fails_keeps_the_open_segment_and_finishes_later() {
        let arc = arc_tmp("fail");
        let owner = [9u8; 32];
        let net = arcade_arc::params::TESTNET;
        let (o, blocks) = an_open_segment(&arc, &owner);
        let dir = o.dir.clone();
        let (through, bytes) = (o.through, o.bytes);
        assert!(o.clone().close_at(&arc, &net, &owner, &mut |_, _| Err(other_error())).is_err());
        let again = read_open(&net, &dir).expect("open.json kept");
        assert_eq!((again.through, again.bytes), (through, bytes));
        assert!(dir.join("offsets.bin").exists() && dir.join("sealed.bin").exists());
        for (h, b) in blocks.iter().enumerate() {
            assert_eq!(&again.unit(&owner, h as u64).unwrap(), b, "block {h} still reads from the open segment");
        }
        assert!(replicas_on_disk_at(&arc).is_empty());
        let started = Open::start_at(&arc, &net, "peptest", 0, 0, &mut fs_rename).unwrap();
        assert_eq!((started.through, started.bytes), (through, bytes), "start gives the same open segment back");
        let r = recover_at(&arc, "peptest", 0, &mut fs_rename).unwrap().expect("the pending move is finished");
        assert!(!dir.exists());
        assert_replica_reads_back(&r, &owner, &blocks);
        assert!(recover_at(&arc, "peptest", 0, &mut fs_rename).unwrap().is_none(), "nothing left to recover");
        std::fs::remove_dir_all(&arc).unwrap();
    }

    /// What the earlier close left behind when Windows refused the move (open.json and offsets.bin already gone,
    /// replica.json and sealed.bin there): start() used to delete the folder, the only copy. Now it finishes the move.
    #[test]
    fn start_finishes_a_close_that_lost_its_open_json() {
        let arc = arc_tmp("leftover");
        let owner = [4u8; 32];
        let net = arcade_arc::params::TESTNET;
        let (o, blocks) = an_open_segment(&arc, &owner);
        let dir = o.dir.clone();
        let _ = o.close_at(&arc, &net, &owner, &mut |_, _| Err(other_error()));
        std::fs::remove_file(dir.join("open.json")).unwrap();
        std::fs::remove_file(dir.join("offsets.bin")).unwrap();
        let e = Open::start_at(&arc, &net, "peptest", 0, 0, &mut fs_rename).unwrap_err();
        assert!(e.contains("finished moving"), "{e}");
        let rs = replicas_on_disk_at(&arc);
        assert_eq!(rs.len(), 1);
        assert_replica_reads_back(&rs[0], &owner, &blocks);
        std::fs::remove_dir_all(&arc).unwrap();
    }

    /// A folder with sealed bytes that can't be read as an open segment (no open.json, no replica.json; or another
    /// first height): set aside in quarantine/ byte for byte, never deleted; a fresh open segment starts.
    #[test]
    fn start_sets_aside_sealed_bytes_it_cannot_read() {
        let arc = arc_tmp("quarantine");
        let owner = [2u8; 32];
        let net = arcade_arc::params::TESTNET;
        let (o, _) = an_open_segment(&arc, &owner);
        let sealed = std::fs::read(o.dir.join("sealed.bin")).unwrap();
        std::fs::remove_file(o.dir.join("open.json")).unwrap();
        let fresh = Open::start_at(&arc, &net, "peptest", 0, 0, &mut fs_rename).unwrap();
        assert_eq!((fresh.through, fresh.bytes), (None, 0));
        let q: Vec<PathBuf> = std::fs::read_dir(arc.join("quarantine")).unwrap().map(|e| e.unwrap().path()).collect();
        assert_eq!(q.len(), 1);
        assert_eq!(std::fs::read(q[0].join("sealed.bin")).unwrap(), sealed, "kept byte for byte");
        // Another first height asked for while this one holds sealed bytes: set aside too.
        let mut o2 = fresh;
        o2.append(&owner, &some_blocks()[..2]).unwrap();
        let next = Open::start_at(&arc, &net, "peptest", 0, 10_000, &mut fs_rename).unwrap();
        assert_eq!(next.first, 10_000);
        assert_eq!(std::fs::read_dir(arc.join("quarantine")).unwrap().count(), 2);
        std::fs::remove_dir_all(&arc).unwrap();
    }

    /// The replicas under an arc folder (replicas_on_disk without a node).
    fn replicas_on_disk_at(arc: &Path) -> Vec<Replica> {
        let Ok(rd) = std::fs::read_dir(arc.join("sealed")) else { return Vec::new() };
        rd.filter_map(|e| read_replica(&e.ok()?.path())).collect()
    }

    /// On Windows itself: a reader holding sealed.bin without delete sharing makes the folder move fail with a sharing
    /// violation; once it lets go, the close goes through (the case the Windows node hit).
    #[cfg(windows)]
    #[test]
    fn windows_close_waits_out_a_file_held_without_delete_sharing() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        let arc = arc_tmp("win");
        let owner = [6u8; 32];
        let net = arcade_arc::params::TESTNET;
        let (o, blocks) = an_open_segment(&arc, &owner);
        let held = std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(o.dir.join("offsets.bin")).unwrap();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            drop(held);
        });
        let r = o.close_at(&arc, &net, &owner, &mut fs_rename).unwrap();
        t.join().unwrap();
        assert_replica_reads_back(&r, &owner, &blocks);
        std::fs::remove_dir_all(&arc).unwrap();
    }

    /// An old segment: sealed.bin plus both full hash files, roots taken from those files.
    fn old_layout(
        leaves: u64,
    ) -> (
        PathBuf,
        [u8; 32],
        Replica,
        Vec<[u8; DATA_LEAF]>,
        Vec<Hash>,
        Vec<Hash>,
    ) {
        let dir = std::env::temp_dir().join(format!("arcseal-old-{leaves}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let owner = [7u8; 32];
        let segment = [9u8; 32];
        let data: Vec<[u8; DATA_LEAF]> = (0..leaves)
            .map(|i| {
                let mut l = [0u8; DATA_LEAF];
                l[..8].copy_from_slice(&i.to_le_bytes());
                l[8] = (i % 251) as u8;
                l
            })
            .collect();
        let sealed: Vec<[u8; SEALED_LEAF]> = data
            .iter()
            .enumerate()
            .map(|(i, d)| sloth::seal_leaf(&owner, &segment, i as u64, d))
            .collect();
        std::fs::write(dir.join("sealed.bin"), sealed.concat()).unwrap();
        let dh: Vec<Hash> = data.iter().map(|d| merkle::leaf_hash(d)).collect();
        let sh: Vec<Hash> = sealed.iter().map(|s| merkle::leaf_hash(s)).collect();
        std::fs::write(dir.join("data.hashes"), dh.concat()).unwrap();
        std::fs::write(dir.join("sealed.hashes"), sh.concat()).unwrap();
        let r = Replica {
            chain: "peptest".into(),
            family: 0,
            first: 0,
            last: 9,
            bytes: leaves * DATA_LEAF as u64,
            leaves,
            segment,
            root: merkle::root(&dh).unwrap(),
            replica_root: merkle::root(&sh).unwrap(),
            mask: segment,
            dir: dir.clone(),
        };
        (dir, owner, r, data, dh, sh)
    }

    /// Openings, fraud-check pages and run paths from the cache equal the full hash files, and the
    /// files go only once the cache has been read back.
    #[test]
    fn compact_openings_match_the_full_hash_files() {
        let leaves = 2_100u64;
        let (dir, owner, r, data, dh, sh) = old_layout(leaves);
        let picks = [0u64, 1, 1023, 1024, 1025, leaves - 1];
        let expect_paths: Vec<(Vec<Hash>, Vec<Hash>)> = picks
            .iter()
            .map(|&i| (merkle::path(&sh, i).unwrap(), merkle::path(&dh, i).unwrap()))
            .collect();
        let page_at = [(0u64, 1_900u64), (1_000, 400), (2_000, 100)];
        let expect_pages: Vec<Vec<u8>> = page_at
            .iter()
            .map(|&(f, n)| {
                dh[f as usize..(f + n) as usize]
                    .iter()
                    .flatten()
                    .copied()
                    .collect()
            })
            .collect();
        let runs = [(0u64, 1u64), (1_000, 50), (1_020, 500), (leaves - 10, 10)];
        let expect_runs: Vec<Vec<Hash>> = runs
            .iter()
            .map(|&(f, n)| merkle::run_path(&dh, f, n).unwrap())
            .collect();
        // A cache that isn't this replica is ignored, and the good files replace it.
        std::fs::write(dir.join("tree.cache"), b"not a cache").unwrap();
        let opened = r.open(&owner, &picks).unwrap();
        assert!(
            !dir.join("data.hashes").exists() && !dir.join("sealed.hashes").exists(),
            "the hash files go after the cache checks out"
        );
        assert!(dir.join("tree.cache").exists());
        for ((o, i), (sp, dp)) in opened.iter().zip(picks).zip(&expect_paths) {
            assert_eq!(o.data, data[i as usize]);
            assert_eq!(&o.sealed_path, sp);
            assert_eq!(&o.data_path, dp);
            assert!(merkle::verify(
                &r.replica_root,
                leaves,
                i,
                &merkle::leaf_hash(&o.sealed),
                &o.sealed_path
            ));
            assert!(merkle::verify(
                &r.root,
                leaves,
                i,
                &merkle::leaf_hash(&o.data),
                &o.data_path
            ));
        }
        for ((f, n), expect) in page_at.iter().zip(&expect_pages) {
            assert_eq!(
                &r.data_hash_page(&owner, *f, *n).unwrap(),
                expect,
                "hash page {f}+{n}"
            );
        }
        for ((f, n), expect) in runs.iter().zip(&expect_runs) {
            assert_eq!(
                &r.data_run_path(&owner, *f, *n).unwrap(),
                expect,
                "run {f}+{n}"
            );
        }
        // Timed on the cache alone: the hash files are already gone.
        let one = std::time::Instant::now();
        r.open(&owner, &[1024]).unwrap();
        let one = one.elapsed();
        let spread: Vec<u64> = (0..16).map(|k| k * leaves / 16).collect();
        let many = std::time::Instant::now();
        r.open(&owner, &spread).unwrap();
        let many = many.elapsed();
        let page = std::time::Instant::now();
        r.data_hash_page(&owner, 0, 1_900).unwrap();
        let page = page.elapsed();
        let hash_bytes = leaves * 32 * 2;
        let cache_bytes = std::fs::metadata(dir.join("tree.cache")).unwrap().len();
        assert!(
            cache_bytes * 10 < hash_bytes,
            "cache {cache_bytes} is not smaller than the hash files {hash_bytes}"
        );
        assert!(
            one.as_secs() < 2 && many.as_secs() < 5,
            "an opening has to be well inside the 20-block answer window"
        );
        let full_leaves = (16u64 * 1024 * 1024).div_ceil(DATA_LEAF as u64);
        let full: Vec<Hash> = (0..full_leaves)
            .map(|i| merkle::leaf_hash(&i.to_le_bytes()))
            .collect();
        let full_cache = merkle::SubtreeCache::from_hashes(&full, merkle::SUBTREE_BLOCK).unwrap();
        let full_bytes = encode_cache(&full_cache, &full_cache).unwrap().len();
        eprintln!(
            "sample segment: {leaves} leaves, hash files {hash_bytes} bytes, tree.cache {cache_bytes} bytes, one opening {one:?}, 16 openings {many:?}, 1900-hash page {page:?}"
        );
        eprintln!(
            "16 MiB segment: {full_leaves} leaves, hash files {} bytes, tree.cache {full_bytes} bytes",
            full_leaves * 64
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A hash file that isn't this replica's tree is not removed, and openings still match the sealed copy.
    #[test]
    fn a_hash_file_that_does_not_match_is_left_in_place() {
        let (dir, owner, r, data, dh, sh) = old_layout(48);
        let mut bad = std::fs::read(dir.join("data.hashes")).unwrap();
        bad[0] ^= 0xff;
        std::fs::write(dir.join("data.hashes"), &bad).unwrap();
        let mut bad_s = std::fs::read(dir.join("sealed.hashes")).unwrap();
        bad_s[10] ^= 0xff;
        std::fs::write(dir.join("sealed.hashes"), &bad_s).unwrap();
        let opened = r.open(&owner, &[0, 47]).unwrap();
        assert!(
            dir.join("data.hashes").exists() && dir.join("sealed.hashes").exists(),
            "unverified hash files stay"
        );
        assert!(
            dir.join("tree.cache").exists(),
            "the sealed copy still produced a cache"
        );
        for (o, i) in opened.iter().zip([0u64, 47]) {
            assert_eq!(o.data, data[i as usize]);
            assert_eq!(o.data_path, merkle::path(&dh, i).unwrap());
            assert_eq!(o.sealed_path, merkle::path(&sh, i).unwrap());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Closing a segment writes the cache and no hash files, and the openings prove against both roots.
    #[test]
    fn closing_writes_the_subtree_cache_and_not_the_hash_files() {
        let arc = arc_tmp("cache");
        let owner = [7u8; 32];
        let net = arcade_arc::params::TESTNET;
        let (o, blocks) = an_open_segment(&arc, &owner);
        let r = o.close_at(&arc, &net, &owner, &mut fs_rename).unwrap();
        assert!(r.dir.join("tree.cache").exists());
        assert!(!r.dir.join("data.hashes").exists() && !r.dir.join("sealed.hashes").exists());
        let opened = r.open(&owner, &[0, r.leaves - 1]).unwrap();
        for (o, i) in opened.iter().zip([0u64, r.leaves - 1]) {
            assert!(merkle::verify(
                &r.replica_root,
                r.leaves,
                i,
                &merkle::leaf_hash(&o.sealed),
                &o.sealed_path
            ));
            assert!(merkle::verify(
                &r.root,
                r.leaves,
                i,
                &merkle::leaf_hash(&o.data),
                &o.data_path
            ));
        }
        assert_replica_reads_back(&r, &owner, &blocks);
        std::fs::remove_dir_all(&arc).unwrap();
    }
}
