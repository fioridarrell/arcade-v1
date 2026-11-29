//! Index init, part 1 (docs/INDEXINIT.md §2): the address rows and the tx index of a stored
//! chain built from its blocks without a lookup per input.
//!
//! The address build from the stored blocks (addrbuild, "backfill") used to find every input's
//! spent coin by its txid (`locate`: the tx index, then the spent transaction read from its
//! block): one random read or two per input, which on a hard disk is days for a big chain.
//! Here the blocks are read once, in parallel (**extract**), into sorted run files, and every
//! input is matched to its coin by merging sorted runs (**join**):
//!
//! 1. extract, per transaction: `T` its txid → where it is; `M` each output → its height, value,
//!    script id; `S` each input → the spent txid and vout, and where the input is; and the
//!    receive side of the address history straight away.
//! 2. `S` sorted by spent txid, merged with `T`: each spend gets the spent transaction's place.
//! 3. sorted by spent outpoint, merged with `M`: each spend gets the coin's value and script id,
//!    which gives the spends rows and the spent side of the history; an output nothing spent is
//!    an address coin.
//!
//! The rows are handed to the address build as its step 1's run files (same records), so steps
//! 2-6 (written in key order, resume, clearing) are the build's own. The tables come out the same
//! as from the old path (tested), with one difference that only a chain the old path got wrong
//! shows: a spent transaction is looked for among the main chain's blocks only, never a copy on
//! another branch.
//!
//! The same extract also writes the tx index of stored blocks in parallel (`write_txs_for`).

use crate::coreimport::Sorted;
use crate::db::{is_pruned, is_unspendable, ChainDb};
use crate::schema::*;
use arcade_chain::params::ChainParams;
use arcade_chain::Tx;
use arcade_store::key::be_u32;
use arcade_store::{Result, StoreError};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;

/// Heights a reader takes at a time.
const SPAN: u32 = if cfg!(test) { 7 } else { 500 };
/// Bytes of records a reader holds per kind before it sorts them into a run file.
const RUN_BYTES: usize = if cfg!(test) { 6000 } else { 64 << 20 };
/// Rows between checks for a stop (and progress notes) in the joins.
const CHECK_EVERY: u64 = if cfg!(test) { 50 } else { 1 << 20 };

fn err(s: impl Into<String>) -> StoreError {
    StoreError::Other(s.into())
}

fn io(e: std::io::Error) -> StoreError {
    StoreError::Other(e.to_string())
}

/// Run files written by several threads, each sorted by key, in the Sorter's format
/// (u32 length | u16 key length | key | value).
pub(crate) struct Runs {
    tmp: PathBuf,
    tag: String,
    next: AtomicUsize,
    files: Mutex<Vec<PathBuf>>,
}

impl Runs {
    pub(crate) fn new(tmp: &Path, tag: &str) -> Runs {
        Runs { tmp: tmp.to_path_buf(), tag: tag.into(), next: AtomicUsize::new(0), files: Mutex::new(Vec::new()) }
    }

    /// Sort `recs` (records: u16 key length | key | value) by key and write them as one run.
    pub(crate) fn write(&self, recs: &mut Vec<Vec<u8>>) -> Result<()> {
        if recs.is_empty() {
            return Ok(());
        }
        recs.sort_unstable_by(|a, b| key(a).cmp(key(b)));
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let path = self.tmp.join(format!("{}-{n}.run", self.tag));
        let mut f = BufWriter::with_capacity(1 << 20, std::fs::File::create(&path).map_err(io)?);
        for r in recs.drain(..) {
            f.write_all(&(r.len() as u32).to_be_bytes()).map_err(io)?;
            f.write_all(&r).map_err(io)?;
        }
        f.flush().map_err(io)?;
        self.files.lock().unwrap().push(path);
        Ok(())
    }

    pub(crate) fn take(&self) -> Vec<PathBuf> {
        std::mem::take(&mut *self.files.lock().unwrap())
    }

