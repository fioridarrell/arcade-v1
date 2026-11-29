//! Index files written during the install (docs/INDEXFILES.md, "Written during the install").
//!
//! A new build of the Addresses index from the stored blocks (crate::ixinit, the join) and a
//! bulk build of the ord index (crate::ixbulk) used to write every settled row into the big
//! tables, from which a conversion (crate::ixconv) made the index files afterwards. Here the
//! settled rows go straight into the files, in each kind's key order, cut by the chain's
//! layout exactly as the conversion cuts them: a file written here is byte for byte the file a
//! conversion of the same rows writes (tested). The tables get only the rows above the files:
//! heights above `F`, the end of the last whole range `UNDO_DEPTH` below the tip, and (ord
//! records) the few whose current value differs from the file's (burned or lost after their
//! range ended). The kinds are flagged trimmed, so every reader asks the files for the rest.
//!
//! - **Addresses** (`H`, `P`, `T`): the join already has every row in hand with its height and
//!   position; rows at or below `F` go to run files of their own, sorted by the file's key, and
//!   are merged into the files when the join is done. The tx index *table* stays whole (blocks
//!   being connected find every input's transaction through it), so `T` is not flagged trimmed.
//! - **Ord** (`I`, `N`, `R`, `L`): each write of the pass hands the rows of `ord.v1.insc`,
//!   `ids`, `num` and `block` to sorted run files ([`OrdRuns`]) instead of the store. The index's
//!   own code still reads them while the pass runs (is this id indexed, a record to mark burned):
//!   through [`crate::undo::Below`], a filter and a sparse index per run. When the pass ends the
//!   runs are merged, newest value first, into the files and the few table rows.
//!
//! After that the walk and the blocks being connected read a settled row through the files
//! ([`FilesBelow`]): the ord index marks a burn on a record only its file holds, and the marked
//! record lands in the table, which answers first.

use crate::coreimport::Sorted;
use crate::db::{decode_tip, ChainDb, Rd, UNDO_DEPTH};
use crate::ixbulk::PhaseProgress;
use crate::ixconv::{range_end, Layout, Options};
use crate::ixfile::{self, Kind, Meta, Reader, Writer};
use crate::ixord::{self, BLOCK, IDS, INSC, NUM};
use crate::ixset::{generation_name, list, mark_checked, marker, marker_name, remove_with_mark, trimmed_name, KindSet};
use crate::schema::*;
use crate::undo::{Below, Overlay};
use arcade_chain::params::ChainParams;
use arcade_store::key::{be_u32, be_u64};
use arcade_store::{Result, StoreError, WriteTxn};
use std::cell::{Cell, RefCell};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

fn err(s: impl Into<String>) -> StoreError {
    StoreError::Other(format!("index files (direct): {}", s.into()))
}

fn io(e: std::io::Error) -> StoreError {
    err(e.to_string())
}

/// How a chain's files are cut and packed.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Cut {
    pub layout: Layout,
    pub level: i32,
    pub threads: usize,
}

/// Rows between looks at the stop flag and progress updates.
const CHECK_EVERY: u64 = if cfg!(test) { 64 } else { 1 << 16 };
/// Table rows per write while the rows above the files go to the tables.
const WRITE_ROWS: usize = if cfg!(test) { 50 } else { 200_000 };

impl ChainDb {
    /// Write index files during new address and ord builds (`Some`: with these options; the
    /// layout is the chain's own outside the tests) instead of the settled table rows.
    pub fn set_index_files_direct(&self, o: Option<Options>) {
        *self.ixbulk.direct.lock().unwrap() = o;
    }

    pub fn index_files_direct(&self) -> bool {
        self.ixbulk.direct.lock().unwrap().is_some()
    }

    pub(crate) fn direct_cut(&self, params: &ChainParams) -> Option<Cut> {
        let o = (*self.ixbulk.direct.lock().unwrap())?;
        // Files cut another way would not equal other arcades': only the tests use small layouts.
        let layout = if cfg!(any(test, feature = "testing")) { o.layout } else { Layout::for_chain(params) };
        Some(Cut { layout, level: o.level, threads: o.threads })
    }

    /// The direct write's progress on a chain: ("addresses" | "ord", progress in rows), while
    /// one waits or runs.
    pub fn index_direct_progress(&self, c: u16) -> Vec<(&'static str, PhaseProgress)> {
        let m = self.ixbulk.direct_progress.lock().unwrap();
        ["addresses", "ord"].into_iter().filter_map(|w| m.get(&(c, w)).map(|p| (w, p.clone()))).collect()
    }

    pub(crate) fn set_direct_progress(&self, c: u16, what: &'static str, p: Option<PhaseProgress>) {
        let mut m = self.ixbulk.direct_progress.lock().unwrap();
        match p {
            Some(p) => m.insert((c, what), p),
            None => m.remove(&(c, what)),
        };
    }

    /// The height the files of a build that has read up to `built` reach: the end of the last
    /// whole range `depth` below the tip, the height the coins are complete at, and `built`
    /// (the conversion's rule, crate::ixconv).
    fn direct_upto(&self, c: u16, cut: &Cut, built: u32) -> Result<Option<u32>> {
        let (tip, coins_at) = self.store(c).read(|r| Ok((r.get(STATE, &k_state(c, "tip"))?.map(|v| decode_tip(&v)), r.get(STATE, &k_state(c, "coins_at"))?.map(|v| decode_tip(&v)))))?;
        let Some(tip) = tip else { return Ok(None) };
        let base = coins_at.map(|t| t.height.min(tip.height)).unwrap_or(tip.height);
        Ok(cut.layout.sealed(base.min(built.saturating_add(cut.layout.depth))))
    }
}

// ---------------- a kind's files, written from sorted rows ----------------

