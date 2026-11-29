//! Index init, part 2 (docs/INDEXINIT.md §2.2): a protocol index (ord and its riders) built in
//! bulk from the stored blocks instead of walked block by block.
//!
//! The walk (`ChainDb::backfill_for`) parses every block and looks up the spent output of every
//! input of every transaction before it hands the block to the indexer. Almost none of that is
//! needed: an index like ord only reads the transactions that carry an envelope or spend a coin
//! it has rows for. So:
//!
//! - **extract** (parallel, any order): every stored block is read once and, per transaction,
//!   whether it is a candidate by its own bytes ([`Bulk::candidate`]) and a fingerprint of each
//!   coin it spends go to a **stream** (one file per reader span, blocks in height order, each
//!   block's entries zstd-compressed). For an index that says so ([`Bulk::slim`]) the entry is
//!   the transaction itself, cut down to what the index's code reads (its id, the outpoints it
//!   spends, input 0's script when it is a candidate, its outputs), so the pass never goes back
//!   to the block. When
//!   the address build reads the same blocks for its join (crate::ixinit), the stream is written
//!   by that read (the **tap**): the chain is read once for both.
//! - **the pass** (in height order, one thread): the stream's fingerprints are checked against
//!   the **live set** (the fingerprints of the coins the index has rows for, in memory). Only a
//!   transaction that is a candidate or spends a live coin (or a coin made earlier in the same
//!   block by a transaction that matters) is taken from the stream (or, without slim entries
//!   or with `ARCADE_INDEX_INIT_REREAD=1`, read from its block again), and those go
//!   through the index's own block code ([`Bulk::connect_sparse`], which shares its
//!   per-transaction code with the walk). Each block's journal records and progress row are
//!   made exactly as the walk makes them, without undo records: the pass ends at the settled
//!   height (tip less UNDO_DEPTH), where the walk carries on.
//! - **the write**: the pass's rows go to memory first (crate::undo::Overlay) and to the store
//!   in key order, in one write transaction, when the memory budget (ARCADE_INIT_INDEX_MB) is
//!   reached, every 15 minutes, on a stop and at the end. The walk commits every few hundred
//!   blocks and so rewrites a database page per row per commit (Pepecoin: ~40 KB written per
//!   inscription); written sorted, a page is written once per write however many rows it gets.
//!
//! A fingerprint is 64 bits and unkeyed. The live set counts rows per fingerprint, so two coins
//! sharing one can only make a transaction be read that then changes nothing (the index's own
//! code still looks its rows up by the full outpoint): never a missed spend, never another row.
//!
//! Each write holds whole blocks and the index's height, so a stop or a crash at any point
//! leaves a walked-looking index at the height of the last write; the pass (or the walk) goes
//! on from the next block. The live set is read back from the index's table at a start.

use crate::db::{is_pruned, ChainDb, UNDO_DEPTH};
use crate::indexer::{Indexer, SparseCtx};
use crate::schema::*;
use crate::undo::{Logged, Overlay};
use arcade_chain::params::ChainParams;
use arcade_chain::{Hash256, Tx};
use arcade_store::key::be_u32;
use arcade_store::{Result, StoreError};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// An index this far behind the settled height is built in bulk; nearer, it is walked.
pub const MIN_BEHIND: u32 = 100_000;
/// Blocks per read snapshot of the pass at most (and at least one).
const READ_BLOCKS: u32 = if cfg!(test) { 5 } else { 20_000 };
/// Rows (MB, as held in memory) one write of the pass holds at most: the chain's other writers
/// (new blocks) wait while it is written.
const FLUSH_MB: u64 = 4096;
/// The pass writes what it holds in memory at least this often (a crash loses no more).
const CHECKPOINT: Duration = Duration::from_secs(15 * 60);
/// Bytes of memory one live coin costs (a map entry with its slack).
const LIVE_BYTES: u64 = 34;

fn err(s: impl Into<String>) -> StoreError {
    StoreError::Other(s.into())
}

fn io(e: std::io::Error) -> StoreError {
    StoreError::Other(e.to_string())
}

/// The fingerprint of a coin (see the module notes on why 64 unkeyed bits are enough).
pub fn fp(txid: &[u8], vout: u32) -> u64 {
    let a = u64::from_le_bytes(txid[..8].try_into().unwrap());
    let b = u64::from_le_bytes(txid[8..16].try_into().unwrap());
    (a ^ b.rotate_left(29)).wrapping_add((vout as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15))
}

/// One phase's progress for the chain status.
#[derive(Clone, Debug, Default)]
pub struct PhaseProgress {
    /// 0 waiting, 1 running, 2 done.
    pub state: u8,
    pub at: u64,
    pub of: u64,
    pub unit: &'static str,
    pub note: String,
}

/// A bulk build's progress: the extract (reading the stored blocks) and the pass.
#[derive(Clone, Debug, Default)]
pub struct Progress {
    pub index: String,
    pub extract: PhaseProgress,
    pub pass: PhaseProgress,
}

/// What the bulk builds of one ChainDb share.
#[derive(Default)]
pub(crate) struct Shared {
    /// Chain -> where its streams go (unset: no bulk builds on the chain).
    dirs: Mutex<HashMap<u16, PathBuf>>,
    /// MIN_BEHIND, when set otherwise (tests, an operator's choice).
    min_behind: AtomicU32,
    min_set: AtomicBool,
    /// Indexes a pass is writing: their walk waits.
    active: Mutex<HashSet<(u16, String)>>,
    /// Chains whose stream the address build's read is writing now.
    tapping: Mutex<HashSet<u16>>,
    /// Chains whose stream a build's own read is writing now.
    extracting: Mutex<HashSet<u16>>,
    /// Indexes whose bulk build gave way to the walk until the next start (the live set did
    /// not fit, blocks held by other arcades).
    gave_up: Mutex<HashSet<(u16, String)>>,
    progress: Mutex<HashMap<u16, Progress>>,
    /// Counts for tests and timing lines: transactions run through the index, values looked up.
    pub(crate) ran: AtomicU64,
    pub(crate) values: AtomicU64,
    /// Transactions the passes read from their block again (not taken from the stream).
    pub(crate) reread_txs: AtomicU64,
    /// Store reads of the passes that found nothing (the key filters' false hits, mostly).
    pub(crate) store_misses: AtomicU64,
    /// The pass reads what matters from its block again (the path before the slim stream):
    /// 0 by ARCADE_INDEX_INIT_REREAD, 1 no, 2 yes.
    pub(crate) reread: std::sync::atomic::AtomicU8,
    /// Tests: stop the pass after this many stretches of blocks (0: never).
    pub(crate) stop_after_writes: AtomicU32,
    /// Tests: a stop leaves without writing what is in memory, as a crash would.
    pub(crate) crash_on_stop: AtomicBool,
    /// The pass's memory in MB + 1 when set otherwise than by ARCADE_INIT_INDEX_MB (0: not set).
    pub(crate) mem_mb: AtomicU64,
    /// Index files written during the builds (crate::ixdirect): on with these options.
    pub(crate) direct: Mutex<Option<crate::ixconv::Options>>,
    /// The direct write's progress: (chain, "addresses" | "ord") -> rows.
    pub(crate) direct_progress: Mutex<HashMap<(u16, &'static str), PhaseProgress>>,
}

impl Shared {
    pub(crate) fn reread(&self) -> bool {
        match self.reread.load(Ordering::Relaxed) {
            1 => false,
            2 => true,
            _ => std::env::var("ARCADE_INDEX_INIT_REREAD").is_ok_and(|v| v == "1"),
        }
    }
    pub(crate) fn is_active(&self, c: u16, name: &str) -> bool {
        self.active.lock().unwrap().contains(&(c, name.to_string()))
    }
}

/// Removes its mark from a set when dropped.
pub(crate) struct Mark<'a, T: std::hash::Hash + Eq + Clone>(&'a Mutex<HashSet<T>>, T);