    /// Every record in key order (the files go when the reader is dropped).
    pub(crate) fn sorted(&self) -> Result<Sorted> {
        Sorted::from_runs(self.take())
    }

    /// Delete what was written.
    pub(crate) fn remove(&self) {
        for p in self.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn key(r: &[u8]) -> &[u8] {
    let n = u16::from_be_bytes([r[0], r[1]]) as usize;
    &r[2..2 + n]
}

pub(crate) fn rec(key: &[u8], val: &[u8]) -> Vec<u8> {
    let mut r = Vec::with_capacity(2 + key.len() + val.len());
    r.extend_from_slice(&(key.len() as u16).to_be_bytes());
    r.extend_from_slice(key);
    r.extend_from_slice(val);
    r
}

/// One reader's records of one kind, written as a run when they pass RUN_BYTES.
pub(crate) struct Buf<'a> {
    runs: &'a Runs,
    recs: Vec<Vec<u8>>,
    bytes: usize,
}

impl<'a> Buf<'a> {
    pub(crate) fn new(runs: &'a Runs) -> Buf<'a> {
        Buf { runs, recs: Vec::new(), bytes: 0 }
    }
    pub(crate) fn push(&mut self, r: Vec<u8>) -> Result<()> {
        self.bytes += r.len() + 32;
        self.recs.push(r);
        if self.bytes >= RUN_BYTES {
            self.flush()?;
        }
        Ok(())
    }
    pub(crate) fn flush(&mut self) -> Result<()> {
        self.bytes = 0;
        self.runs.write(&mut self.recs)
    }
}

/// What a reader does with one block: its state, height, block number, (position, raw tx) rows.
type BlockFn<'a, S> = dyn Fn(&mut S, u32, u32, &[(u32, Vec<u8>)]) -> Result<()> + Sync + 'a;

/// Readers over the main chain's stored blocks, `SPAN` heights at a time: each height's block
/// number and its transactions (raw), handed to `f` with the reader's own state. Blocks are read
/// in height order per span, which for a chain stored by an init install or synced the normal
/// way is the order they lie in the file. False when stopped.
#[allow(clippy::too_many_arguments)]
pub(crate) fn read_blocks<S: Send>(
    db: &ChainDb,
    params: &ChainParams,
    from: u32,
    upto: u32,
    stop: &AtomicBool,
    progress: &(dyn Fn(u64, &[u32]) + Sync),
    state: impl Fn() -> S + Sync,
    f: &BlockFn<'_, S>,
    done: &(dyn Fn(S) -> Result<()> + Sync),
) -> Result<bool> {
    let c = params.chain_no;
    if from > upto {
        return Ok(true);
    }
    let next = AtomicU32::new(from);
    let read = AtomicU64::new(0);
    let failed: Mutex<Option<StoreError>> = Mutex::new(None);
    let threads = crate::cpushare::threads(crate::cpushare::all_cores().min(8));
    let at: Vec<AtomicU32> = (0..threads).map(|_| AtomicU32::new(0)).collect();
    let work = |slot: usize| -> Result<()> {
        let mut st = state();
        loop {
            if stop.load(Ordering::Relaxed) || failed.lock().unwrap().is_some() {
                break;
            }
            crate::cpushare::pace();
            crate::pace::wait(c);
            let lo = next.fetch_add(SPAN, Ordering::Relaxed);
            if lo > upto {
                break;
            }
            let hi = lo.saturating_add(SPAN - 1).min(upto);
            db.store(c).read(|r| {
                for h in lo..=hi {
                    at[slot].store(h, Ordering::Relaxed);
                    let hv = r.get(HEIGHT, &k_height(c, h))?.ok_or_else(|| err(format!("height {h} is not on the main chain")))?;
                    let b = be_u32(&hv, 32);
                    let txs: Vec<(u32, Vec<u8>)> = r.scan_prefix(BLOCK_TX, &k_block(c, b))?.into_iter().map(|(k, raw)| (be_u32(&k, k.len() - 4), raw)).collect();
                    if txs.iter().any(|(_, raw)| is_pruned(raw)) {
                        return Err(err(format!("block {h}'s transactions are not stored here (Shared storage)")));
                    }
                    f(&mut st, h, b, &txs)?;
                }
                Ok(())
            })?;
            at[slot].store(0, Ordering::Relaxed);
            read.fetch_add((hi - lo + 1) as u64, Ordering::Relaxed);
        }
        done(st)
    };
    std::thread::scope(|sc| {
        let (work, failed) = (&work, &failed);
        let hs: Vec<_> = (0..threads).map(|i| sc.spawn(move || if let Err(e) = work(i) { failed.lock().unwrap().get_or_insert(e); })).collect();
        let mut last = std::time::Instant::now();
        while hs.iter().any(|h| !h.is_finished()) {
            std::thread::sleep(std::time::Duration::from_millis(if cfg!(test) { 1 } else { 200 }));
            if last.elapsed() >= std::time::Duration::from_secs(if cfg!(test) { 0 } else { 2 }) {
                let now: Vec<u32> = at.iter().map(|a| a.load(Ordering::Relaxed)).filter(|h| *h > 0).collect();
                progress(read.load(Ordering::Relaxed), &now);
                last = std::time::Instant::now();
            }
        }
    });
    if let Some(e) = failed.into_inner().unwrap() {
        return Err(e);
    }
    progress(read.load(Ordering::Relaxed), &[]);
    Ok(!stop.load(Ordering::Relaxed))
}

/// What the address build gets back from the join: run files per kind (addrbuild's kinds).
pub(crate) type KindRuns = Vec<(u8, PathBuf)>;
/// With them: the index files the join wrote itself (crate::ixdirect), for the caller to switch on.
pub(crate) type Joined = (KindRuns, Option<crate::ixdirect::AddrDirect>);

impl ChainDb {
    /// Step 1 of the address build for heights 1..=upto of a stored chain, by the join (see the
    /// module notes). Returns the run files of history, spends and address coins, in the
    /// address build's record format. False when stopped (nothing is left behind).
    pub(crate) fn address_runs_by_join(&self, params: &ChainParams, upto: u32, tmp: &Path, stop: &AtomicBool, note: &mut dyn FnMut(String)) -> Result<Option<Joined>> {
        let c = params.chain_no;
        let dir = tmp.join(format!("join-{c}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(io)?;
        let t0 = std::time::Instant::now();
        let r = self.join_inner(params, upto, tmp, &dir, stop, note);
        let _ = std::fs::remove_dir_all(&dir);
        if !matches!(r, Ok(Some((_, Some(_))))) {
            self.set_direct_progress(c, "addresses", None);
        }
        if let Ok(Some(_)) = &r {
            eprintln!("addrbuild: heights 1..={upto} joined in {:.1}s", t0.elapsed().as_secs_f64());
        }
        r
    }

    fn join_inner(&self, params: &ChainParams, upto: u32, tmp: &Path, dir: &Path, stop: &AtomicBool, note: &mut dyn FnMut(String)) -> Result<Option<Joined>> {
        use crate::addrbuild::{hist_val, COIN, HIST, SPEND};
        let c = params.chain_no;
        let (t_runs, m_runs, s_runs) = (Runs::new(dir, "t"), Runs::new(dir, "m"), Runs::new(dir, "s"));
        // The rows the address build goes on with: beside its other run files, not in the scratch folder.
        let (hist, spend, coin) = (Runs::new(tmp, &format!("addr-{c}-join-H")), Runs::new(tmp, &format!("addr-{c}-join-S")), Runs::new(tmp, &format!("addr-{c}-join-B")));
        let span = upto as u64;
        // Index files written on the way (crate::ixdirect): rows at or below `fu` go to run
        // files sorted by the files' keys instead of the table runs.
        let direct = self.addr_direct_plan(params, upto)?;
        let fu: Option<u32> = direct.map(|d| d.upto);
        let filed = |h: u32| fu.is_some_and(|f| h <= f);
        let (xh, xp, xt) = (Runs::new(dir, "xh"), Runs::new(dir, "xp"), Runs::new(dir, "xt"));
        let xt_on = direct.is_some_and(|d| d.txs);
        let xrows = AtomicU64::new(0);
        if let Some(f) = fu {
            self.set_direct_progress(c, "addresses", Some(crate::ixbulk::PhaseProgress { state: 0, at: 0, of: f as u64 + 1, unit: "blocks", note: String::new() }));
        }
        // 1. Extract.
        let notes = Mutex::new(Vec::<String>::new());
        // An index of this chain waiting for its bulk build (crate::ixbulk): its stream is
        // written by this same read, so the stored blocks are read once for both.
        let (tap, tap_mark) = match self.index_init_tap(params, upto) {
            Some((t, m)) => (Some(t), Some(m)),
            None => (None, None),
        };
        let tap = tap.as_ref();
        let progress = |done: u64, now: &[u32]| {
            self.set_step(c, 0, done.min(span), span, "blocks", 1);
            if tap.is_some() {
                self.index_init_tap_progress(c, done, None);
            }
            let now: Vec<String> = now.iter().map(|h| h.to_string()).collect();
            notes.lock().unwrap().push(format!("building addresses: step 1 of 4, reading the stored blocks (block {} of {upto}; threads at {})", done.min(span), now.join(", ")));
        };
        self.set_step(c, 0, 0, span, "blocks", 1);
        let state = || (Buf::new(&t_runs), Buf::new(&m_runs), Buf::new(&s_runs), Buf::new(&hist), crate::ixbulk::TapState::default(), Buf::new(&xh), Buf::new(&xt));
        type St<'a> = (Buf<'a>, Buf<'a>, Buf<'a>, Buf<'a>, crate::ixbulk::TapState, Buf<'a>, Buf<'a>);
        let each = |st: &mut St<'_>, h: u32, b: u32, txs: &[(u32, Vec<u8>)]| -> Result<()> {
            if let Some(t) = tap {
                t.begin(&mut st.4, h, b)?;
            }
            for (p, raw) in txs {
                let tx = Tx::parse_with(raw, &params.format).map_err(|e| err(e.to_string()))?;
                if let Some(t) = tap {
                    t.tx(&mut st.4, *p, &tx);
                }
                let t12 = tx.txid.t12();
                let mut bp = [0u8; 8];
                bp[..4].copy_from_slice(&b.to_be_bytes());
                bp[4..].copy_from_slice(&p.to_be_bytes());
                st.0.push(rec(&tx.txid.0, &bp))?;
                if xt_on && filed(h) {
                    st.6.push(rec(&crate::ixfile::tx_row(tx.txid.0[..8].try_into().unwrap(), h, *p), &[]))?;
                    xrows.fetch_add(1, Ordering::Relaxed);
                }
                if !tx.is_coinbase() {
                    for (vin, inp) in tx.inputs.iter().enumerate() {
                        let mut k = inp.prevout.txid.0.to_vec();
                        k.extend_from_slice(&inp.prevout.vout.to_be_bytes());
                        // Where the input is: height, block number, position, vin, its tx's prefix.
                        let mut v = Vec::with_capacity(28);
                        v.extend_from_slice(&h.to_be_bytes());
                        v.extend_from_slice(&bp);
                        v.extend_from_slice(&(vin as u32).to_be_bytes());
                        v.extend_from_slice(&t12);
                        st.2.push(rec(&k, &v))?;
                    }
                }
                for (vout, o) in tx.outputs.iter().enumerate() {
                    let sid = script_id(&o.script_pubkey);
                    let unspendable = is_unspendable(o.value, &o.script_pubkey);
                    let mut v = Vec::with_capacity(34);
                    v.extend_from_slice(&h.to_be_bytes());
                    v.extend_from_slice(&o.value.to_be_bytes());
                    v.extend_from_slice(&sid);
                    v.push(unspendable as u8);
                    st.1.push(rec(&k_pos(c, b, *p, vout as u32)[2..], &v))?;
                    if !unspendable {
                        if filed(h) {
                            st.5.push(rec(&crate::ixfile::hist_row(&sid, h, *p, 0, 0)[..29], &hist_val(o.value, 0)))?;
                            xrows.fetch_add(1, Ordering::Relaxed);
                        } else {
                            st.3.push(rec(&k_hist(c, &sid, h, &t12), &hist_val(o.value, 0)))?;
                        }
                    }
                }
            }
            Ok(())
        };
        let done = |mut st: St<'_>| -> Result<()> {
            st.0.flush()?;
            st.1.flush()?;
            st.2.flush()?;
            st.3.flush()?;
            st.5.flush()?;
            st.6.flush()?;
            match tap {
                Some(t) => t.done(&mut st.4),
                None => Ok(()),
            }
        };
        let all = [&t_runs, &m_runs, &s_runs, &hist, &spend, &coin, &xh, &xp, &xt];
        let gone = |all: &[&Runs]| all.iter().for_each(|r| r.remove());
        let read = std::thread::scope(|sc| {
            let h = sc.spawn(|| read_blocks(self, params, 1, upto, stop, &progress, state, &each, &done));
            // Notes come from this thread (`note` isn't Sync).
            loop {
                let fin = h.is_finished();
                for n in notes.lock().unwrap().drain(..) {
                    note(n);
                }
                if fin {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(if cfg!(test) { 1 } else { 500 }));
            }
            h.join().unwrap()
        });
        for n in notes.lock().unwrap().drain(..) {
            note(n);
        }
        if let Some(t) = tap {
            // The stream is whole once every block was read, whatever becomes of the join.
            if matches!(read, Ok(true)) && t.finish().is_ok() {
                self.index_init_tap_progress(c, span, Some(true));
            } else {
                t.discard();
                self.index_init_tap_progress(c, 0, Some(false));
            }
        }
        drop(tap_mark);
        match read {
            Ok(true) => {}
            Ok(false) => {
                gone(&all);
                return Ok(None);
            }
            Err(e) => {
                gone(&all);
                return Err(e);
            }
        }
        self.set_step(c, 0, span, span, "blocks", 1);
        let stopped = || stop.load(Ordering::Relaxed);

        // 2. Each spend to its transaction's place (a txid stored twice, BIP30-style: the copy
        // with the highest block number and position, as `locate` takes the latest stored copy).
        let joined = Runs::new(dir, "j");
        let res = (|| -> Result<bool> {
            let mut ts = t_runs.sorted()?;
            let mut ss = s_runs.sorted()?;
            let mut out = Buf::new(&joined);
            let mut t_cur: Option<(Vec<u8>, [u8; 8])> = None;
            let mut t_next = ts.next_kv()?;
            let mut n = 0u64;
            while let Some((sk, sv)) = ss.next_kv()? {
                n += 1;
                if n.is_multiple_of(CHECK_EVERY) {
                    if stopped() {
                        return Ok(false);
                    }
                    note(format!("building addresses: step 1 of 4, finding each spent coin's transaction ({n} inputs)"));
                }
                let txid = &sk[..32];
                if t_cur.as_ref().is_none_or(|(k, _)| k.as_slice() != txid) {
                    t_cur = None;
                    while let Some((tk, _)) = &t_next {
                        if tk.as_slice() >= txid {
                            break;
                        }
                        t_next = ts.next_kv()?;
                    }
                    while let Some((tk, tv)) = &t_next {
                        if tk.as_slice() != txid {
                            break;
                        }
                        let bp: [u8; 8] = tv[..8].try_into().unwrap();
                        if t_cur.as_ref().is_none_or(|(_, cur)| bp > *cur) {
                            t_cur = Some((tk.clone(), bp));
                        }
                        t_next = ts.next_kv()?;
                    }
                }
                let Some((_, bp)) = &t_cur else {
                    return Err(err(format!("block {}: a spent coin's transaction is missing", be_u32(&sv, 0))));
                };
                // Spent outpoint (block number, position, vout) -> the input's place.
                let mut k = bp.to_vec();
                k.extend_from_slice(&sk[32..36]);
                out.push(rec(&k, &sv))?;
            }
            out.flush()?;
            Ok(true)
        })();
        t_runs.remove();
        s_runs.remove();
        match res {
            Ok(true) => {}
            other => {
                joined.remove();
                gone(&all);
                return other.map(|_| None);
            }
        }

        // 3. Each spend to its coin; outputs nothing spent are address coins.
        let res = (|| -> Result<bool> {
            let mut ms = m_runs.sorted()?;
            let mut js = joined.sorted()?;
            let (mut hb, mut sb, mut cb) = (Buf::new(&hist), Buf::new(&spend), Buf::new(&coin));
            let (mut xhb, mut xpb) = (Buf::new(&xh), Buf::new(&xp));
            let mut j_next = js.next_kv()?;
            let mut n = 0u64;
            while let Some((mk, mv)) = ms.next_kv()? {
                n += 1;
                if n.is_multiple_of(CHECK_EVERY) {
                    if stopped() {
                        return Ok(false);
                    }
                    note(format!("building addresses: step 1 of 4, matching spends to their coins ({n} outputs)"));
                }
                // Spends of outputs that don't exist (no such vout) give no rows, as before.
                while let Some((jk, _)) = &j_next {
                    if jk.as_slice() >= mk.as_slice() {
                        break;
                    }
                    j_next = js.next_kv()?;
                }
                let (h, value) = (be_u32(&mv, 0), u64::from_be_bytes(mv[4..12].try_into().unwrap()));
                let sid: [u8; 21] = mv[12..33].try_into().unwrap();
                let (b, p, vout) = (be_u32(&mk, 0), be_u32(&mk, 4), be_u32(&mk, 8));
                let mut spent = false;
                while let Some((jk, jv)) = &j_next {
                    if jk.as_slice() != mk.as_slice() {
                        break;
                    }
                    spent = true;
                    // jv: height | block number | position | vin | the spender's txid prefix.
                    let sh = be_u32(jv, 0);
                    let t12: [u8; 12] = jv[16..28].try_into().unwrap();
                    if filed(sh) {
                        // Filed under the spender's height: the coin by its height and position,
                        // the spender by its height, position and input.
                        let (sp, vin) = (be_u32(jv, 8), be_u32(jv, 12));
                        xpb.push(rec(&crate::ixfile::spend_row(h, p, vout, 0, 0, 0)[..12], &crate::ixfile::spend_row(0, 0, 0, sh, sp, vin)[12..]))?;
                        xhb.push(rec(&crate::ixfile::hist_row(&sid, sh, sp, 0, 0)[..29], &hist_val(0, value)))?;
                        xrows.fetch_add(2, Ordering::Relaxed);
                    } else {
                        sb.push(rec(&k_pos(c, b, p, vout), &jv[4..16]))?;
                        hb.push(rec(&k_hist(c, &sid, sh, &t12), &hist_val(0, value)))?;
                    }
                    j_next = js.next_kv()?;
                }
                if !spent && mv[33] == 0 {
                    let mut v = value.to_le_bytes().to_vec();
                    v.extend_from_slice(&h.to_le_bytes());
                    cb.push(rec(&k_by_script(c, &sid, b, p, vout), &v))?;
                }
            }
            hb.flush()?;
            sb.flush()?;
            cb.flush()?;
            xhb.flush()?;
            xpb.flush()?;
            Ok(true)
        })();
        m_runs.remove();
        joined.remove();
        match res {
            Ok(true) => {}
            other => {
                gone(&all);
                return other.map(|_| None);
            }
        }
        // 4. The settled rows into their index files, read back and checked (the caller
        // switches them on in the write that records the run files below).
        if let Some(d) = &direct {
            let res = (|| self.addr_direct_write(params, d, xh.sorted()?, xp.sorted()?, if d.txs { Some(xt.sorted()?) } else { None }, xrows.load(Ordering::Relaxed), stop, note))();
            match res {
                Ok(true) => {}
                other => {
                    gone(&all);
                    return other.map(|_| None);
                }
            }
        }
        let mut out: KindRuns = Vec::new();
        for (kind, r) in [(HIST, &hist), (SPEND, &spend), (COIN, &coin)] {
            out.extend(r.take().into_iter().map(|p| (kind, p)));
        }
        Ok(Some((out, direct)))
    }