/// One kind's files for heights `0..=upto`: an era file where a whole era fits, ranges above.
pub(crate) struct Files {
    kind: Kind,
    writers: Vec<Writer>,
}

impl Files {
    /// Start the kind's files from scratch (no reader uses any: the kind has no marker).
    pub(crate) fn create(db: &ChainDb, c: u16, kind: Kind, cut: &Cut, upto: u32) -> Result<Files> {
        let dir = db.index_dir(c);
        std::fs::create_dir_all(&dir).map_err(io)?;
        crate::ixconv::clear_unfinished(&dir, kind);
        for (_, _, path) in list(&dir, kind)? {
            remove_with_mark(&path).map_err(io)?;
        }
        let mut writers = Vec::new();
        for (first, last) in cut.layout.units(0, upto) {
            let last_hash = db.hash_at(c, last)?.ok_or_else(|| err(format!("no block at height {last}")))?.0;
            writers.push(Writer::create(&dir, Meta { kind, chain: c, first, last, last_hash, range: cut.layout.range, era_ranges: cut.layout.era_ranges }, cut.level, cut.threads)?);
        }
        Ok(Files { kind, writers })
    }

    /// Add a row. Each file's rows must come in key order (rows of several files may interleave).
    pub(crate) fn push(&mut self, row: &[u8]) -> Result<()> {
        let h = self.kind.height_of(row);
        let i = self.writers.partition_point(|w| w.meta().last < h);
        self.writers.get_mut(i).ok_or_else(|| err("a row above the files"))?.push(row)
    }

    /// Finish every file and read each back whole (its `.ok` mark). Returns (rows, bytes).
    pub(crate) fn finish(self) -> Result<(u64, u64)> {
        let (mut rows, mut bytes) = (0u64, 0u64);
        for w in self.writers {
            let info = w.finish()?;
            let r = Reader::open(&info.path)?;
            r.verify()?;
            mark_checked(&info.path, &r.id);
            rows += info.rows;
            bytes += info.bytes;
        }
        Ok((rows, bytes))
    }
}

/// In the caller's write: the readers take heights up to `upto` of these kinds from the files
/// (`true`: and never expect the table to hold them), unless the chain changed there.
pub(crate) fn put_markers(w: &WriteTxn, c: u16, kinds: &[(Kind, bool)], upto: u32, depth: u32) -> Result<()> {
    let tip = w.get(STATE, &k_state(c, "tip"))?.map(|v| decode_tip(&v));
    if tip.is_none_or(|t| (t.height as u64) < upto as u64 + depth as u64) || w.get(HEIGHT, &k_height(c, upto))?.is_none() {
        return Err(err(format!("height {upto} is not settled any more; nothing was switched")));
    }
    for (kind, trimmed) in kinds {
        let old = marker(w, c, *kind)?.filter(|m| m.len() >= 8).map(|m| be_u32(&m, 4)).unwrap_or(0);
        let last = w.get(STATE, &k_state(c, &generation_name(*kind)))?.filter(|v| v.len() >= 4).map(|v| be_u32(&v, 0)).unwrap_or(0);
        let gen = old.max(last).wrapping_add(1);
        w.put(STATE, &k_state(c, &generation_name(*kind)), &gen.to_be_bytes())?;
        w.put(STATE, &k_state(c, &marker_name(*kind)), &[upto.to_be_bytes(), gen.to_be_bytes()].concat())?;
        if *trimmed {
            w.put(STATE, &k_state(c, &trimmed_name(*kind)), b"direct")?;
        }
    }
    Ok(())
}

// ---------------- addresses: H, P and T from the join ----------------

/// What the join writes to files: history and spends up to `upto`, and the tx index too.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AddrDirect {
    pub cut: Cut,
    pub upto: u32,
    pub txs: bool,
}

impl ChainDb {
    /// Whether a join over heights `1..=built` writes its settled rows to files: direct files
    /// are on, the chain has no history or spends files and no rows in their tables (a new
    /// build), and a whole range is settled.
    pub(crate) fn addr_direct_plan(&self, params: &ChainParams, built: u32) -> Result<Option<AddrDirect>> {
        let c = params.chain_no;
        let Some(cut) = self.direct_cut(params) else { return Ok(None) };
        let fresh = self.store(c).read(|r| {
            Ok(marker(r, c, Kind::Hist)?.is_none() && marker(r, c, Kind::Spends)?.is_none() && r.first(SCRIPT_HIST, &k_chain(c))?.is_none() && r.first(SPENDS, &k_chain(c))?.is_none())
        })?;
        if !fresh {
            return Ok(None);
        }
        let Some(upto) = self.direct_upto(c, &cut, built)? else { return Ok(None) };
        let txs = self.index_files_upto(c, Kind::Txs)?.is_none();
        Ok(Some(AddrDirect { cut, upto, txs }))
    }