impl<'a, T: std::hash::Hash + Eq + Clone> Mark<'a, T> {
    fn set(m: &'a Mutex<HashSet<T>>, v: T) -> Option<Self> {
        m.lock().unwrap().insert(v.clone()).then_some(Mark(m, v))
    }
}

impl<T: std::hash::Hash + Eq + Clone> Drop for Mark<'_, T> {
    fn drop(&mut self) {
        self.0.lock().unwrap().remove(&self.1);
    }
}

// ---------------- the stream ----------------

const META: &str = "meta";

/// A complete stream's record: which index it is for and the heights it covers.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Meta {
    c: u16,
    name: String,
    from: u32,
    to: u32,
}

fn read_meta(dir: &Path) -> Option<Meta> {
    let t = std::fs::read_to_string(dir.join(META)).ok()?;
    let f: Vec<&str> = t.split_whitespace().collect();
    if f.len() != 5 || f[0] != "ixstream2" {
        return None;
    }
    Some(Meta { c: f[1].parse().ok()?, name: f[2].to_string(), from: f[3].parse().ok()?, to: f[4].parse().ok()? })
}

fn span_file(dir: &Path, first: u32) -> PathBuf {
    dir.join(format!("o-{first:010}.span"))
}

/// Writes a stream from block readers (several threads, each with its own [`TapState`]).
pub(crate) struct Tap<'p> {
    dir: PathBuf,
    ix: Arc<dyn Indexer>,
    params: &'p ChainParams,
    name: String,
    /// Entries carry the transaction cut down to what the index reads (see [`Bulk::slim`]).
    slim: bool,
    pub(crate) from: u32,
    pub(crate) to: u32,
}

/// zstd level of a stream block (the quickest: the stream is written once and read once).
const STREAM_LEVEL: i32 = 1;
/// Entry flags: a candidate; a slim transaction follows (else only its inputs' fingerprints).
const E_CAND: u8 = 1;
const E_SLIM: u8 = 2;

/// One reader's part: the span file it is writing and the block it is in.
#[derive(Default)]
pub(crate) struct TapState {
    file: Option<BufWriter<std::fs::File>>,
    last: u32,
    /// The block being read: height, block number, its entries (count, bytes).
    block: Option<(u32, u32, u32, Vec<u8>)>,
}

impl<'p> Tap<'p> {
    fn new(dir: &Path, ix: Arc<dyn Indexer>, params: &'p ChainParams, from: u32, to: u32, reread: bool) -> Result<Tap<'p>> {
        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(dir).map_err(io)?;
        let slim = !reread && ix.bulk().is_some_and(|b| b.slim(params));
        Ok(Tap { dir: dir.to_path_buf(), name: ix.name().to_string(), ix, params, slim, from, to })
    }

    fn flush_block(&self, st: &mut TapState) -> Result<()> {
        let Some((h, b, n, bytes)) = st.block.take() else { return Ok(()) };
        if st.file.is_none() || st.last + 1 != h {
            if let Some(mut f) = st.file.take() {
                f.flush().map_err(io)?;
            }
            st.file = Some(BufWriter::with_capacity(1 << 20, std::fs::File::create(span_file(&self.dir, h)).map_err(io)?));
        }
        let f = st.file.as_mut().unwrap();
        f.write_all(&h.to_le_bytes()).map_err(io)?;
        f.write_all(&b.to_le_bytes()).map_err(io)?;
        f.write_all(&n.to_le_bytes()).map_err(io)?;
        let packed = zstd::bulk::compress(&bytes, STREAM_LEVEL).map_err(io)?;
        f.write_all(&(bytes.len() as u32).to_le_bytes()).map_err(io)?;
        f.write_all(&(packed.len() as u32).to_le_bytes()).map_err(io)?;
        f.write_all(&packed).map_err(io)?;
        st.last = h;
        Ok(())
    }

    /// A reader starts block `h` (block number `b`). Heights come in order within a span.
    pub(crate) fn begin(&self, st: &mut TapState, h: u32, b: u32) -> Result<()> {
        self.flush_block(st)?;
        if h >= self.from && h <= self.to {
            st.block = Some((h, b, 0, Vec::new()));
        }
        Ok(())
    }

    /// One transaction of the block begun, at position `pos`.
    pub(crate) fn tx(&self, st: &mut TapState, pos: u32, tx: &Tx) {
        let Some((_, _, n, bytes)) = st.block.as_mut() else { return };
        if tx.is_coinbase() {
            return;
        }
        let cand = self.ix.bulk().is_some_and(|b| b.candidate(self.params, tx));
        let u32le = |b: &mut Vec<u8>, v: usize| b.extend_from_slice(&(v as u32).to_le_bytes());
        bytes.extend_from_slice(&pos.to_le_bytes());
        bytes.push(if cand { E_CAND } else { 0 } | if self.slim { E_SLIM } else { 0 });
        // The entry's length, filled in below.
        let at = bytes.len();
        u32le(bytes, 0);
        u32le(bytes, tx.inputs.len());
        if self.slim {
            for i in &tx.inputs {
                bytes.extend_from_slice(&i.prevout.txid.0);
                bytes.extend_from_slice(&i.prevout.vout.to_le_bytes());
            }
            bytes.extend_from_slice(&tx.txid.0);
            if cand {
                let sig = tx.inputs.first().map(|i| i.script_sig.as_slice()).unwrap_or(&[]);
                u32le(bytes, sig.len());
                bytes.extend_from_slice(sig);
            }
            u32le(bytes, tx.outputs.len());
            for o in &tx.outputs {
                bytes.extend_from_slice(&o.value.to_le_bytes());
                u32le(bytes, o.script_pubkey.len());
                bytes.extend_from_slice(&o.script_pubkey);
            }
        } else {
            for i in &tx.inputs {
                bytes.extend_from_slice(&fp(&i.prevout.txid.0, i.prevout.vout).to_le_bytes());
            }
        }
        let len = (bytes.len() - at - 4) as u32;
        bytes[at..at + 4].copy_from_slice(&len.to_le_bytes());
        *n += 1;
    }

    /// A reader is done.
    pub(crate) fn done(&self, st: &mut TapState) -> Result<()> {
        self.flush_block(st)?;
        if let Some(mut f) = st.file.take() {
            f.flush().map_err(io)?;
        }
        Ok(())
    }

    /// Every block was read: the stream is complete.
    pub(crate) fn finish(&self) -> Result<()> {
        let tmp = self.dir.join("meta.tmp");
        std::fs::write(&tmp, format!("ixstream2 {} {} {} {}\n", self.params.chain_no, self.name, self.from, self.to)).map_err(io)?;
        std::fs::rename(&tmp, self.dir.join(META)).map_err(io)
    }

    /// The read was cut short: nothing is kept.
    pub(crate) fn discard(&self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// One transaction of a stream block: its position, whether it is a candidate, and either its
/// inputs' fingerprints or the transaction cut down (the rest of the entry after the inputs).
struct StreamTx<'a> {
    pos: u32,
    cand: bool,
    slim: bool,
    /// The inputs: 8 bytes each (a fingerprint), slim 36 (the outpoint).
    ins: &'a [u8],
    rest: &'a [u8],
}

fn short() -> StoreError {
    err("the index build's stream is cut short")
}

fn take<'a>(b: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    if b.len() < n {
        return Err(short());
    }
    let (x, y) = b.split_at(n);
    *b = y;
    Ok(x)
}