    /// The tx index rows (txid prefix → block number, position) of the stored blocks `bs`,
    /// read and hashed by several threads, each block's rows sorted into run files; merged.
    pub(crate) fn txs_rows_sorted(&self, params: &ChainParams, bs: &[u32], tmp: &Path, stop: &AtomicBool, note: &mut dyn FnMut(String)) -> Result<Sorted> {
        let c = params.chain_no;
        let runs = Runs::new(tmp, &format!("txs-{c}"));
        let next = AtomicUsize::new(0);
        let read = AtomicUsize::new(0);
        let failed: Mutex<Option<StoreError>> = Mutex::new(None);
        let threads = crate::cpushare::threads(crate::cpushare::all_cores().min(8));
        const CHUNK: usize = if cfg!(test) { 3 } else { 500 };
        let work = || -> Result<()> {
            let mut buf = Buf::new(&runs);
            loop {
                if stop.load(Ordering::Relaxed) || failed.lock().unwrap().is_some() {
                    break;
                }
                crate::cpushare::pace();
                crate::pace::wait(c);
                let i = next.fetch_add(CHUNK, Ordering::Relaxed);
                if i >= bs.len() {
                    break;
                }
                let chunk = &bs[i..(i + CHUNK).min(bs.len())];
                self.store(c).read(|r| {
                    for &b in chunk {
                        for (k, raw) in r.scan_prefix(BLOCK_TX, &k_block(c, b))? {
                            let p = be_u32(&k, k.len() - 4);
                            let txid = crate::db::row_txid(&raw, params)?;
                            let mut bp = b.to_be_bytes().to_vec();
                            bp.extend_from_slice(&p.to_be_bytes());
                            buf.push(rec(&k_txs(c, &txid.t12()), &bp))?;
                        }
                    }
                    Ok(())
                })?;
                read.fetch_add(chunk.len(), Ordering::Relaxed);
            }
            buf.flush()
        };
        std::thread::scope(|sc| {
            let (work, failed) = (&work, &failed);
            let hs: Vec<_> = (0..threads).map(|_| sc.spawn(move || if let Err(e) = work() { failed.lock().unwrap().get_or_insert(e); })).collect();
            let mut last = std::time::Instant::now();
            while hs.iter().any(|h| !h.is_finished()) {
                std::thread::sleep(std::time::Duration::from_millis(if cfg!(test) { 1 } else { 200 }));
                if last.elapsed() >= std::time::Duration::from_secs(if cfg!(test) { 0 } else { 60 }) {
                    note(format!("transaction index: reading block {} of {} ({threads} threads)", read.load(Ordering::Relaxed), bs.len()));
                    last = std::time::Instant::now();
                }
            }
        });
        if let Some(e) = failed.into_inner().unwrap() {
            runs.remove();
            return Err(e);
        }
        if stop.load(Ordering::Relaxed) {
            runs.remove();
            return Err(err("stopped"));
        }
        runs.sorted()
    }
}