    /// The join's file rows, each sorted by its file key, into the files. `h`: script id,
    /// height, position -> received, spent (one record per output or input: summed). `p`:
    /// created height, position, vout -> spender height, position, vin. `t`: whole T rows.
    /// False when stopped (nothing is switched on either way: the caller sets the markers).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn addr_direct_write(&self, params: &ChainParams, d: &AddrDirect, mut h: Sorted, mut p: Sorted, t: Option<Sorted>, total: u64, stop: &AtomicBool, note: &mut dyn FnMut(String)) -> Result<bool> {
        let c = params.chain_no;
        let t0 = std::time::Instant::now();
        let mut done = 0u64;
        let tick = |done: &mut u64, note: &mut dyn FnMut(String)| -> bool {
            *done += 1;
            if done.is_multiple_of(CHECK_EVERY) {
                self.set_direct_progress(c, "addresses", Some(PhaseProgress { state: 1, at: (*done).min(total), of: total.max(*done), unit: "rows", note: String::new() }));
                note(format!("building addresses: step 1 of 4, writing the index files of heights 0..={} ({done} of {total} rows)", d.upto));
                return !stop.load(Ordering::Relaxed);
            }
            true
        };
        self.set_direct_progress(c, "addresses", Some(PhaseProgress { state: 1, at: 0, of: total.max(1), unit: "rows", note: String::new() }));
        let mut sizes = Vec::new();
        // The tx index: the join's rows of heights 1..=upto, and block 0's as the table has them.
        if let Some(mut t) = t {
            let mut extra: Vec<[u8; 16]> = self.store(c).read(|r| {
                let mut out = Vec::new();
                let Some(hv) = r.get(HEIGHT, &k_height(c, 0))? else { return Ok(out) };
                let b = be_u32(&hv, 32);
                for (k, raw) in r.scan_prefix(BLOCK_TX, &k_block(c, b))? {
                    let pos = be_u32(&k, k.len() - 4);
                    let txid = crate::db::row_txid(&raw, params)?;
                    if r.scan_prefix(TXS, &k_txs(c, &txid.t12()))?.iter().any(|(_, bp)| bp.len() >= 8 && be_u32(bp, 0) == b && be_u32(bp, 4) == pos) {
                        out.push(ixfile::tx_row(txid.0[..8].try_into().unwrap(), 0, pos));
                    }
                }
                out.sort_unstable();
                Ok(out)
            })?;
            extra.reverse();
            let mut f = Files::create(self, c, Kind::Txs, &d.cut, d.upto)?;
            let mut last: Option<Vec<u8>> = None;
            let mut put = |f: &mut Files, row: &[u8]| -> Result<()> {
                if last.as_deref() != Some(row) {
                    f.push(row)?;
                    last = Some(row.to_vec());
                }
                Ok(())
            };
            while let Some((k, _)) = t.next_kv()? {
                while extra.last().is_some_and(|e| e[..] < k[..]) {
                    put(&mut f, &extra.pop().unwrap())?;
                }
                put(&mut f, &k)?;
                if !tick(&mut done, note) {
                    return Ok(false);
                }
            }
            while let Some(e) = extra.pop() {
                put(&mut f, &e)?;
            }
            sizes.push(('T', f.finish()?));
        }
        // Spends: one row per coin (a key twice: the last, as the table keeps it).
        let mut f = Files::create(self, c, Kind::Spends, &d.cut, d.upto)?;
        let mut cur: Option<(Vec<u8>, Vec<u8>)> = None;
        loop {
            let next = p.next_kv()?;
            if let Some((k, v)) = &cur {
                if next.as_ref().is_none_or(|n| n.0 != *k) {
                    f.push(&ixfile::spend_row(be_u32(k, 0), be_u32(k, 4), be_u32(k, 8), be_u32(v, 0), be_u32(v, 4), be_u32(v, 8)))?;
                }
            }
            let Some(n) = next else { break };
            cur = Some(n);
            if !tick(&mut done, note) {
                return Ok(false);
            }
        }
        sizes.push(('P', f.finish()?));
        // History: one row per (address, transaction), its outputs and inputs summed.
        let mut f = Files::create(self, c, Kind::Hist, &d.cut, d.upto)?;
        let mut cur: Option<(Vec<u8>, u64, u64)> = None;
        loop {
            let next = h.next_kv()?;
            let n = next.as_ref().map(|(k, v)| (k, be_u64(v, 0), be_u64(v, 8)));
            match (&mut cur, n) {
                (Some((k, r, s)), Some((nk, nr, ns))) if *k == *nk => {
                    *r += nr;
                    *s += ns;
                }
                (c2, n) => {
                    if let Some((k, r, s)) = c2.take() {
                        f.push(&ixfile::hist_row(k[..21].try_into().unwrap(), be_u32(&k, 21), be_u32(&k, 25), r, s))?;
                    }
                    *c2 = n.map(|(k, r, s)| (k.clone(), r, s));
                }
            }
            if next.is_none() {
                break;
            }
            if !tick(&mut done, note) {
                return Ok(false);
            }
        }
        sizes.push(('H', f.finish()?));
        let text: Vec<String> = sizes.iter().map(|(k, (rows, bytes))| format!("{k} {rows} rows in {bytes} bytes")).collect();
        let line = format!("index files written by the address build (heights 0..={}): {} ({:.1}s, read back and checked)", d.upto, text.join(", "), t0.elapsed().as_secs_f64());
        eprintln!("{} {line}", params.name);
        let _ = self.init_add_timing(c, &line);
        self.set_direct_progress(c, "addresses", Some(PhaseProgress { state: 2, at: total.max(1), of: total.max(1), unit: "rows", note: String::new() }));
        Ok(true)
    }

    /// In the write that records the join's run files: its files answer from here on.
    pub(crate) fn addr_direct_markers(w: &WriteTxn, c: u16, d: &AddrDirect) -> Result<()> {
        let mut kinds = vec![(Kind::Hist, true), (Kind::Spends, true)];
        if d.txs {
            // The table keeps every row (blocks being connected look inputs up there).
            kinds.push((Kind::Txs, false));
        }
        put_markers(w, c, &kinds, d.upto, d.cut.layout.depth.max(UNDO_DEPTH))
    }
}

// ---------------- ord: runs while the pass runs ----------------

/// Run families: records (by id), numbers (number -> id, birth height), block lines (by height).
const FAMS: [(u8, &str); 3] = [(b'R', INSC), (b'N', NUM), (b'L', BLOCK)];
/// A run's sparse index holds every this-many-th key.
const SPARSE: u64 = 64;