fn take_u32(b: &mut &[u8]) -> Result<u32> {
    Ok(u32::from_le_bytes(take(b, 4)?.try_into().unwrap()))
}

impl<'a> StreamTx<'a> {
    /// The next entry of a block's bytes.
    fn next(b: &mut &'a [u8]) -> Result<StreamTx<'a>> {
        let pos = take_u32(b)?;
        let flags = take(b, 1)?[0];
        let len = take_u32(b)? as usize;
        let mut e = take(b, len)?;
        let slim = flags & E_SLIM != 0;
        let nin = take_u32(&mut e)? as usize;
        let ins = take(&mut e, nin.checked_mul(if slim { 36 } else { 8 }).ok_or_else(short)?)?;
        Ok(StreamTx { pos, cand: flags & E_CAND != 0, slim, ins, rest: e })
    }

    /// The fingerprints of the coins it spends.
    fn fps(&self) -> impl Iterator<Item = u64> + '_ {
        let slim = self.slim;
        self.ins.chunks_exact(if slim { 36 } else { 8 }).map(move |x| {
            if slim {
                fp(&x[..32], u32::from_le_bytes(x[32..36].try_into().unwrap()))
            } else {
                u64::from_le_bytes(x.try_into().unwrap())
            }
        })
    }

    /// A slim entry as a transaction: its id, the outpoints it spends, input 0's script when it
    /// is a candidate, its outputs. Nothing else of it is set (see [`Bulk::slim`]).
    fn tx(&self) -> Result<Tx> {
        let mut e = self.rest;
        let txid = Hash256(take(&mut e, 32)?.try_into().unwrap());
        let mut inputs: Vec<arcade_chain::TxIn> = self
            .ins
            .chunks_exact(36)
            .map(|x| arcade_chain::TxIn {
                prevout: arcade_chain::OutPoint { txid: Hash256(x[..32].try_into().unwrap()), vout: u32::from_le_bytes(x[32..36].try_into().unwrap()) },
                script_sig: Vec::new(),
                sequence: 0,
                witness: Vec::new(),
            })
            .collect();
        if self.cand {
            let n = take_u32(&mut e)? as usize;
            let sig = take(&mut e, n)?;
            if let Some(i) = inputs.first_mut() {
                i.script_sig = sig.to_vec();
            }
        }
        let nout = take_u32(&mut e)? as usize;
        let mut outputs = Vec::with_capacity(nout.min(1 << 16));
        for _ in 0..nout {
            let value = u64::from_le_bytes(take(&mut e, 8)?.try_into().unwrap());
            let n = take_u32(&mut e)? as usize;
            outputs.push(arcade_chain::TxOut { value, script_pubkey: take(&mut e, n)?.to_vec() });
        }
        Ok(Tx { version: 0, time: None, inputs, outputs, lock_time: 0, txid, raw: Vec::new(), hogex: false })
    }
}

/// Reads a stream in height order.
struct Stream {
    files: BTreeMap<u32, PathBuf>,
    cur: Option<BufReader<std::fs::File>>,
    /// The height the next record of `cur` holds.
    next: u32,
}

impl Stream {
    fn open(dir: &Path) -> Result<Stream> {
        let mut files = BTreeMap::new();
        for e in std::fs::read_dir(dir).map_err(io)?.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if let Some(h) = name.strip_prefix("o-").and_then(|n| n.strip_suffix(".span")).and_then(|n| n.parse::<u32>().ok()) {
                files.insert(h, e.path());
            }
        }
        Ok(Stream { files, cur: None, next: 0 })
    }

    /// The next record: its height, block number, entries and their bytes (not unpacked for a
    /// height below `want`: a pass going on after a stop skips those).
    fn record(f: &mut BufReader<std::fs::File>, want: u32) -> Result<Option<(u32, u32, u32, Vec<u8>)>> {
        let mut head = [0u8; 20];
        match f.read_exact(&mut head[..1]) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(io(e)),
        }
        f.read_exact(&mut head[1..]).map_err(io)?;
        let le = |i: usize| u32::from_le_bytes(head[i..i + 4].try_into().unwrap());
        let (h, b, n, len, packed) = (le(0), le(4), le(8), le(12) as usize, le(16) as usize);
        if h < want {
            f.seek_relative(packed as i64).map_err(io)?;
            return Ok(Some((h, b, n, Vec::new())));
        }
        let mut raw = vec![0u8; packed];
        f.read_exact(&mut raw).map_err(io)?;
        let bytes = zstd::bulk::decompress(&raw, len).map_err(io)?;
        if bytes.len() != len {
            return Err(short());
        }
        Ok(Some((h, b, n, bytes)))
    }

    /// Height `h`'s record: its block number, how many entries it has and their bytes. Heights
    /// are asked in order.
    fn block(&mut self, h: u32) -> Result<(u32, u32, Vec<u8>)> {
        let gone = || err(format!("the index build's stream has no block {h}"));
        if self.cur.is_none() || self.next != h {
            let (_, path) = self.files.range(..=h).next_back().ok_or_else(gone)?;
            self.cur = Some(BufReader::with_capacity(1 << 20, std::fs::File::open(path).map_err(io)?));
        }
        loop {
            let Some((rh, b, n, bytes)) = Self::record(self.cur.as_mut().unwrap(), h)? else {
                // The span ended: the next one starts at this height.
                let path = self.files.get(&h).ok_or_else(gone)?;
                self.cur = Some(BufReader::with_capacity(1 << 20, std::fs::File::open(path).map_err(io)?));
                self.files.remove(&h);
                continue;
            };
            if rh == h {
                self.next = h + 1;
                return Ok((b, n, bytes));
            }
            if rh > h {
                return Err(gone());
            }
        }
    }
}

// ---------------- plan ----------------

/// An index that can be built in bulk now: the indexer, its scratch folder, the next height it
/// needs and the settled height.
type Span = (Arc<dyn Indexer>, PathBuf, u32, u32);

/// What a bulk build of an index would do now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// Nothing: the index is walked (and why).
    Walk(String),
    /// Not yet (and what it waits on), for these heights. `tap`: the address build's read is
    /// to write the stream.
    Wait { why: String, tap: bool, from: u32, to: u32 },
    /// Read the stored blocks of these heights into a stream.
    Extract { from: u32, to: u32 },
    /// Run the pass over these heights (their stream is complete).
    Pass { from: u32, to: u32 },
}

/// How a run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ran {
    /// The index is at the settled height (or as far as its stream went): the walk carries on.
    Done { blocks: u64 },
    /// Stopped by the caller; what was written stays, the next run goes on.
    Stopped,
    /// Nothing to do, or not now (the plan says why).
    Not(Plan),
}

impl ChainDb {
    /// Where chain `c`'s bulk index builds keep their stream (None: no bulk builds on it).
    pub fn set_index_init_dir(&self, c: u16, dir: Option<PathBuf>) {
        let mut d = self.ixbulk.dirs.lock().unwrap();
        match dir {
            Some(p) => d.insert(c, p),
            None => d.remove(&c),
        };
    }

    /// How far behind the settled height an index must be to be built in bulk (default MIN_BEHIND).
    pub fn set_index_init_min(&self, blocks: u32) {
        self.ixbulk.min_behind.store(blocks, Ordering::Relaxed);
        self.ixbulk.min_set.store(true, Ordering::Relaxed);
    }

    fn index_init_min(&self) -> u32 {
        if self.ixbulk.min_set.load(Ordering::Relaxed) { self.ixbulk.min_behind.load(Ordering::Relaxed) } else { MIN_BEHIND }
    }

    /// A bulk build's progress on a chain, while one runs or waits.
    pub fn index_init_progress(&self, c: u16) -> Option<Progress> {
        self.ixbulk.progress.lock().unwrap().get(&c).cloned()
    }

    /// Whether a bulk build's pass is writing this index now (its walk waits).
    pub fn index_init_active(&self, c: u16, name: &str) -> bool {
        self.ixbulk.is_active(c, name)
    }

    /// Transactions the passes ran through their index's code, and spent values they looked up.
    pub fn index_init_counts(&self) -> (u64, u64) {
        (self.ixbulk.ran.load(Ordering::Relaxed), self.ixbulk.values.load(Ordering::Relaxed))
    }

    /// Tests: a pass stops after this many stretches of blocks (0: never), as a stop cutting
    /// it short would; with `crash`, without writing what it holds in memory (as a crash).
    #[doc(hidden)]
    pub fn index_init_stop_after(&self, stretches: u32, crash: bool) {
        self.ixbulk.stop_after_writes.store(stretches, Ordering::Relaxed);
        self.ixbulk.crash_on_stop.store(crash, Ordering::Relaxed);
    }

    /// The memory a pass may use for its rows not yet written and its live set, in MB
    /// (default: ARCADE_INIT_INDEX_MB, else a quarter of the machine's memory).
    pub fn set_index_init_mem_mb(&self, mb: u64) {
        self.ixbulk.mem_mb.store(mb + 1, Ordering::Relaxed);
    }

    /// Whether the pass reads the transactions that matter from their blocks again (the path
    /// before the slim stream, kept to compare against): None = by `ARCADE_INDEX_INIT_REREAD=1`.
    pub fn set_index_init_reread(&self, on: Option<bool>) {
        self.ixbulk.reread.store(match on { None => 0, Some(false) => 1, Some(true) => 2 }, Ordering::Relaxed);
    }

    /// Transactions the passes read from their blocks again.
    pub fn index_init_reread_count(&self) -> u64 {
        self.ixbulk.reread_txs.load(Ordering::Relaxed)
    }

    /// Store reads of the passes that found nothing: a row looked for in the store that is not
    /// there (a false hit of the key filters, or a row deleted since it was stored).
    pub fn index_init_store_misses(&self) -> u64 {
        self.ixbulk.store_misses.load(Ordering::Relaxed)
    }

    fn bulk_indexer(&self, c: u16, name: &str) -> Option<Arc<dyn Indexer>> {
        self.indexers.read().unwrap().iter().find(|(ch, i)| *ch == c && i.name() == name).map(|(_, i)| i.clone()).filter(|i| i.bulk().is_some())
    }

    fn set_progress(&self, c: u16, f: impl FnOnce(&mut Progress)) {
        f(self.ixbulk.progress.lock().unwrap().entry(c).or_default());
    }

    /// The next height an index needs and the settled height, when the index can be built in
    /// bulk at all; else why not.
    fn bulk_span(&self, params: &ChainParams, name: &str) -> Result<std::result::Result<Span, String>> {
        let c = params.chain_no;
        let Some(ix) = self.bulk_indexer(c, name) else { return Ok(Err("this index is only walked".into())) };
        let Some(dir) = self.ixbulk.dirs.lock().unwrap().get(&c).cloned() else { return Ok(Err("bulk builds are off".into())) };
        if self.ixbulk.gave_up.lock().unwrap().contains(&(c, name.to_string())) {
            return Ok(Err("the bulk build gave way to the walk".into()));
        }
        let Some(tip) = self.tip(c)? else { return Ok(Err("no blocks yet".into())) };
        let next = match self.indexed_to(c, name)? {
            Some(h) => h + 1,
            None => ix.start_height(params),
        };
        let settled = tip.height.saturating_sub(UNDO_DEPTH);
        if tip.height < UNDO_DEPTH || next > settled {
            return Ok(Err("within the last blocks: walked".into()));
        }
        Ok(Ok((ix, dir, next, settled)))
    }