/// A row for a table: the table, the key, the value.
type TableRow = (&'static str, Vec<u8>, Vec<u8>);

/// STATE: the run files of a direct ord build that has not written its files yet. While set,
/// the settled rows of `ord.v1.insc`, `ids`, `num` and `block` are in those runs only: the walk
/// waits for [`ChainDb::ord_direct_finish`].
pub fn direct_state_name(index: &str) -> String {
    format!("ixd:{index}")
}

/// The first line of a build's record (the run files' names follow, one a line).
const STATE_HEAD: &str = "ixd1";

struct Bloom(Vec<u64>);

fn hash2(key: &[u8]) -> (u64, u64) {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for b in key {
        h = (h ^ *b as u64).wrapping_mul(0x0000_0100_0000_01b3);
    }
    let mix = |mut z: u64| {
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };
    (mix(h), mix(h ^ 0x9E37_79B9_7F4A_7C15) | 1)
}

impl Bloom {
    fn new(rows: u64) -> Bloom {
        Bloom(vec![0u64; ((rows * 12).div_ceil(64) as usize).max(1)])
    }
    fn bits(&self, key: &[u8]) -> impl Iterator<Item = u64> {
        let (a, b) = hash2(key);
        let n = self.0.len() as u64 * 64;
        (0..6u64).map(move |i| a.wrapping_add(b.wrapping_mul(i)) % n)
    }
    fn add(&mut self, key: &[u8]) {
        for i in self.bits(key).collect::<Vec<_>>() {
            self.0[(i / 64) as usize] |= 1 << (i % 64);
        }
    }
    fn has(&self, key: &[u8]) -> bool {
        self.bits(key).all(|i| self.0[(i / 64) as usize] & (1 << (i % 64)) != 0)
    }
}

/// One sorted run: records as crate::coreimport::Sorted reads them (u32 length | u16 key
/// length | key | value), with every 64th key and a filter of all keys in memory.
struct Run {
    path: PathBuf,
    sparse: Vec<(Vec<u8>, u64)>,
    end: u64,
    bloom: Bloom,
    rows: u64,
}

/// Writes a run from records in key order.
struct RunWriter {
    path: PathBuf,
    f: BufWriter<std::fs::File>,
    sparse: Vec<(Vec<u8>, u64)>,
    at: u64,
    bloom: Bloom,
    rows: u64,
}

impl RunWriter {
    /// `rows`: how many records will come at most (the filter's size).
    fn create(path: &Path, rows: u64) -> Result<RunWriter> {
        Ok(RunWriter { path: path.to_path_buf(), f: BufWriter::with_capacity(1 << 20, std::fs::File::create(path).map_err(io)?), sparse: Vec::new(), at: 0, bloom: Bloom::new(rows), rows: 0 })
    }

    fn push(&mut self, k: &[u8], v: &[u8]) -> Result<()> {
        if self.rows.is_multiple_of(SPARSE) {
            self.sparse.push((k.to_vec(), self.at));
        }
        self.bloom.add(k);
        self.f.write_all(&((2 + k.len() + v.len()) as u32).to_be_bytes()).map_err(io)?;
        self.f.write_all(&(k.len() as u16).to_be_bytes()).map_err(io)?;
        self.f.write_all(k).map_err(io)?;
        self.f.write_all(v).map_err(io)?;
        self.at += 6 + (k.len() + v.len()) as u64;
        self.rows += 1;
        Ok(())
    }

    fn finish(self) -> Result<Run> {
        let file = self.f.into_inner().map_err(|e| io(e.into_error()))?;
        // On disk before the write that records it.
        file.sync_all().map_err(io)?;
        Ok(Run { path: self.path, sparse: self.sparse, end: self.at, bloom: self.bloom, rows: self.rows })
    }
}

impl Run {
    fn write(path: &Path, rows: &[(Vec<u8>, Vec<u8>)]) -> Result<Run> {
        let mut w = RunWriter::create(path, rows.len() as u64)?;
        for (k, v) in rows {
            w.push(k, v)?;
        }
        w.finish()
    }

    /// A run written before a restart: its keys read again.
    fn open(path: &Path) -> Result<Run> {
        let end = std::fs::metadata(path).map_err(io)?.len();
        let mut f = BufReader::with_capacity(1 << 20, std::fs::File::open(path).map_err(io)?);
        let mut keys: Vec<(Vec<u8>, u64)> = Vec::new();
        let (mut at, mut n) = (0u64, 0u64);
        let mut all: Vec<Vec<u8>> = Vec::new();
        while at < end {
            let mut head = [0u8; 6];
            f.read_exact(&mut head).map_err(io)?;
            let (len, kl) = (u32::from_be_bytes(head[..4].try_into().unwrap()) as usize, u16::from_be_bytes([head[4], head[5]]) as usize);
            if len < 2 + kl {
                return Err(err(format!("{}: not a run file", path.display())));
            }
            let mut rest = vec![0u8; len - 2];
            f.read_exact(&mut rest).map_err(io)?;
            rest.truncate(kl);
            if n.is_multiple_of(SPARSE) {
                keys.push((rest.clone(), at));
            }
            all.push(rest);
            at += 4 + len as u64;
            n += 1;
        }
        let mut bloom = Bloom::new(n);
        for k in &all {
            bloom.add(k);
        }
        Ok(Run { path: path.to_path_buf(), sparse: keys, end, bloom, rows: n })
    }

    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        if !self.bloom.has(key) {
            return Ok(None);
        }
        let i = self.sparse.partition_point(|(k, _)| k.as_slice() <= key);
        if i == 0 {
            return Ok(None);
        }
        let (from, to) = (self.sparse[i - 1].1, self.sparse.get(i).map(|s| s.1).unwrap_or(self.end));
        let mut buf = vec![0u8; (to - from) as usize];
        // Opened per hit (rare: the filter turns most keys away), so many runs hold no handles.
        let mut f = std::fs::File::open(&self.path).map_err(io)?;
        f.seek(SeekFrom::Start(from)).map_err(io)?;
        f.read_exact(&mut buf).map_err(io)?;
        let mut at = 0usize;
        while at + 6 <= buf.len() {
            let (len, kl) = (u32::from_be_bytes(buf[at..at + 4].try_into().unwrap()) as usize, u16::from_be_bytes([buf[at + 4], buf[at + 5]]) as usize);
            let k = &buf[at + 6..at + 6 + kl];
            if k == key {
                return Ok(Some(buf[at + 6 + kl..at + 4 + len].to_vec()));
            }
            if k > key {
                break;
            }
            at += 4 + len;
        }
        Ok(None)
    }
}