    /// What a bulk build of index `name` would do now. `force`: also when the index is near the
    /// tip (a build asked for by hand). `alone`: never wait for the address build's read.
    pub fn index_init_plan(&self, params: &ChainParams, name: &str, force: bool, alone: bool) -> Result<Plan> {
        let c = params.chain_no;
        let (_, dir, next, settled) = match self.bulk_span(params, name)? {
            Ok(x) => x,
            Err(why) => {
                // A direct build's rows still wait in its run files (a stop or a crash before its
                // files were written): that is finished first, by a pass over no blocks.
                if self.ixbulk.dirs.lock().unwrap().contains_key(&c) && self.ord_direct_pending(c, name)? {
                    let next = self.indexed_to(c, name)?.map(|h| h + 1).unwrap_or(1).max(1);
                    return Ok(Plan::Pass { from: next, to: next - 1 });
                }
                // Nothing left for a stream to do.
                if let Some(dir) = self.ixbulk.dirs.lock().unwrap().get(&c) {
                    if read_meta(dir).is_some_and(|m| m.c == c && m.name == name) && !self.ixbulk.tapping.lock().unwrap().contains(&c) {
                        let _ = std::fs::remove_dir_all(dir);
                    }
                }
                return Ok(Plan::Walk(why));
            }
        };
        if self.ixbulk.tapping.lock().unwrap().contains(&c) {
            return Ok(Plan::Wait { why: "its transactions are being read together with the address build's (one read of the stored blocks for both)".into(), tap: true, from: next, to: settled });
        }
        if let Some(m) = read_meta(&dir).filter(|m| m.c == c && m.name == name) {
            if m.from <= next && next <= m.to {
                return Ok(Plan::Pass { from: next, to: m.to.min(settled) });
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
        if !force && settled - next + 1 < self.index_init_min() {
            if self.ord_direct_pending(c, name)? {
                return Ok(Plan::Pass { from: next, to: next - 1 });
            }
            return Ok(Plan::Walk("near the tip: walked".into()));
        }
        if self.store(c).read(|r| r.get(STATE, &k_state(c, crate::addrbuild::TXS_PENDING)))?.is_some() {
            return Ok(Plan::Wait { why: "the transaction index is being written".into(), tap: false, from: next, to: settled });
        }
        if !alone && self.join_read_ahead(c)?.is_some_and(|bf| bf >= next) {
            return Ok(Plan::Wait { why: "the address build reads the stored blocks first, for both".into(), tap: true, from: next, to: settled });
        }
        Ok(Plan::Extract { from: next, to: settled })
    }

    /// For the address build's read of heights 1..=upto: the stream it should write on the way,
    /// when an index of the chain waits for a bulk build over those heights.
    pub(crate) fn index_init_tap<'p>(&self, params: &'p ChainParams, upto: u32) -> Option<(Tap<'p>, Mark<'_, u16>)> {
        let c = params.chain_no;
        if self.ixbulk.extracting.lock().unwrap().contains(&c) {
            return None;
        }
        let names: Vec<&'static str> = self.indexers.read().unwrap().iter().filter(|(ch, i)| *ch == c && i.bulk().is_some()).map(|(_, i)| i.name()).collect();
        for name in names {
            if self.ixbulk.is_active(c, name) {
                continue;
            }
            let Ok(Ok((ix, dir, next, settled))) = self.bulk_span(params, name) else { continue };
            if read_meta(&dir).is_some_and(|m| m.c == c && m.name == name && m.from <= next && next <= m.to) {
                continue;
            }
            let to = settled.min(upto);
            if to < next || to - next + 1 < self.index_init_min() {
                continue;
            }
            let mark = Mark::set(&self.ixbulk.tapping, c)?;
            let tap = Tap::new(&dir, ix, params, next, to, self.ixbulk.reread()).ok()?;
            self.set_progress(c, |p| {
                p.index = name.to_string();
                p.extract = PhaseProgress { state: 1, at: 0, of: upto as u64, unit: "blocks", note: "read together with the address build (one read for both)".into() };
                p.pass = PhaseProgress { state: 0, at: 0, of: (to - next + 1) as u64, unit: "blocks", note: String::new() };
            });
            return Some((tap, mark));
        }
        None
    }

    /// The tap's read moved on (the address build's step 1), or ended.
    pub(crate) fn index_init_tap_progress(&self, c: u16, done: u64, finished: Option<bool>) {
        let mut m = self.ixbulk.progress.lock().unwrap();
        match finished {
            None => {
                if let Some(p) = m.get_mut(&c) {
                    p.extract.at = done.min(p.extract.of);
                }
            }
            Some(true) => {
                if let Some(p) = m.get_mut(&c) {
                    p.extract.at = p.extract.of;
                    p.extract.state = 2;
                }
            }
            Some(false) => {
                m.remove(&c);
            }
        }
    }

    /// The build's own read of the stored blocks `from..=to` into a stream. False when stopped.
    #[allow(clippy::too_many_arguments)]
    fn index_init_extract(&self, params: &ChainParams, ix: Arc<dyn Indexer>, dir: &Path, from: u32, to: u32, stop: &AtomicBool, note: &mut dyn FnMut(String)) -> Result<bool> {
        let c = params.chain_no;
        let Some(_mark) = Mark::set(&self.ixbulk.extracting, c) else { return Err(err("another read for this chain's index build is running")) };
        let t0 = Instant::now();
        let name = ix.name();
        let tap = Tap::new(dir, ix, params, from, to, self.ixbulk.reread())?;
        let span = (to - from + 1) as u64;
        self.set_progress(c, |p| {
            p.index = name.to_string();
            p.extract = PhaseProgress { state: 1, at: 0, of: span, unit: "blocks", note: String::new() };
            p.pass = PhaseProgress { state: 0, at: 0, of: span, unit: "blocks", note: String::new() };
        });
        let notes = Mutex::new(Vec::<String>::new());
        let progress = |done: u64, now: &[u32]| {
            self.set_progress(c, |p| p.extract.at = done.min(span));
            let now: Vec<String> = now.iter().map(|h| h.to_string()).collect();
            notes.lock().unwrap().push(format!("index init · extract: reading the stored blocks ({} of {span}; threads at {})", done.min(span), now.join(", ")));
        };
        let each = |st: &mut TapState, h: u32, b: u32, txs: &[(u32, Vec<u8>)]| -> Result<()> {
            tap.begin(st, h, b)?;
            for (p, raw) in txs {
                // The coinbase is never asked about (it is always a block's first transaction).
                if *p == 0 {
                    continue;
                }
                let tx = Tx::parse_with(raw, &params.format).map_err(|e| err(e.to_string()))?;
                tap.tx(st, *p, &tx);
            }
            Ok(())
        };
        let done = |mut st: TapState| tap.done(&mut st);
        let read = std::thread::scope(|sc| {
            let h = sc.spawn(|| crate::ixinit::read_blocks(self, params, from, to, stop, &progress, TapState::default, &each, &done));
            loop {
                let fin = h.is_finished();
                for n in notes.lock().unwrap().drain(..) {
                    note(n);
                }
                if fin {
                    break;
                }
                std::thread::sleep(Duration::from_millis(if cfg!(test) { 1 } else { 500 }));
            }
            h.join().unwrap()
        });
        match read {
            Ok(true) => {
                tap.finish()?;
                self.set_progress(c, |p| {
                    p.extract.at = span;
                    p.extract.state = 2;
                });
                let line = format!("index init · extract ({name}): {span} blocks in {:.1}s", t0.elapsed().as_secs_f64());
                eprintln!("{} {line}", params.name);
                let _ = self.init_add_timing(c, &line);
                Ok(true)
            }
            Ok(false) => {
                tap.discard();
                self.ixbulk.progress.lock().unwrap().remove(&c);
                Ok(false)
            }
            Err(e) => {
                tap.discard();
                self.ixbulk.progress.lock().unwrap().remove(&c);
                Err(e)
            }
        }
    }

    /// The live set: per fingerprint, how many rows the index's live table has for coins of it.
    fn live_set(&self, c: u16, table: &str, stop: &AtomicBool) -> Result<Option<HashMap<u64, u32>>> {
        let mut live: HashMap<u64, u32> = HashMap::new();
        let pre = c.to_be_bytes();
        let mut stopped = false;
        self.store(c).read(|r| {
            let mut n = 0u64;
            r.for_each_prefix(table, &pre, |k, _| {
                if k.len() >= 38 {
                    *live.entry(fp(&k[2..34], be_u32(k, 34))).or_insert(0) += 1;
                }
                n += 1;
                if n.is_multiple_of(1 << 16) && stop.load(Ordering::Relaxed) {
                    stopped = true;
                    return Ok(false);
                }
                Ok(true)
            })
        })?;
        Ok((!stopped).then_some(live))
    }

    /// Build index `name` of a chain in bulk as far as it can be now: the read of the stored
    /// blocks when no stream waits, then the pass to the settled height. Returns when that is
    /// done, when stopped, or at once when there is nothing to do or something to wait for.
    /// `budget`: how long the pass reads under one snapshot of the store before it takes a new
    /// one (its writes come when its memory is full, every 15 minutes, on a stop and at the end).
    #[allow(clippy::too_many_arguments)]
    pub fn index_init_run(&self, params: &ChainParams, name: &str, force: bool, alone: bool, budget: Duration, stop: &AtomicBool, note: &mut dyn FnMut(String)) -> Result<Ran> {
        let c = params.chain_no;
        let (from, to) = match self.index_init_plan(params, name, force, alone)? {
            // Only a direct build's files are left to write.
            Plan::Pass { from, to } if from > to => {
                let Some(_mark) = Mark::set(&self.ixbulk.active, (c, name.to_string())) else { return Err(err("this index's bulk build is already running")) };
                let r = self.ord_direct_finish(params, name, stop, note);
                if !matches!(r, Ok(false)) {
                    self.ixbulk.progress.lock().unwrap().remove(&c);
                    self.set_direct_progress(c, "ord", None);
                }
                return r.map(|done| if done { Ran::Done { blocks: 0 } } else { Ran::Stopped });
            }
            Plan::Pass { from, to } => (from, to),
            Plan::Extract { from, to } => {
                let (ix, dir, ..) = self.bulk_span(params, name)?.map_err(err)?;
                if !self.index_init_extract(params, ix, &dir, from, to, stop, note)? {
                    return Ok(Ran::Stopped);
                }
                (from, to)
            }
            other => {
                if matches!(other, Plan::Walk(_)) && !self.ixbulk.tapping.lock().unwrap().contains(&c) {
                    self.ixbulk.progress.lock().unwrap().remove(&c);
                }
                return Ok(Ran::Not(other));
            }
        };
        let r = self.index_init_pass(params, name, from, to, budget, stop, note);
        if !matches!(r, Ok(Ran::Stopped)) {
            self.ixbulk.progress.lock().unwrap().remove(&c);
            self.set_direct_progress(c, "ord", None);
        }
        r
    }

    #[allow(clippy::too_many_arguments)]
    fn index_init_pass(&self, params: &ChainParams, name: &str, from: u32, to: u32, budget: Duration, stop: &AtomicBool, note: &mut dyn FnMut(String)) -> Result<Ran> {
        let c = params.chain_no;
        let (ix, dir, ..) = self.bulk_span(params, name)?.map_err(err)?;
        let bulk = ix.bulk().ok_or_else(|| err("not a bulk index"))?;
        let Some(_mark) = Mark::set(&self.ixbulk.active, (c, name.to_string())) else { return Err(err("this index's bulk build is already running")) };
        // What a restart goes on from: the heights already done count as done.
        let first = read_meta(&dir).map(|m| m.from).unwrap_or(from).min(from);
        let whole = (to - first + 1) as u64;
        self.set_progress(c, |p| {
            p.index = name.to_string();
            if p.extract.state != 2 {
                p.extract = PhaseProgress { state: 2, at: whole, of: whole, unit: "blocks", note: String::new() };
            }
            p.pass = PhaseProgress { state: 1, at: (from.max(first) - first) as u64, of: whole, unit: "blocks", note: "reading the coins that carry rows".into() };
        });
        let t0 = Instant::now();
        let key = k_state(c, &format!("ix:{name}"));
        let next = || -> Result<u32> { Ok(self.indexed_to(c, name)?.map(|a| a + 1).unwrap_or(ix.start_height(params))) };
        // The live set as of the index's height. The walk stands back from here on (the mark
        // above), but a batch of it begun before may still land: read again until nothing moved.
        note(format!("index init · {name}: reading the coins that carry rows"));
        let (from, mut live) = loop {
            let at = next()?;
            let Some(live) = self.live_set(c, bulk.live_table(), stop)? else { return Ok(Ran::Stopped) };
            if next()? == at {
                break (at, live);
            }
        };
        if from > to {
            let _ = std::fs::remove_dir_all(&dir);
            if !self.ord_direct_finish(params, name, stop, note)? {
                return Ok(Ran::Stopped);
            }
            return Ok(Ran::Done { blocks: 0 });
        }
        // Index files written directly (crate::ixdirect): the settled tables' rows go to sorted
        // run files at each write, and are read from there by the index's own code.
        let direct = self.ord_direct_open(params, name, self.indexed_to(c, name)?.is_none())?;
        let dkey = k_state(c, &crate::ixdirect::direct_state_name(name));
        if direct.is_some() {
            self.set_direct_progress(c, "ord", Some(PhaseProgress { state: 0, at: 0, of: (to - first + 1) as u64, unit: "blocks", note: String::new() }));
        }
        let span = (to - from + 1) as u64;
        // Memory: half for the rows not yet written (the overlay), half for the live set.
        let budget_mb: u64 = self.ixbulk.mem_mb.load(Ordering::Relaxed).checked_sub(1).unwrap_or_else(|| {
            std::env::var("ARCADE_INIT_INDEX_MB").ok().and_then(|v| v.parse().ok()).unwrap_or_else(|| mem_total_mb() / 4)
        });
        let live_max = ((budget_mb << 19) / LIVE_BYTES).max(1 << 20);
        // One write holds the chain's writer for as long as it takes: at most FLUSH_MB of rows a write
        // (ARCADE_INDEX_INIT_FLUSH_MB), whatever the memory allows.
        let flush_mb: u64 = std::env::var("ARCADE_INDEX_INIT_FLUSH_MB").ok().and_then(|v| v.parse().ok()).unwrap_or(FLUSH_MB);
        let over_max = ((budget_mb << 19).min(flush_mb << 20)) as usize;
        let mut stream = Stream::open(&dir)?;
        let journals = ix.journals();
        // Rows go to memory first and to the store in key order, many blocks at a time. What the
        // store already holds of the index's tables is tracked by a filter of its keys (nothing,
        // in a build from the index's first block), so a row that is not there is not looked for
        // there (but for the filter's false hits): without it every new row costs a read of the
        // store, at random. The filters get a quarter of the memory; past it they fill up and
        // their false hits grow (undo::KeyFilter).
        let over = Overlay::new();
        over.set_track_room((budget_mb << 18) as usize);
        let have = self.tables_in(c)?;
        note(format!("index init · {name}: reading the keys the index already has"));
        let live_table = bulk.live_table();
        // Each filter is sized from its table's rows (all chains'), scaled down when they would
        // take more than the room together (3 bytes a key); a filter grows when it fills.
        let mut counts = Vec::new();
        for t in ix.tables() {
            counts.push(if have.contains(t.name) { self.store(c).count(t.name)? } else { 0 });
        }
        let keys: u64 = ix.tables().iter().zip(&counts).map(|(t, n)| if t.name == live_table { 2 * n } else { *n }).sum();
        let scale = ((budget_mb << 18) as f64 / (keys.max(1) * 3) as f64).min(1.0);
        for (t, n) in ix.tables().iter().zip(counts) {
            let expect = (n as f64 * scale) as u64;
            over.track(t.name, expect);
            if t.name == live_table {
                over.track_prefix(t.name, 38, expect);
            }
            let mut stopped = false;
            if have.contains(t.name) {
                let mut seen = 0u64;
                self.store(c).read(|r| {
                    r.for_each_prefix(t.name, &c.to_be_bytes(), |k, _| {
                        over.add_stored(t.name, k);
                        seen += 1;
                        if seen.is_multiple_of(1 << 16) && stop.load(Ordering::Relaxed) {
                            stopped = true;
                            return Ok(false);
                        }
                        Ok(true)
                    })
                })?;
            }
            if stopped {
                return Ok(Ran::Stopped);
            }
        }
        let mut filled = false;
        let (ran0, values0) = self.index_init_counts();
        let mut h = from;
        // The first height the store's rows don't hold yet (the overlay holds it and those after).
        let mut stored = from;
        let mut batches = 0u32;
        let mut matter_txs = 0u64;
        let reread = self.ixbulk.reread();
        let reread0 = self.index_init_reread_count();
        let misses0 = self.index_init_store_misses();
        let (mut flushes, mut flushed_rows, mut flush_secs) = (0u32, 0u64, 0f64);
        let mut last_flush = Instant::now();
        // Write the overlay: one write transaction, every table in key order, with the index's height.
        let mut flush = |over: &Overlay, stored: &mut u32, next: u32, note: &mut dyn FnMut(String)| -> Result<()> {
            if next == *stored {
                return Ok(());
            }
            let t = Instant::now();
            note(format!("index init · {name}: writing blocks {}..={} to the tables in key order (about {} MB of rows)", *stored, next - 1, over.bytes() >> 20));
            let was = *stored;
            let dstate = match &direct {
                Some(d) => Some(d.cut(over)?),
                None => None,
            };
            let rows = self.wstore(c)?.write(|w| {
                if let Some(s) = &dstate {
                    w.put(STATE, &dkey, s)?;
                }
                // The index is where this pass left it (nothing else may write it meanwhile).
                let at = w.get(STATE, &key)?.map(|v| be_u32(&v, 0));
                if at.map(|a| a + 1).unwrap_or(ix.start_height(params)) != was {
                    return Err(err(format!("the {name} index moved while its bulk build ran (at {at:?}, expected to write block {was} next)")));
                }
                over.flush(w)
            })?;
            *stored = next;
            flushes += 1;
            flushed_rows += rows;
            flush_secs += t.elapsed().as_secs_f64();
            Ok(())
        };
        while h <= to {
            if stop.load(Ordering::Relaxed) {
                if !self.ixbulk.crash_on_stop.load(Ordering::Relaxed) {
                    flush(&over, &mut stored, h, note)?;
                }
                return Ok(Ran::Stopped);
            }
            crate::cpushare::pace();
            crate::pace::wait(c);
            let t = Instant::now();
            // A stretch of blocks under one read snapshot (kept short: a long-lived snapshot
            // holds back the store's reuse of pages while the chain writes).
            let n = self.store(c).read(|r| {
                let sealed = std::cell::RefCell::new(HashMap::new());
                let mut n = 0u32;
                while h + n <= to && n < READ_BLOCKS && (n == 0 || t.elapsed() < budget) && (n == 0 || over.bytes() < over_max) {
                    let height = h + n;
                    let hv = r.get(HEIGHT, &k_height(c, height))?.ok_or(StoreError::Corrupt { table: HEIGHT, why: "gap" })?;
                    let b = be_u32(&hv, 32);
                    let (sb, sn, sbytes) = stream.block(height)?;
                    if sb != b {
                        return Err(err(format!("block {height} is not the block the index build read (the chain changed below the settled height)")));
                    }
                    let mut txs: Vec<(u32, Tx)> = Vec::new();
                    // Coins made by this block's own mattering transactions: one of them may get
                    // rows the live set only learns of after the block (inscribed and sent on in
                    // the same block), so a spend of any of them matters too.
                    let mut made: HashSet<u64> = HashSet::new();
                    let mut entries = sbytes.as_slice();
                    for _ in 0..sn {
                        let st = StreamTx::next(&mut entries)?;
                        if !(st.cand || st.fps().any(|f| live.contains_key(&f) || made.contains(&f))) {
                            continue;
                        }
                        // From the stream, cut down to what the index reads; else from its block.
                        let tx = if st.slim && !reread {
                            st.tx()?
                        } else {
                            let raw = r.get(BLOCK_TX, &k_block_tx(c, b, st.pos))?.ok_or_else(|| err(format!("block {height}: a transaction the index build read is gone")))?;
                            if is_pruned(&raw) {
                                return Err(err(format!("block {height}'s transactions are not stored here (Shared storage)")));
                            }
                            self.ixbulk.reread_txs.fetch_add(1, Ordering::Relaxed);
                            Tx::parse_with(&raw, &params.format).map_err(|e| err(e.to_string()))?
                        };
                        made.extend((0..tx.outputs.len() as u32).map(|v| fp(&tx.txid.0, v)));
                        txs.push((st.pos, tx));
                    }
                    matter_txs += txs.len() as u64;
                    self.ixbulk.ran.fetch_add(txs.len() as u64, Ordering::Relaxed);
                    let l = Logged::over(r, &over).with_below(direct.as_ref().map(|d| d as &dyn crate::undo::Below));
                    let value = |op: &arcade_chain::OutPoint| {
                        self.ixbulk.values.fetch_add(1, Ordering::Relaxed);
                        self.walk_value(r, params, op)
                    };
                    let whole_block = || self.walk_block(r, params, &hv, &mut sealed.borrow_mut());
                    bulk.connect_sparse(&SparseCtx { l: &l, params, height, hash: Hash256(hv[..32].try_into().unwrap()), txs: &txs, value: &value, whole: &whole_block })?;
                    for (family, tables) in &journals {
                        crate::journal::write(&l, c, *family, tables, height, 0)?;
                    }
                    l.put(STATE, &key, &height.to_be_bytes())?;
                    // The live set follows the rows this block added and took away.
                    let table = bulk.live_table();
                    l.each_since(0, |t, k, was| {
                        if t == table && k.len() >= 38 {
                            let f = fp(&k[2..34], be_u32(k, 34));
                            if was {
                                if let Some(x) = live.get_mut(&f) {
                                    *x -= 1;
                                    if *x == 0 {
                                        live.remove(&f);
                                    }
                                }
                            } else {
                                *live.entry(f).or_insert(0) += 1;
                            }
                        }
                    });
                    n += 1;
                }
                Ok(n)
            })?;
            h += n;
            batches += 1;
            self.ixbulk.store_misses.fetch_add(over.take_misses(), Ordering::Relaxed);
            self.set_progress(c, |p| {
                p.pass.at = (h - first) as u64;
                p.pass.note = format!("{} coins carry rows · {} blocks written, {} MB of rows in memory", live.len(), stored - from, over.bytes() >> 20);
            });
            note(format!("index init · {name}: block {} of {to} ({} coins carry rows, {} MB of rows in memory)", h - 1, live.len(), over.bytes() >> 20));
            if h > to || over.bytes() >= over_max || last_flush.elapsed() >= CHECKPOINT {
                flush(&over, &mut stored, h, note)?;
                last_flush = Instant::now();
                if !filled && over.tracking_full() {
                    filled = true;
                    let line = format!(
                        "index init · {name}: from block {h} the key filters are full ({} MB, a quarter of ARCADE_INIT_INDEX_MB, {budget_mb}): their false hits, a store read each, grow from here",
                        over.tracking_bytes() >> 20
                    );
                    eprintln!("{} {line}", params.name);
                    let _ = self.init_add_timing(c, &line);
                }
            }
            if live.len() as u64 > live_max && h <= to {
                // The set no longer fits its memory: the walk takes over from here (it needs none).
                flush(&over, &mut stored, h, note)?;
                self.ixbulk.gave_up.lock().unwrap().insert((c, name.to_string()));
                let line = format!("index init · {name}: stopped at block {} of {to}: {} coins carry rows, more than ARCADE_INIT_INDEX_MB ({budget_mb}) holds; the walk goes on from there", h - 1, live.len());
                eprintln!("{} {line}", params.name);
                let _ = self.init_add_timing(c, &line);
                let _ = std::fs::remove_dir_all(&dir);
                drop(direct);
                if !self.ord_direct_finish(params, name, stop, note)? {
                    return Ok(Ran::Stopped);
                }
                return Ok(Ran::Done { blocks: (h - from) as u64 });
            }
            let sa = self.ixbulk.stop_after_writes.load(Ordering::Relaxed);
            if sa > 0 && batches >= sa && h <= to {
                if !self.ixbulk.crash_on_stop.load(Ordering::Relaxed) {
                    flush(&over, &mut stored, h, note)?;
                }
                return Ok(Ran::Stopped);
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        drop(direct);
        self.set_progress(c, |p| {
            p.pass.at = p.pass.of;
            p.pass.state = 2;
        });
        if !self.ord_direct_finish(params, name, stop, note)? {
            return Ok(Ran::Stopped);
        }
        let (ran1, values1) = self.index_init_counts();
        let secs = t0.elapsed().as_secs_f64();
        let line = format!(
            "index init · {name} pass: blocks {from}..={to} ({span}) in {secs:.1}s ({:.0} blocks/s), {} transactions through the index ({matter_txs} that matter, {} read from their blocks again), {} spent values looked up, {} coins carry rows; {flushed_rows} rows written in {flushes} sorted write{} ({flush_secs:.1}s); {} store reads found nothing (key filters: {} MB)",
            span as f64 / secs.max(0.001), ran1 - ran0, self.index_init_reread_count() - reread0, values1 - values0, live.len(), if flushes == 1 { "" } else { "s" },
            self.index_init_store_misses() - misses0, over.tracking_bytes() >> 20
        );
        eprintln!("{} {line}", params.name);
        let _ = self.init_add_timing(c, &line);
        Ok(Ran::Done { blocks: span })
    }
}

/// This machine's memory in MB (4 GB when it can't be read).
fn mem_total_mb() -> u64 {
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|t| t.lines().find(|l| l.starts_with("MemTotal:")).and_then(|l| l.split_whitespace().nth(1).and_then(|v| v.parse::<u64>().ok())))
        .map(|kb| kb / 1024)
        .unwrap_or(4096)
}