/// A direct ord build's run files, and the rows in them as the index's own code reads them.
pub(crate) struct OrdRuns {
    c: u16,
    dir: PathBuf,
    fams: RefCell<[Vec<Run>; 3]>,
    seq: Cell<u32>,
    /// Runs merged into one by the last cut: deleted once the write that dropped them is done
    /// (the next cut), or when the folder is next opened.
    merged: RefCell<Vec<PathBuf>>,
    /// Rows found in the runs since the last cut, by family and key: the same few are asked
    /// for again and again (a collection's parent by every child, a first inscription by every
    /// reinscription), and each find is a read of a run file.
    found: RefCell<Found>,
}

/// (family, key) -> value.
type Found = std::collections::HashMap<(u8, Vec<u8>), Vec<u8>>;

/// Found rows remembered at most (then forgotten, all at once).
const FOUND_MAX: usize = 200_000;

/// A family with this many runs has them merged into one (the final merge, and a lookup of a
/// key the filters let through, open every run).
const MAX_RUNS: usize = if cfg!(any(test, feature = "testing")) { 6 } else { 48 };

fn run_name(fam: u8, seq: u32) -> String {
    format!("{}-{seq:06}.run", fam as char)
}

impl OrdRuns {
    /// The runs `state` lists (None: a new build, nothing yet).
    fn open(dir: &Path, c: u16, state: Option<&[u8]>) -> Result<OrdRuns> {
        std::fs::create_dir_all(dir).map_err(io)?;
        let mut fams: [Vec<Run>; 3] = Default::default();
        let mut seq = 0u32;
        for line in String::from_utf8_lossy(state.unwrap_or_default()).lines().filter(|l| *l != STATE_HEAD) {
            let Some(fi) = FAMS.iter().position(|(t, _)| line.as_bytes().first() == Some(t)) else { return Err(err("an unreadable record of a direct build's run files")) };
            let n: u32 = line.get(2..8).and_then(|s| s.parse().ok()).ok_or_else(|| err("an unreadable record of a direct build's run files"))?;
            seq = seq.max(n + 1);
            fams[fi].push(Run::open(&dir.join(line))?);
        }
        // A new build starts with an empty folder. One going on leaves what it does not know
        // alone (a run written but never recorded is overwritten by the next of its name, and
        // everything goes when the files are written).
        if state.is_none() {
            for e in std::fs::read_dir(dir).map_err(io)?.flatten() {
                let _ = std::fs::remove_file(e.path());
            }
        }
        Ok(OrdRuns { c, dir: dir.to_path_buf(), fams: RefCell::new(fams), seq: Cell::new(seq), merged: RefCell::new(Vec::new()), found: RefCell::new(Default::default()) })
    }

    fn state(&self) -> Vec<u8> {
        let mut s = format!("{STATE_HEAD}\n");
        for f in self.fams.borrow().iter() {
            for r in f {
                s.push_str(&r.path.file_name().unwrap().to_string_lossy());
                s.push('\n');
            }
        }
        s.into_bytes()
    }

    fn rows(&self) -> u64 {
        self.fams.borrow().iter().flatten().map(|r| r.rows).sum()
    }

    fn paths(&self, fam: usize) -> Vec<PathBuf> {
        self.fams.borrow()[fam].iter().map(|r| r.path.clone()).collect()
    }

    fn lookup(&self, fam: usize, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let fams = self.fams.borrow();
        if fams[fam].is_empty() {
            return Ok(None);
        }
        let ck = (fam as u8, key.to_vec());
        if let Some(v) = self.found.borrow().get(&ck) {
            return Ok(Some(v.clone()));
        }
        for r in fams[fam].iter().rev() {
            if let Some(v) = r.get(key)? {
                let mut found = self.found.borrow_mut();
                if found.len() >= FOUND_MAX {
                    found.clear();
                }
                found.insert(ck, v.clone());
                return Ok(Some(v));
            }
        }
        Ok(None)
    }

    /// Take the four tables' rows out of `over` into new runs (on disk when this returns), and
    /// return the record to store in the same write as the overlay's other rows.
    pub(crate) fn cut(&self, over: &Overlay) -> Result<Vec<u8>> {
        // A row found before may get a newer value in the runs written now.
        self.found.borrow_mut().clear();
        let c2 = self.c.to_be_bytes();
        let strip = |k: &[u8], n: usize| -> Result<Vec<u8>> { k.strip_prefix(&c2[..]).filter(|k| k.len() == n).map(|k| k.to_vec()).ok_or_else(|| err("an ord row of another shape")) };
        let gone = || err("the ord index deleted a settled row while it was built");
        let insc = over.take_table(INSC);
        // Every id has its record in the same write (Shared storage keeps some records
        // elsewhere: such a chain is not built this way).
        for (k, v) in over.take_table(IDS) {
            let v = v.ok_or_else(gone)?;
            let rec = match insc.get(&k) {
                Some(r) => r.clone(),
                None => self.lookup(0, &strip(&k, 36)?)?,
            };
            let n = rec.as_deref().and_then(ixord::rec_info).map(|i| (i.number as u64).to_be_bytes());
            if n.map(|n| n.to_vec()) != Some(v) {
                return Err(err(format!("inscription {} has a number but no record with it", hex::encode(&k[2..]))));
            }
        }
        let mut nums = Vec::new();
        for (k, v) in over.take_table(NUM) {
            let mut v = v.ok_or_else(gone)?;
            let mut ik = c2.to_vec();
            ik.extend_from_slice(&v);
            let rec = match insc.get(&ik) {
                Some(r) => r.clone(),
                None => self.lookup(0, &v)?,
            };
            let h = rec.as_deref().and_then(ixord::rec_info).ok_or_else(|| err(format!("inscription number {} has no record", be_u64(&k, 2))))?.height;
            v.extend_from_slice(&h.to_be_bytes());
            nums.push((strip(&k, 8)?, v));
        }
        let mut recs = Vec::new();
        for (k, v) in insc {
            recs.push((strip(&k, 36)?, v.ok_or_else(gone)?));
        }
        let mut lines = Vec::new();
        for (k, v) in over.take_table(BLOCK) {
            lines.push((strip(&k, 4)?, v.ok_or_else(gone)?));
        }
        // The write that dropped the runs merged last time is done: they go.
        for p in self.merged.borrow_mut().drain(..) {
            let _ = std::fs::remove_file(p);
        }
        let seq = self.seq.get();
        self.seq.set(seq + 2);
        for (fi, rows) in [recs, nums, lines].into_iter().enumerate() {
            if rows.is_empty() {
                continue;
            }
            let run = Run::write(&self.dir.join(run_name(FAMS[fi].0, seq)), &rows)?;
            let mut fams = self.fams.borrow_mut();
            fams[fi].push(run);
            if fams[fi].len() >= MAX_RUNS {
                // One run of them all, each key's newest value (Sorted hands equal keys over
                // oldest run first).
                let mut w = RunWriter::create(&self.dir.join(run_name(FAMS[fi].0, seq + 1)), fams[fi].iter().map(|r| r.rows).sum())?;
                let mut s = Sorted::keeping(fams[fi].iter().map(|r| r.path.clone()).collect())?;
                let mut cur: Option<(Vec<u8>, Vec<u8>)> = None;
                loop {
                    let next = s.next_kv()?;
                    if let Some((k, v)) = cur.take().filter(|(k, _)| next.as_ref().is_none_or(|n| n.0 != *k)) {
                        w.push(&k, &v)?;
                    }
                    let Some(n) = next else { break };
                    cur = Some(n);
                }
                let one = w.finish()?;
                self.merged.borrow_mut().extend(fams[fi].drain(..).map(|r| r.path));
                fams[fi].push(one);
            }
        }
        ixfile::sync_dir(&self.dir);
        Ok(self.state())
    }
}

impl Below for OrdRuns {
    fn get(&self, table: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        if !table.starts_with("ord.v1.") || key.len() < 2 || key[..2] != self.c.to_be_bytes() {
            return Ok(None);
        }
        let k = &key[2..];
        match table {
            INSC => self.lookup(0, k),
            IDS => Ok(self.lookup(0, k)?.as_deref().and_then(ixord::rec_info).map(|i| (i.number as u64).to_be_bytes().to_vec())),
            NUM => Ok(self.lookup(1, k)?.map(|mut v| {
                v.truncate(36);
                v
            })),
            BLOCK => self.lookup(2, k),
            _ => Ok(None),
        }
    }
}

/// The four ord tables' settled rows read from a chain's index files, where the tables were
/// trimmed of them: what the ord index reads while it connects blocks (a table row answers first).
pub struct FilesBelow {
    c: u16,
    sets: [Option<Arc<KindSet>>; 4],
}

impl Below for FilesBelow {
    fn get(&self, table: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        if !table.starts_with("ord.v1.") || key.len() < 2 || key[..2] != self.c.to_be_bytes() {
            return Ok(None);
        }
        let k = &key[2..];
        match (table, &self.sets) {
            (IDS, [Some(s), ..]) if k.len() == 36 => s.ord_id(k),
            (NUM, [_, Some(s), ..]) if k.len() == 8 => s.ord_num(be_u64(k, 0)),
            (INSC, [_, _, Some(s), _]) if k.len() == 36 => s.ord_record(k),
            (BLOCK, [_, _, _, Some(s)]) if k.len() == 4 && be_u32(k, 0) <= s.upto => s.ord_line(be_u32(k, 0)),
            _ => Ok(None),
        }
    }
}

impl ChainDb {
    /// The files an indexer of chain `c` reads settled ord rows from (None: its tables hold
    /// every row).
    pub fn ord_below<R: Rd>(&self, r: &R, c: u16) -> Result<Option<FilesBelow>> {
        let mut sets: [Option<Arc<KindSet>>; 4] = Default::default();
        for (i, k) in [Kind::OrdIds, Kind::OrdNums, Kind::OrdRecs, Kind::OrdLines].into_iter().enumerate() {
            sets[i] = self.ix_trimmed(r, c, k)?;
        }
        Ok(sets.iter().any(|s| s.is_some()).then_some(FilesBelow { c, sets }))
    }

    /// Every record of chain `c`'s ord index, each once, as it is now: the table's rows, and
    /// the files' rows the table no longer holds. In no particular order.
    pub fn ord_each_record(&self, c: u16, mut f: impl FnMut(&[u8], &[u8]) -> Result<bool>) -> Result<()> {
        self.store(c).read(|r| {
            let pre = k_chain(c);
            let mut go = true;
            r.for_each_prefix(INSC, &pre, |k, v| {
                go = f(&k[2..], v)?;
                Ok(go)
            })?;
            if !go {
                return Ok(());
            }
            let Some(set) = self.ix_trimmed(r, c, Kind::OrdRecs)? else { return Ok(()) };
            for file in &set.files {
                let mut stop = false;
                file.for_each_row(|row| {
                    if stop {
                        return Ok(());
                    }
                    let mut k = pre.clone();
                    k.extend_from_slice(&row[..36]);
                    if r.get(INSC, &k)?.is_none() && !f(&row[..36], &row[44..])? {
                        stop = true;
                    }
                    Ok(())
                })?;
                if stop {
                    break;
                }
            }
            Ok(())
        })
    }

    pub(crate) fn ord_direct_dir(&self, c: u16) -> PathBuf {
        self.index_dir(c).join("direct-ord")
    }

    /// Whether a direct build's rows of index `name` are still in its run files.
    pub fn ord_direct_pending(&self, c: u16, name: &str) -> Result<bool> {
        if name != ixord::INDEXER {
            return Ok(false);
        }
        Ok(self.store(c).read(|r| r.get(STATE, &k_state(c, &direct_state_name(name))))?.is_some())
    }

    /// The runs of a direct build of index `name` whose pass starts (or goes on) now; None: the
    /// pass writes the tables. A new build is direct when direct files are on, the index is
    /// the ord index at its first block, its four tables are empty and it has no files.
    pub(crate) fn ord_direct_open(&self, params: &ChainParams, name: &str, fresh: bool) -> Result<Option<OrdRuns>> {
        let c = params.chain_no;
        if name != ixord::INDEXER {
            return Ok(None);
        }
        let state = self.store(c).read(|r| r.get(STATE, &k_state(c, &direct_state_name(name))))?;
        if state.is_none() {
            if !fresh || self.direct_cut(params).is_none() {
                return Ok(None);
            }
            let have = self.tables_in(c)?;
            let empty = self.store(c).read(|r| {
                for t in [INSC, IDS, NUM, BLOCK] {
                    if have.contains(t) && r.first(t, &k_chain(c))?.is_some() {
                        return Ok(false);
                    }
                }
                for k in Kind::ORD {
                    if marker(r, c, k)?.is_some() {
                        return Ok(false);
                    }
                }
                Ok(true)
            })?;
            if !empty {
                return Ok(None);
            }
        }
        OrdRuns::open(&self.ord_direct_dir(c), c, state.as_deref()).map(Some)
    }

    /// A direct ord build's runs into the index files and the tables: rows born at or below
    /// the files' height `F` into `I`, `N`, `R`, `L` files (a record as it was at the end of its
    /// range), the rows above it and the records marked since into the tables, then the markers
    /// with the trimmed flags and the build's record gone, in one write. With no range settled
    /// (or direct files turned off since) every row goes to the tables. Nothing to do when no
    /// direct build is pending. False when stopped (run again: it starts the files over).
    pub fn ord_direct_finish(&self, params: &ChainParams, name: &str, stop: &AtomicBool, note: &mut dyn FnMut(String)) -> Result<bool> {
        let c = params.chain_no;
        let skey = k_state(c, &direct_state_name(name));
        let Some(state) = self.store(c).read(|r| r.get(STATE, &skey))? else { return Ok(true) };
        let t0 = std::time::Instant::now();
        let runs = OrdRuns::open(&self.ord_direct_dir(c), c, Some(&state))?;
        let cut = self.direct_cut(params);
        let built = self.indexed_to(c, name)?;
        let no_files = self.store(c).read(|r| {
            for k in Kind::ORD {
                if marker(r, c, k)?.is_some() {
                    return Ok(true);
                }
            }
            Ok(false)
        })?;
        let upto = match (&cut, built) {
            (Some(cut), Some(b)) if !no_files => self.direct_upto(c, cut, b)?,
            _ => None,
        };
        let total = runs.rows();
        let progress = |at: u64, state: u8| self.set_direct_progress(c, "ord", Some(PhaseProgress { state, at: at.min(total), of: total.max(1), unit: "rows", note: String::new() }));
        progress(0, 1);
        note(format!("index init · {name}: writing the index files{} from {total} sorted rows", upto.map(|u| format!(" of heights 0..={u}")).unwrap_or_default()));
        let range = cut.map(|c| c.layout.range).unwrap_or(1);
        let in_files = |h: u32| upto.is_some_and(|u| h <= u);
        let files = |kind: Kind| -> Result<Option<Files>> {
            match (&cut, upto) {
                (Some(cut), Some(u)) => Files::create(self, c, kind, cut, u).map(Some),
                _ => Ok(None),
            }
        };
        // Rows for the tables, written in key order a batch at a time (puts: safe to repeat).
        let batch: RefCell<Vec<TableRow>> = RefCell::new(Vec::new());
        let table_rows = Cell::new(0u64);
        let to_table = |table: &'static str, key: &[u8], val: &[u8]| -> Result<()> {
            let mut k = c.to_be_bytes().to_vec();
            k.extend_from_slice(key);
            batch.borrow_mut().push((table, k, val.to_vec()));
            table_rows.set(table_rows.get() + 1);
            if batch.borrow().len() >= WRITE_ROWS {
                let rows = std::mem::take(&mut *batch.borrow_mut());
                self.wstore(c)?.write(|w| rows.iter().try_for_each(|(t, k, v)| w.put(t, k, v)))?;
            }
            Ok(())
        };
        let mut done = 0u64;
        let tick = |done: &mut u64| -> bool {
            *done += 1;
            if done.is_multiple_of(CHECK_EVERY) {
                progress(*done, 1);
                return !stop.load(Ordering::Relaxed);
            }
            true
        };
        let mut sizes = Vec::new();
        let mut written: Vec<Kind> = Vec::new();
        // L: block lines, by height.
        let mut f = files(Kind::OrdLines)?;
        let mut s = Sorted::keeping(runs.paths(2))?;
        while let Some((k, v)) = s.next_kv()? {
            let h = be_u32(&k, 0);
            match &mut f {
                Some(f) if in_files(h) => f.push(&ixfile::ord_line_row(h, v[..].try_into().map_err(|_| err("a block line of another size"))?))?,
                _ => to_table(BLOCK, &k, &v)?,
            }
            if !tick(&mut done) {
                return Ok(false);
            }
        }
        if let Some(f) = f {
            sizes.push(('L', f.finish()?));
            written.push(Kind::OrdLines);
        }
        // N: numbers, with the birth height the run kept beside the id.
        let mut f = files(Kind::OrdNums)?;
        let mut s = Sorted::keeping(runs.paths(1))?;
        while let Some((k, v)) = s.next_kv()? {
            let h = be_u32(&v, 36);
            match &mut f {
                Some(f) if in_files(h) => f.push(&ixfile::ord_num_row(be_u64(&k, 0), h, v[..36].try_into().unwrap()))?,
                _ => to_table(NUM, &k, &v[..36])?,
            }
            if !tick(&mut done) {
                return Ok(false);
            }
        }
        if let Some(f) = f {
            sizes.push(('N', f.finish()?));
            written.push(Kind::OrdNums);
        }
        // R and I: records by id, the newest run's value of each.
        let (mut fr, mut fi) = (files(Kind::OrdRecs)?, files(Kind::OrdIds)?);
        let mut s = Sorted::keeping(runs.paths(0))?;
        let mut cur: Option<(Vec<u8>, Vec<u8>)> = None;
        loop {
            let next = s.next_kv()?;
            if let Some((k, v)) = cur.take().filter(|(k, _)| next.as_ref().is_none_or(|n| n.0 != *k)) {
                let info = ixord::rec_info(&v).ok_or_else(|| ixord::bad_rec(&k))?;
                let number = (info.number as u64).to_be_bytes();
                match (&mut fr, &mut fi) {
                    (Some(fr), Some(fi)) if in_files(info.height) => {
                        if !info.complete {
                            return Err(err(format!("inscription {}'s record does not name all its pieces", hex::encode(&k))));
                        }
                        let rec = ixord::rec_at(&v, range_end(range, info.height)).ok_or_else(|| ixord::bad_rec(&k))?;
                        if rec.len() > ixfile::MAX_VALUE {
                            return Err(err(format!("inscription {}'s record is longer than an index file row may be", hex::encode(&k))));
                        }
                        let iid: &[u8; 36] = k[..].try_into().map_err(|_| ixord::bad_rec(&k))?;
                        fr.push(&ixfile::ord_rec_row(iid, info.height, &rec))?;
                        fi.push(&ixfile::ord_id_row(iid, info.height, info.number as u64))?;
                        // Marked since its range ended: the table holds it as it is now.
                        if rec[..] != v[..] {
                            to_table(INSC, &k, &v)?;
                        }
                    }
                    _ => {
                        to_table(INSC, &k, &v)?;
                        to_table(IDS, &k, &number)?;
                    }
                }
            }
            let Some(n) = next else { break };
            cur = Some(n);
            if !tick(&mut done) {
                return Ok(false);
            }
        }
        if let (Some(fr), Some(fi)) = (fr, fi) {
            sizes.push(('R', fr.finish()?));
            sizes.push(('I', fi.finish()?));
            written.extend([Kind::OrdRecs, Kind::OrdIds]);
        }
        // The last table rows, the markers and the end of the build's record, in one write.
        let rest = std::mem::take(&mut *batch.borrow_mut());
        let epoch = self.store(c).read(|r| ixord::ord_epoch(r, c))?;
        self.wstore(c)?.write(|w| {
            if w.get(STATE, &skey)?.as_deref() != Some(&state[..]) || ixord::ord_epoch(w, c)? != epoch || w.get(STATE, &k_state(c, &format!("ix:{name}")))?.map(|v| be_u32(&v, 0)) != built {
                return Err(err("the ord index changed while its files were written; nothing was switched"));
            }
            for (t, k, v) in &rest {
                w.put(t, k, v)?;
            }
            if let (Some(u), Some(cut)) = (upto, &cut) {
                let kinds: Vec<(Kind, bool)> = written.iter().map(|k| (*k, true)).collect();
                put_markers(w, c, &kinds, u, cut.layout.depth.max(UNDO_DEPTH))?;
            }
            w.del(STATE, &skey)?;
            Ok(())
        })?;
        self.wstore(c)?.sync()?;
        self.forget_ix(c);
        drop(runs);
        let _ = std::fs::remove_dir_all(self.ord_direct_dir(c));
        let text: Vec<String> = sizes.iter().map(|(k, (rows, bytes))| format!("{k} {rows} rows in {bytes} bytes")).collect();
        let line = match upto {
            Some(u) => format!("index files written by the {name} build (heights 0..={u}): {}; {} rows to the tables ({:.1}s, read back and checked)", text.join(", "), table_rows.get(), t0.elapsed().as_secs_f64()),
            None => format!("the {name} build's {} rows written to the tables (no range is settled yet, or direct files are off) in {:.1}s", table_rows.get(), t0.elapsed().as_secs_f64()),
        };
        eprintln!("{} {line}", params.name);
        let _ = self.init_add_timing(c, &line);
        self.set_direct_progress(c, "ord", None);
        Ok(true)
    }
}
