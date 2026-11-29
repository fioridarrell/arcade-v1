//! Address rows built after catching up.
//!
//! Far behind the tip, the address tables (history, address coins, spends) are what limit a
//! sync: their keys are hashes, so each new row lands on its own page of a tree bigger than
//! memory. While catching up the syncer logs those rows instead (ADDR_LOG, keyed by height,
//! so the log only appends). Afterwards this builds them: the log is cut into sorted runs on
//! disk, the runs are merged, and each table is written in key order, so neighbouring rows
//! share pages and every page is written about once.
//!
//! Safe to stop and run again: rows are put (not added), the log is deleted only after
//! every table is written, and an address coin is written only while the coin is unspent
//! (checked in the same write), so spends during the build are never undone by it.
//!
//! Disk (docs/ADDRBUILD.md, "Bitcoin"): address coins aren't logged; they come from the coin
//! table after step 1 (only ~5% of the coins a catch-up makes are still unspent at the end).
//! Run files are fixed-size records with a row count and checksum, and each kind's files go as
//! soon as that kind is written, not at the end.

use crate::db::ChainDb;
use crate::schema::*;
use arcade_chain::params::ChainParams;
use arcade_store::key::be_u32;
use arcade_store::Result;
use std::collections::BinaryHeap;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// STATE name set while address rows wait to be built (from the log or the stored blocks).
pub const PENDING: &str = "addr_pending";
/// STATE name set while the Addresses index is off for a chain.
pub const OFF: &str = "addr_off";
/// STATE: height u32 BE up to which address rows are to be built from the stored blocks
/// (the index was turned on for a chain already stored).
pub const BACKFILL: &str = "addr_backfill";
/// STATE: height u32 BE from which the BACKFILL build starts (absent = 1). Set when a
/// copy's coin set was taken in above blocks whose address rows exist already (coreimport).
pub const BACKFILL_FROM: &str = "addr_backfill_from";
/// STATE: height u32 BE from which the BACKFILL build makes address coins (absent = BACKFILL_FROM). Set to 1 when
/// fetched address files hold the history and spends below BACKFILL_FROM (crate::ixfold::take_address_files): those
/// heights' coins still unspent have no address rows yet.
pub const COINS_FROM: &str = "addr_coins_from";
/// The address tables (what the Addresses index owns).
pub const TABLES: [&str; 4] = [SCRIPT_HIST, BY_SCRIPT, SPENDS, ADDR_LOG];
/// Log row kinds.
pub const HIST: u8 = b'H';
pub const SPEND: u8 = b'S';
pub const COIN: u8 = b'B';
/// A tx index row put off by the coin cache (a tx whose outputs were all spent before the
/// cache flushed: nothing needs to find it until the chain has caught up).
pub const TXROW: u8 = b'T';
/// While a chain's log holds TXROW rows, some txs can't be found by id yet (STATE flag).
pub const TXS_PENDING: &str = "txs_pending";
const KINDS: [(u8, &str); 4] = [(HIST, SCRIPT_HIST), (SPEND, SPENDS), (COIN, BY_SCRIPT), (TXROW, TXS)];

// ---------------- progress per step, and resuming (docs/ADDRBUILD.md) ----------------

/// The six steps, as shown in chain status.
pub const STEP_NAMES: [&str; 6] = ["sort the log", "address history", "spends", "address coins", "transaction index", "clear the log"];

/// One step's progress: done of total, in blocks or rows; state 0 waiting, 1 running, 2 done.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StepProgress {
    pub done: u64,
    pub total: u64,
    pub unit: &'static str,
    pub state: u8,
}

impl ChainDb {
    /// The address build's progress on a chain, step by step (None: no build running).
    pub fn build_progress(&self, c: u16) -> Option<[StepProgress; 6]> {
        self.addr_progress.lock().unwrap().get(&c).cloned()
    }

    pub(crate) fn set_step(&self, c: u16, i: usize, done: u64, total: u64, unit: &'static str, state: u8) {
        let mut m = self.addr_progress.lock().unwrap();
        let e = m.entry(c).or_default();
        e[i] = StepProgress { done, total, unit, state };
    }
}

/// STATE: the build's log height (u32 BE) once its log rows were deleted after step 1 (they
/// are in the run files only from then on). While set, a build that can't go on from its
/// record stops with an error instead of starting over from the (cleared) log.
pub const LOG_CLEARED: &str = "addr_log_cleared";

/// STATE: how far the build got (step 1's run files and log position, the merged kinds),
/// so a restart resumes instead of starting over. Plain lines (no JSON here).
pub const RUNS_STATE: &str = "addr_runs";

#[derive(Default, Debug, Clone)]
struct Resume {
    upto: u32,
    first: u32,
    after: Option<Vec<u8>>,
    rows: u64,
    counts: [u64; 4],
    log_rows: u64,
    cut_done: bool,
    merged: Vec<u8>,
    /// The kind being merged and the last key written for it (steps 2-5 go on after it).
    mergeat: Option<(u8, Vec<u8>)>,
    /// A build from the stored blocks: (from, upto) heights whose run files are in `files`
    /// (step 1 done), so a restart after step 1 goes on instead of reading every block again.
    bf: Option<(u32, u32)>,
    files: Vec<(u8, PathBuf)>,
    /// The coin scan after step 1 (address coins of the logged heights, from the coin table):
    /// the last coin key whose rows are in `files`, and whether it is done.
    coins_after: Option<Vec<u8>>,
    coins_done: bool,
    /// The log rows up to `upto` were deleted after step 1 (LOG_CLEARED).
    log_cleared: bool,
}

impl Resume {
    fn encode(&self) -> Vec<u8> {
        let mut o = format!(
            "upto {}\nfirst {}\nafter {}\nrows {}\ncounts {} {} {} {}\nlogrows {}\ncut {}\nmerged {}\n",
            self.upto, self.first, self.after.as_ref().map(hex::encode).unwrap_or_else(|| "-".into()), self.rows,
            self.counts[0], self.counts[1], self.counts[2], self.counts[3], self.log_rows, self.cut_done as u8,
            String::from_utf8_lossy(&self.merged)
        );
        if let Some((k, key)) = &self.mergeat {
            o.push_str(&format!("mergeat {} {}\n", *k as char, hex::encode(key)));
        }
        if let Some((from, upto)) = self.bf {
            o.push_str(&format!("bf {from} {upto}\n"));
        }
        if let Some(k) = &self.coins_after {
            o.push_str(&format!("coinsat {}\n", hex::encode(k)));
        }
        if self.coins_done {
            o.push_str("coins 1\n");
        }
        if self.log_cleared {
            o.push_str("logcleared 1\n");
        }
        for (k, p) in &self.files {
            o.push_str(&format!("file {} {}\n", *k as char, p.display()));
        }
        o.into_bytes()
    }
    fn decode(v: &[u8]) -> Option<Resume> {
        let mut r = Resume::default();
        for line in String::from_utf8_lossy(v).lines() {
            let (k, rest) = line.split_once(' ').unwrap_or((line, ""));
            match k {
                "upto" => r.upto = rest.parse().ok()?,
                "first" => r.first = rest.parse().ok()?,
                "after" => r.after = if rest == "-" { None } else { Some(hex::decode(rest).ok()?) },
                "rows" => r.rows = rest.parse().ok()?,
                "counts" => {
                    let n: Vec<u64> = rest.split(' ').filter_map(|x| x.parse().ok()).collect();
                    if n.len() != 4 {
                        return None;
                    }
                    r.counts = [n[0], n[1], n[2], n[3]];
                }
                "logrows" => r.log_rows = rest.parse().ok()?,
                "cut" => r.cut_done = rest == "1",
                "merged" => r.merged = rest.as_bytes().to_vec(),
                "mergeat" => {
                    let (kc, key) = rest.split_once(' ')?;
                    r.mergeat = Some((kc.as_bytes().first().copied()?, hex::decode(key).ok()?));
                }
                "bf" => {
                    let (a, b) = rest.split_once(' ')?;
                    r.bf = Some((a.parse().ok()?, b.parse().ok()?));
                }
                "file" => {
                    let (kc, path) = rest.split_once(' ')?;
                    r.files.push((kc.as_bytes().first().copied()?, PathBuf::from(path)));
                }
                "coinsat" => r.coins_after = Some(hex::decode(rest).ok()?),
                "coins" => r.coins_done = rest == "1",
                "logcleared" => r.log_cleared = rest == "1",
                _ => {}
            }
        }
        Some(r)
    }
    /// Usable only if every run file is still there.
    fn whole(&self) -> bool {
        self.files.iter().all(|(_, p)| p.exists())
    }
}

/// Address-coin run files cut from the log by builds before the coin scan (their rows are
/// made again by the scan, from the coins still unspent).
fn is_logged_coin_run(c: u16, p: &Path) -> bool {
    p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(&format!("addr-{c}-log-B-")))
}

/// Bytes of rows sorted in memory per run file.
const RUN_BYTES: usize = if cfg!(test) { 3000 } else { 512 << 20 };
/// Log rows read per page in step 1.
const LOG_PAGE: usize = if cfg!(test) { 50 } else { 50_000 };
/// Step 1's read-ahead: blocks per piece a thread reads, and how far past the cut it may be.
const AHEAD_SPAN: u32 = if cfg!(test) { 2 } else { 25 };
const AHEAD_MAX: u32 = if cfg!(test) { 10 } else { 1_500 };
/// Rows per write while building (short writes, so the syncer gets turns).
const WRITE_ROWS: usize = if cfg!(test) { 37 } else { 20_000 };
/// Writes between saves of the merge position (so a restart in steps 2-5 goes on near where
/// it was instead of merging the kind's runs from the start again).
const SAVE_EVERY: u32 = if cfg!(test) { 1 } else { 25 };

/// A history row's value: received, spent.
pub fn hist_val(recv: u64, spent: u64) -> [u8; 16] {
    let mut v = [0u8; 16];
    v[..8].copy_from_slice(&recv.to_be_bytes());
    v[8..].copy_from_slice(&spent.to_be_bytes());
    v
}

/// A record: klen u16 BE | key | value (the log row without its kind byte).
fn key_of(rec: &[u8]) -> &[u8] {
    let n = u16::from_be_bytes([rec[0], rec[1]]) as usize;
    &rec[2..2 + n]
}

fn val_of(rec: &[u8]) -> &[u8] {
    let n = u16::from_be_bytes([rec[0], rec[1]]) as usize;
    &rec[2 + n..]
}

fn record(key: &[u8], val: &[u8]) -> Vec<u8> {
    let mut r = (key.len() as u16).to_be_bytes().to_vec();
    r.extend_from_slice(key);
    r.extend_from_slice(val);
    r
}

/// Two rows for the same key: history adds up (one tx paying a script twice, or paying and
/// spending), the others are the same row twice.
fn combine(kind: u8, a: &[u8], b: &[u8]) -> Vec<u8> {
    if kind != HIST {
        return b.to_vec();
    }
    let (va, vb) = (val_of(a), val_of(b));
    let n = |v: &[u8], i: usize| u64::from_be_bytes(v[i..i + 8].try_into().unwrap());
    record(key_of(a), &hist_val(n(va, 0) + n(vb, 0), n(va, 8) + n(vb, 8)))
}

/// Progress callback text.
pub type Note<'a> = &'a mut dyn FnMut(String);

impl ChainDb {
    /// Whether address rows wait to be built for a chain.
    pub fn addresses_pending(&self, c: u16) -> Result<bool> {
        Ok(self.store(c).read(|r| r.get(STATE, &k_state(c, PENDING)))?.is_some())
    }

    /// Whether the Addresses index is on for a chain (it is unless turned off).
    pub fn addresses_on(&self, c: u16) -> Result<bool> {
        Ok(self.store(c).read(|r| r.get(STATE, &k_state(c, OFF)))?.is_none())
    }

    /// Turn the Addresses index off: no more address rows. The caller deletes the old ones
    /// with clear_address_rows_batch.
    pub fn set_addresses_off(&self, c: u16) -> Result<()> {
        self.wstore(c)?.write(|w| {
            w.put(STATE, &k_state(c, OFF), b"1")?;
            w.del(STATE, &k_state(c, PENDING))?;
            // The build's rows go with the index; a later turn-on builds from the stored blocks.
            w.del(STATE, &k_state(c, LOG_CLEARED))?;
            w.del(STATE, &k_state(c, BACKFILL))?;
            w.del(STATE, &k_state(c, BACKFILL_FROM))?;
            w.del(STATE, &k_state(c, COINS_FROM))?;
            // History and spends stop answering from index files (their tables are emptied).
            crate::ixset::addresses_switched(w, c)
        })?;
        self.forget_ix(c);
        Ok(())
    }

    /// Delete up to `max` address rows of a chain; 0 when none are left.
    pub fn clear_address_rows_batch(&self, c: u16, max: usize) -> Result<usize> {
        // Tx index rows waiting in the log belong in the tx index, addresses or not.
        let pre = k_chain(c);
        let moved = self.wstore(c)?.write(|w| {
            let mut n = 0usize;
            for (k, v) in w.scan_prefix_limit(ADDR_LOG, &pre, max.max(1))? {
                if v.first() == Some(&TXROW) {
                    w.put(TXS, key_of(&v[1..]), val_of(&v[1..]))?;
                    w.del(ADDR_LOG, &k)?;
                    n += 1;
                }
            }
            Ok(n)
        })?;
        if moved > 0 {
            return Ok(moved);
        }
        let t: Vec<String> = TABLES.iter().map(|s| s.to_string()).collect();
        let n = self.clear_rows_batch(c, &t, max)?;
        if n == 0 {
            // The log is empty: no tx index rows wait any more. Left set, the flag would hold
            // every protocol index walk on this chain for good (ChainDb::backfill waits on it).
            self.repair_txs_pending(c)?;
        }
        Ok(n)
    }

    /// Whether some txs can't be found by id yet: their tx index rows are still in the log
    /// (protocol index walks wait for the address build to write them).
    pub fn txs_pending(&self, c: u16) -> Result<bool> {
        Ok(self.store(c).read(|r| r.get(STATE, &k_state(c, TXS_PENDING)))?.is_some())
    }

    /// Clear a stale TXS_PENDING flag: set, but no address rows wait to be built (so no build
    /// will clear it) and the chain's log is empty (so no tx index row is missing). True if
    /// cleared. Touches nothing else.
    pub fn repair_txs_pending(&self, c: u16) -> Result<bool> {
        if !self.txs_pending(c)? || self.addresses_pending(c)? {
            return Ok(false);
        }
        let pre = k_chain(c);
        self.wstore(c)?.write(|w| {
            if !w.scan_prefix_limit(ADDR_LOG, &pre, 1)?.is_empty() {
                return Ok(false);
            }
            w.del(STATE, &k_state(c, TXS_PENDING))?;
            Ok(true)
        })
    }

    /// Turn the Addresses index on. Blocks connected from now on write their rows; those
    /// already stored are built by build_addresses from the blocks themselves.
    pub fn set_addresses_on(&self, c: u16) -> Result<()> {
        self.wstore(c)?.write(|w| {
            if w.get(STATE, &k_state(c, OFF))?.is_none() {
                return Ok(());
            }
            w.del(STATE, &k_state(c, OFF))?;
            crate::ixset::addresses_switched(w, c)?;
            let tip = w.get(STATE, &k_state(c, "tip"))?.map(|v| be_u32(&v, 32)).unwrap_or(0);
            if tip > 0 {
                w.put(STATE, &k_state(c, BACKFILL), &tip.to_be_bytes())?;
                w.del(STATE, &k_state(c, BACKFILL_FROM))?;
                w.del(STATE, &k_state(c, COINS_FROM))?;
                w.put(STATE, &k_state(c, PENDING), b"1")?;
            }
            Ok(())
        })
    }

    /// The height up to which the build waiting on this chain will read every stored block by
    /// the join (crate::ixinit); None when no build waits, it reads another way, or that read
    /// is already done (its run files recorded).
    pub(crate) fn join_read_ahead(&self, c: u16) -> Result<Option<u32>> {
        if !self.addresses_pending(c)? || !self.addresses_on(c)? || !self.addr_join_on() {
            return Ok(None);
        }
        let Some(bf) = self.store(c).read(|r| r.get(STATE, &k_state(c, BACKFILL)))?.map(|v| be_u32(&v, 0)) else { return Ok(None) };
        let from = self.store(c).read(|r| r.get(STATE, &k_state(c, BACKFILL_FROM)))?.map(|v| be_u32(&v, 0)).unwrap_or(1).max(1);
        if from > 1 {
            return Ok(None);
        }
        let saved = self.store(c).read(|r| r.get(STATE, &k_state(c, RUNS_STATE)))?.and_then(|v| Resume::decode(&v));
        Ok((!saved.is_some_and(|r| r.whole() && r.bf == Some((from, bf)))).then_some(bf))
    }

    /// Build the waiting address rows of a chain (see the module notes). Returns true when
    /// everything waiting is built; false when stopped or there was nothing to do.
    pub fn build_addresses(&self, params: &ChainParams, tmp: &Path, stop: &AtomicBool, note: Note) -> Result<bool> {
        let c = params.chain_no;
        if !self.addresses_pending(c)? || !self.addresses_on(c)? {
            return Ok(false);
        }
        // Coins and deletions still in the coin cache must reach the database first.
        self.flush_coins(c)?;
        let backfill = self.store(c).read(|r| r.get(STATE, &k_state(c, BACKFILL)))?.map(|v| be_u32(&v, 0));
        let from = self.store(c).read(|r| r.get(STATE, &k_state(c, BACKFILL_FROM)))?.map(|v| be_u32(&v, 0)).unwrap_or(1).max(1);
        std::fs::create_dir_all(tmp).map_err(io)?;
        // A build cut short by a restart goes on where it was. A build from the stored blocks
        // goes on once its step 1 (reading the blocks) was done for the same heights; cut short
        // in step 1 it starts over.
        let saved = self.store(c).read(|r| r.get(STATE, &k_state(c, RUNS_STATE)))?.and_then(|v| Resume::decode(&v));
        let mut res: Resume = match saved {
            Some(r) if r.whole() && (backfill.is_none() || (r.bf.is_some() && r.bf == backfill.map(|b| (from, b)))) => {
                note(format!("building addresses: going on where the last build stopped ({} rows sorted, {} run files)", r.rows, r.files.len()));
                r
            }
            other => {
                // The log was cleared after step 1: its rows are only in the run files, so
                // starting over from the log would build an index missing them. Never automatic.
                if self.store(c).read(|r| r.get(STATE, &k_state(c, LOG_CLEARED)))?.is_some() {
                    return Err(arcade_store::StoreError::Other(format!(
                        "the address build can't go on (a run file is missing or its record is unreadable) and its log was already cleared; \
                         nothing was deleted. Turn the Addresses index off and on again to build it from the stored blocks{}",
                        other.map(|r| format!(" (missing: {})", r.files.iter().filter(|(_, p)| !p.exists()).map(|(_, p)| p.display().to_string()).collect::<Vec<_>>().join(", "))).unwrap_or_default()
                    )));
                }
                if let Some(r) = other {
                    for (_, p) in &r.files {
                        let _ = std::fs::remove_file(p);
                    }
                }
                Resume { upto: self.tip(c)?.map(|t| t.height).unwrap_or(0), ..Default::default() }
            }
        };
        let upto = res.upto;
        // A build begun before address coins came from the coin scan: its logged coin runs go
        // (out of the record first, durably, then off the disk); the scan makes those rows.
        if !res.coins_done && res.coins_after.is_none() && !res.merged.contains(&COIN) && res.files.iter().any(|(_, p)| is_logged_coin_run(c, p)) {
            let old: Vec<PathBuf> = res.files.iter().filter(|(_, p)| is_logged_coin_run(c, p)).map(|(_, p)| p.clone()).collect();
            res.files.retain(|(_, p)| !is_logged_coin_run(c, p));
            res.counts[2] = 0;
            self.save_resume(c, &res, true)?;
            for p in &old {
                let _ = std::fs::remove_file(p);
            }
            note(format!("building addresses: {} logged address-coin run files dropped (made from the coin table instead)", old.len()));
        }
        self.addr_progress.lock().unwrap().insert(c, Default::default());
        let mut runs: Vec<(u8, PathBuf)> = Vec::new();
        if let Some(bf) = backfill.filter(|b| res.bf != Some((from, *b))) {
            let mut direct = None;
            if !self.backfill_runs(params, from, bf, tmp, stop, note, &mut runs, &mut direct)? {
                for (_, p) in &runs {
                    let _ = std::fs::remove_file(p);
                }
                self.addr_progress.lock().unwrap().remove(&c);
                return Ok(false);
            }
            // Backfill rows are counted by kind from their files' sizes (an estimate for the bars).
            for (k, p) in &runs {
                if let Some(i) = KINDS.iter().position(|(kind, _)| kind == k) {
                    res.counts[i] += std::fs::metadata(p).map(|m| m.len() / 64).unwrap_or(0);
                }
            }
            // Recorded: a restart from here on keeps these files and goes on after step 1.
            res.bf = Some((from, bf));
            res.files.append(&mut runs);
            // With them, in one write: the index files the join wrote answer for the settled
            // heights (crate::ixdirect), whose rows are in no run file.
            self.wstore(c)?.write(|w| {
                if let Some(d) = &direct {
                    ChainDb::addr_direct_markers(w, c, d)?;
                }
                w.put(STATE, &k_state(c, RUNS_STATE), &res.encode())
            })?;
            if direct.is_some() {
                self.wstore(c)?.sync()?;
                self.forget_ix(c);
                self.set_direct_progress(c, "addresses", None);
            }
        } else if backfill.is_some() {
            self.set_step(c, 0, 1, 1, "blocks", 2);
        }
        if !res.cut_done {
            if !self.cut_runs(c, &mut res, tmp, stop, note)? {
                self.addr_progress.lock().unwrap().remove(&c);
                return Ok(false); // stopped: the run files and the record stay for the next start
            }
        } else {
            self.set_step(c, 0, 1, 1, "blocks", 2);
        }
        if !res.coins_done && !self.coin_runs(params, &mut res, tmp, stop, note)? {
            self.addr_progress.lock().unwrap().remove(&c);
            return Ok(false); // stopped: as above
        }
        // TEMPORARY (mini only, not for the PR): hold after the sort until the log-trim build is in.
        if std::env::var_os("ARCADE_ADDR_HOLD_AFTER_SORT").is_some() {
            self.addr_progress.lock().unwrap().remove(&c);
            return Err(arcade_store::StoreError::Other("held after the sort (ARCADE_ADDR_HOLD_AFTER_SORT)".into()));
        }
        runs.extend(res.files.iter().cloned());
        let done = (|| {
            // The tx index first: then the log can go (its tx rows are in TXS, so a build from
            // the stored blocks, which looks txs up, still works), and txs_pending can clear.
            for i in [3usize, 0, 1, 2] {
                let (kind, table) = &KINDS[i];
                if i != 3 && !res.log_cleared && !self.clear_log_early(c, &mut res, &runs, tmp, stop, note)? {
                    return Ok(false);
                }
                if res.merged.contains(kind) {
                    self.set_step(c, i + 1, res.counts[i], res.counts[i], "rows", 2);
                    continue;
                }
                // The tx index's files are checked before they are written too: with the log
                // cleared next, a short file would leave TXS short for good.
                if i == 3 && !res.log_cleared && !self.verify_runs(&res, &runs, &[3], tmp, stop)? {
                    return Ok(false);
                }
                let files: Vec<&PathBuf> = runs.iter().filter(|(k, _)| k == kind).map(|(_, p)| p).collect();
                self.set_step(c, i + 1, 0, res.counts[i], "rows", 1);
                // A restart in the middle of this kind goes on after the last key it saved.
                let after = res.mergeat.as_ref().filter(|(k, _)| k == kind).map(|(_, key)| key.clone());
                if let Some(a) = &after {
                    note(format!("building addresses: step {} of 6, going on after the last saved row ({} bytes of key)", i + 2, a.len()));
                }
                let recs_total = res.counts[i];
                let mut saved = |key: &[u8]| -> Result<()> {
                    res.mergeat = Some((*kind, key.to_vec()));
                    let v = res.encode();
                    self.wstore(c)?.write(|w| w.put(STATE, &k_state(c, RUNS_STATE), &v))
                };
                let mut recs = 0u64;
                if !self.merge_into(c, i + 1, recs_total, *kind, table, &files, after.as_deref(), &mut saved, &mut recs, stop, &mut |s| note(format!("building addresses: step {} of 6, {s}", i + 2)))? {
                    return Ok(false);
                }
                // Every row step 1 recorded was read (rows skipped after a restart count too).
                if res.bf.is_none() && recs != res.counts[i] {
                    return Err(arcade_store::StoreError::Other(format!("address build: read {recs} {} rows from the run files, step 1 recorded {}", STEP_NAMES[i + 1], res.counts[i])));
                }
                self.set_step(c, i + 1, res.counts[i], res.counts[i], "rows", 2);
                res.merged.push(*kind);
                res.mergeat = None;
                // This kind's run files are done with: out of the record (on disk, synced: the
                // file is SafeNoSync and a power cut could otherwise bring back a record that
                // lists them), then deleted, so the next kind's table can use their space.
                let gone: Vec<PathBuf> = res.files.iter().filter(|(k, _)| k == kind).map(|(_, p)| p.clone()).collect();
                res.files.retain(|(k, _)| k != kind);
                self.save_resume(c, &res, !gone.is_empty())?;
                for p in &gone {
                    let _ = std::fs::remove_file(p);
                }
            }
            note("building addresses: step 6 of 6, clearing the log".into());
            if backfill.is_some() {
                self.wstore(c)?.write(|w| {
                    w.del(STATE, &k_state(c, BACKFILL))?;
                    w.del(STATE, &k_state(c, COINS_FROM))?;
                    w.del(STATE, &k_state(c, BACKFILL_FROM)).map(|_| ())
                })?;
            }
            self.clear_log(c, upto, res.log_rows, stop)
        })();
        let finished = matches!(done, Ok(true));
        // Kept for the next start unless finished.
        if finished {
            for (_, p) in &runs {
                let _ = std::fs::remove_file(p);
            }
            self.wstore(c)?.write(|w| {
                w.del(STATE, &k_state(c, RUNS_STATE))?;
                w.del(STATE, &k_state(c, LOG_CLEARED)).map(|_| ())
            })?;
        }
        self.addr_progress.lock().unwrap().remove(&c);
        done
    }

    /// Chains whose build cleared its log (their run files are the only copy of its rows):
    /// the cleanup at start leaves every run file of theirs alone, listed or not.
    pub fn addr_log_cleared_chains(&self) -> Vec<u16> {
        self.stores()
            .iter()
            .flat_map(|s| s.read(|r| r.scan_prefix(STATE, b"")).unwrap_or_default())
            .filter(|(k, _)| k.len() > 2 && &k[2..] == LOG_CLEARED.as_bytes())
            .map(|(k, _)| u16::from_be_bytes([k[0], k[1]]))
            .collect()
    }

    /// Run files a build cut short left for the next start (kept by the cleanup at start).
    pub fn addr_resume_files(&self) -> Vec<PathBuf> {
        self.stores()
            .iter()
            .flat_map(|s| s.read(|r| r.scan_prefix(STATE, b"")).unwrap_or_default())
            .filter(|(k, _)| k.len() > 2 && &k[2..] == RUNS_STATE.as_bytes())
            .filter_map(|(_, v)| Resume::decode(&v))
            .flat_map(|r| r.files.into_iter().map(|(_, p)| p))
            .collect()
    }

    /// Step 1 for a chain stored before the index was on: every row of heights 1..=upto
    /// from the stored blocks (several threads), as sorted run files; address coins from the
    /// coins still unspent.
    #[allow(clippy::too_many_arguments)]
    fn backfill_runs(&self, params: &ChainParams, from_h: u32, upto: u32, tmp: &Path, stop: &AtomicBool, note: Note, runs: &mut Vec<(u8, PathBuf)>, direct: &mut Option<crate::ixdirect::AddrDirect>) -> Result<bool> {
        use std::sync::Mutex;
        let c = params.chain_no;
        // From the first block: every input matched to its coin by sorted joins instead of a
        // lookup per input (crate::ixinit, docs/INDEXINIT.md). A build from part way up keeps
        // the lookups: its spends reach coins below the heights it reads.
        if from_h <= 1 && self.addr_join_on() {
            return match self.address_runs_by_join(params, upto, tmp, stop, note)? {
                Some((files, d)) => {
                    runs.extend(files);
                    *direct = d;
                    self.set_step(c, 0, upto as u64, upto as u64, "blocks", 2);
                    Ok(true)
                }
                None => Ok(false),
            };
        }
        struct Acc {
            bufs: [Vec<Vec<u8>>; 4],
            bytes: usize,
            files: Vec<(u8, PathBuf)>,
            done: u64,
        }
        let acc = Mutex::new(Acc { bufs: Default::default(), bytes: 0, files: std::mem::take(runs), done: 0 });
        let push = |acc: &Mutex<Acc>, mut local: [Vec<Vec<u8>>; 4], bytes: usize, blocks: u64| -> Result<()> {
            let mut a = acc.lock().unwrap();
            for i in 0..4 {
                a.bufs[i].append(&mut local[i]);
            }
            a.bytes += bytes;
            a.done += blocks;
            if a.bytes >= RUN_BYTES {
                let Acc { bufs, files, .. } = &mut *a;
                flush_runs(c, "blocks", tmp, bufs, files)?;
                a.bytes = 0;
            }
            Ok(())
        };
        let next_h = std::sync::atomic::AtomicU32::new(from_h);
        let span = upto.saturating_sub(from_h) as u64 + 1;
        self.set_step(c, 0, 0, span, "blocks", 1);
        let failed: Mutex<Option<arcade_store::StoreError>> = Mutex::new(None);
        const SPAN: u32 = 500;
        let threads = crate::cpushare::threads(crate::cpushare::all_cores().min(8));
        // The block each thread is reading now (0 = between spans), shown in the progress note.
        let at: Vec<std::sync::atomic::AtomicU32> = (0..threads).map(|_| std::sync::atomic::AtomicU32::new(0)).collect();
        let work = |slot: usize| -> Result<()> {
            loop {
                if stop.load(Ordering::Relaxed) || failed.lock().unwrap().is_some() {
                    return Ok(());
                }
                crate::cpushare::pace();
                let from = next_h.fetch_add(SPAN, Ordering::Relaxed);
                if from > upto {
                    return Ok(());
                }
                let to = (from + SPAN - 1).min(upto);
                let mut local: [Vec<Vec<u8>>; 4] = Default::default();
                let mut bytes = 0usize;
                self.store(c).read(|r| {
                    for h in from..=to {
                        at[slot].store(h, Ordering::Relaxed);
                        let t0 = std::time::Instant::now();
                        let (mut n_tx, mut n_in, mut prev_bytes) = (0usize, 0usize, 0usize);
                        let Some(hv) = r.get(HEIGHT, &k_height(c, h))? else { continue };
                        let b = be_u32(&hv, 32);
                        for (k, raw) in r.scan_prefix(BLOCK_TX, &k_block(c, b))? {
                            if crate::db::is_pruned(&raw) {
                                return Err(arcade_store::StoreError::Other(format!("block {h}'s transactions are not stored here (Shared storage)")));
                            }
                            let p = be_u32(&k, k.len() - 4);
                            let tx = arcade_chain::Tx::parse_with(&raw, &params.format).map_err(|e| arcade_store::StoreError::Other(e.to_string()))?;
                            n_tx += 1;
                            n_in += tx.inputs.len();
                            let t12 = tx.txid.t12();
                            let mut add = |i: usize, key: Vec<u8>, val: &[u8]| {
                                let r = record(&key, val);
                                bytes += r.len() + 24;
                                local[i].push(r);
                            };
                            if !tx.is_coinbase() {
                                for (vin, inp) in tx.inputs.iter().enumerate() {
                                    let Some((pb, pp)) = crate::db::locate(r, params, &inp.prevout.txid)? else {
                                        return Err(arcade_store::StoreError::Other(format!("block {h}: a spent coin's transaction is missing")));
                                    };
                                    let fraw = r.get(BLOCK_TX, &k_block_tx(c, pb, pp))?.ok_or(arcade_store::StoreError::Other("a spent coin's transaction is missing".into()))?;
                                    if crate::db::is_pruned(&fraw) {
                                        return Err(arcade_store::StoreError::Other(format!("block {h}: a spent coin's transaction is not stored here (Shared storage)")));
                                    }
                                    prev_bytes += fraw.len();
                                    let Some((out_value, out_script)) = arcade_chain::Tx::output_at(&fraw, &params.format, inp.prevout.vout).map_err(|e| arcade_store::StoreError::Other(e.to_string()))? else { continue };
                                    let sid = script_id(out_script);
                                    let mut sp = b.to_be_bytes().to_vec();
                                    sp.extend_from_slice(&p.to_be_bytes());
                                    sp.extend_from_slice(&(vin as u32).to_be_bytes());
                                    add(1, k_pos(c, pb, pp, inp.prevout.vout), &sp);
                                    add(0, k_hist(c, &sid, h, &t12), &hist_val(0, out_value));
                                }
                            }
                            for out in &tx.outputs {
                                if crate::db::is_unspendable(out.value, &out.script_pubkey) {
                                    continue;
                                }
                                add(0, k_hist(c, &script_id(&out.script_pubkey), h, &t12), &hist_val(out.value, 0));
                            }
                        }
                        let took = t0.elapsed();
                        if took > std::time::Duration::from_secs(2) {
                            eprintln!("addrbuild: block {h} took {:.1}s: {n_tx} txs, {n_in} inputs, {:.1} MB of spent coins' transactions parsed", took.as_secs_f64(), prev_bytes as f64 / 1e6);
                        }
                    }
                    Ok(())
                })?;
                at[slot].store(0, Ordering::Relaxed);
                push(&acc, local, bytes, (to - from + 1) as u64)?;
            }
        };
        let mut last_note = std::time::Instant::now();
        std::thread::scope(|sc| {
            let (work, failed) = (&work, &failed);
            let hs: Vec<_> = (0..threads).map(|i| sc.spawn(move || if let Err(e) = work(i) { *failed.lock().unwrap() = Some(e) })).collect();
            while hs.iter().any(|h| !h.is_finished()) {
                std::thread::sleep(std::time::Duration::from_millis(200));
                if last_note.elapsed() > std::time::Duration::from_secs(2) {
                    let done = acc.lock().unwrap().done;
                    // Step 1's bar (chain status shows the bars, not this note, while a build runs).
                    self.set_step(c, 0, done.min(span), span, "blocks", 1);
                    let now: Vec<String> = at.iter().map(|a| a.load(Ordering::Relaxed)).filter(|h| *h > 0).map(|h| h.to_string()).collect();
                    note(format!("building addresses: step 1 of 4, reading the stored blocks (block {} of {upto}; threads at {})", done.min(upto as u64), now.join(", ")));
                    last_note = std::time::Instant::now();
                }
            }
        });
        if let Some(e) = failed.lock().unwrap().take() {
            let a = acc.into_inner().unwrap();
            *runs = a.files;
            return Err(e);
        }
        if stop.load(Ordering::Relaxed) {
            *runs = acc.into_inner().unwrap().files;
            return Ok(false);
        }
        // Address coins: the coins still unspent that were made up to `upto` (from COINS_FROM when fetched files
        // hold the rows below from_h: their coins have none yet).
        let coins_from = self.store(c).read(|r| r.get(STATE, &k_state(c, COINS_FROM)))?.map(|v| be_u32(&v, 0)).unwrap_or(from_h).min(from_h);
        let mut a = acc.into_inner().unwrap();
        let pre = k_chain(c);
        let mut after: Option<Vec<u8>> = None;
        loop {
            if stop.load(Ordering::Relaxed) {
                *runs = a.files;
                return Ok(false);
            }
            let page = self.store(c).read(|r| {
                let rows = r.scan_after(OUTPUTS, &pre, after.as_deref(), 50_000)?;
                let mut out = Vec::new();
                for (k, v) in &rows {
                    let height = u32::from_le_bytes(v[8..12].try_into().unwrap());
                    // Coins older than from_h have their address rows already (unless fetched files hold them).
                    if height > upto || height < coins_from {
                        continue;
                    }
                    let (b, p, vout) = (be_u32(k, 2), be_u32(k, 6), be_u32(k, 10));
                    let Some(coin) = crate::db::coin_at(r, params, b, p, vout)? else { continue };
                    let mut val = coin.value.to_le_bytes().to_vec();
                    val.extend_from_slice(&coin.height.to_le_bytes());
                    out.push(record(&k_by_script(c, &script_id(&coin.script), b, p, vout), &val));
                }
                Ok((rows.last().map(|(k, _)| k.clone()), out))
            })?;
            let (last, recs) = page;
            for r in recs {
                a.bytes += r.len() + 24;
                a.bufs[2].push(r);
            }
            if a.bytes >= RUN_BYTES {
                let Acc { bufs, files, .. } = &mut a;
                flush_runs(c, "blocks", tmp, bufs, files)?;
                a.bytes = 0;
            }
            match last {
                Some(k) => after = Some(k),
                None => break,
            }
            note("building addresses: step 1 of 4, reading the unspent coins".into());
        }
        let Acc { mut bufs, mut files, .. } = a;
        flush_runs(c, "blocks", tmp, &mut bufs, &mut files)?;
        *runs = files;
        self.set_step(c, 0, span, span, "blocks", 2);
        Ok(true)
    }

    /// Step 1: the log up to `res.upto`, as sorted run files per kind. Each time run files are
    /// written, the record (files, log position, counts) is saved, so a restart goes on from
    /// there. False when stopped.
    fn cut_runs(&self, c: u16, res: &mut Resume, tmp: &Path, stop: &AtomicBool, note: Note) -> Result<bool> {
        use std::sync::atomic::AtomicU32;
        // Reading ahead: libmdbx turns the kernel's read-ahead off, so one reader takes the log
        // a 4 KB page at a time (a few MB/s on Bitcoin's 1 TB log). A few threads read the
        // blocks just ahead of the cut (bounded, so what they bring in is still cached when the
        // cut gets there); the cut then finds its pages in memory. They only read.
        let pre = k_chain(c);
        let start = res.after.as_ref().map(|k| be_u32(k, 2)).unwrap_or(0);
        let at = AtomicU32::new(start);
        let next = AtomicU32::new(start);
        let done = AtomicBool::new(false);
        let upto = res.upto;
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).clamp(1, 8);
        std::thread::scope(|sc| {
            for _ in 0..threads {
                sc.spawn(|| {
                    while !done.load(Ordering::Relaxed) && !stop.load(Ordering::Relaxed) {
                        let h = next.fetch_add(AHEAD_SPAN, Ordering::Relaxed);
                        if h > upto {
                            return;
                        }
                        while h > at.load(Ordering::Relaxed).saturating_add(AHEAD_MAX) {
                            if done.load(Ordering::Relaxed) || stop.load(Ordering::Relaxed) {
                                return;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(20));
                        }
                        let mut from = pre.clone();
                        from.extend_from_slice(&h.to_be_bytes());
                        let mut after: Option<Vec<u8>> = None;
                        loop {
                            let key = after.clone().unwrap_or_else(|| from.clone());
                            let Ok(page) = self.store(c).read(|r| r.scan_after(ADDR_LOG, &pre, Some(&key), LOG_PAGE)) else { break };
                            match page.last() {
                                Some((k, _)) if be_u32(k, 2) < h.saturating_add(AHEAD_SPAN) => after = Some(k.clone()),
                                _ => break,
                            }
                        }
                    }
                });
            }
            let r = self.cut_runs_inner(c, res, tmp, stop, note, &at);
            done.store(true, Ordering::Relaxed);
            r
        })
    }

    fn cut_runs_inner(&self, c: u16, res: &mut Resume, tmp: &Path, stop: &AtomicBool, note: Note, at: &std::sync::atomic::AtomicU32) -> Result<bool> {
        let pre = k_chain(c);
        let upto = res.upto;
        if res.after.is_none() && res.rows == 0 {
            res.first = self.store(c).read(|r| r.scan_prefix_limit(ADDR_LOG, &pre, 1))?.first().map(|(k, _)| be_u32(k, 2)).unwrap_or(0);
        }
        let first = res.first;
        let total = upto.saturating_sub(first) as u64 + 1;
        let mut bufs: [Vec<Vec<u8>>; 4] = Default::default();
        let mut bytes = 0usize;
        let mut after: Option<Vec<u8>> = res.after.clone();
        let save = |res: &Resume| self.wstore(c)?.write(|w| w.put(STATE, &k_state(c, RUNS_STATE), &res.encode()));
        loop {
            if stop.load(Ordering::Relaxed) {
                return Ok(false);
            }
            let page = self.store(c).read(|r| r.scan_after(ADDR_LOG, &pre, after.as_deref(), LOG_PAGE))?;
            let Some((last, _)) = page.last() else { break };
            after = Some(last.clone());
            let mut past = false;
            for (k, v) in &page {
                if be_u32(k, 2) > upto {
                    past = true;
                    break;
                }
                res.log_rows += 1;
                // Address coins logged by older versions: made by the coin scan instead.
                if v[0] == COIN {
                    continue;
                }
                let Some(i) = KINDS.iter().position(|(kind, _)| *kind == v[0]) else { continue };
                bytes += v.len() + 24;
                bufs[i].push(v[1..].to_vec());
                res.counts[i] += 1;
                res.rows += 1;
            }
            let h = be_u32(after.as_ref().unwrap(), 2).min(upto);
            at.store(h, Ordering::Relaxed);
            self.set_step(c, 0, h.saturating_sub(first) as u64, total, "blocks", 1);
            note(format!("building addresses: step 1 of 6, sorting the log ({} rows, block {} of {upto})", res.rows, h.max(first)));
            if bytes >= RUN_BYTES {
                flush_runs(c, "log", tmp, &mut bufs, &mut res.files)?;
                bytes = 0;
                res.after = after.clone();
                save(res)?;
            }
            if past {
                break;
            }
        }
        flush_runs(c, "log", tmp, &mut bufs, &mut res.files)?;
        res.after = after;
        res.cut_done = true;
        save(res)?;
        self.set_step(c, 0, total, total, "blocks", 2);
        Ok(true)
    }

    /// Check the run files of the given kinds before their rows' only other copy goes: every
    /// file synced, rows in order, the checksum (fixed files), and per kind the row count step 1
    /// recorded. An error on any mismatch. False when stopped.
    fn verify_runs(&self, res: &Resume, runs: &[(u8, PathBuf)], kinds: &[usize], tmp: &Path, stop: &AtomicBool) -> Result<bool> {
        let all: Vec<(usize, PathBuf)> = kinds.iter().flat_map(|i| runs.iter().filter(move |(k, _)| *k == KINDS[*i].0).map(move |(_, p)| (*i, p.clone()))).collect();
        let next = std::sync::atomic::AtomicUsize::new(0);
        let rows: std::sync::Mutex<[u64; 4]> = std::sync::Mutex::new([0; 4]);
        let failed: std::sync::Mutex<Option<arcade_store::StoreError>> = std::sync::Mutex::new(None);
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).clamp(1, 8);
        std::thread::scope(|sc| {
            for _ in 0..threads {
                sc.spawn(|| loop {
                    if stop.load(Ordering::Relaxed) || failed.lock().unwrap().is_some() {
                        return;
                    }
                    let n = next.fetch_add(1, Ordering::Relaxed);
                    let Some((i, p)) = all.get(n) else { return };
                    let r = (|| -> Result<u64> {
                        // On disk for good (files from older versions weren't synced when written).
                        // Opened for writing: Windows refuses to flush a file opened read-only.
                        std::fs::OpenOptions::new().write(true).open(p).and_then(|f| f.sync_all()).map_err(io)?;
                        let mut rd = RunReader::open(p)?;
                        let (mut n, mut b) = (0u64, 0u64);
                        while rd.next(&mut b)?.is_some() {
                            n += 1;
                        }
                        Ok(n)
                    })();
                    match r {
                        Ok(n) => rows.lock().unwrap()[*i] += n,
                        Err(e) => *failed.lock().unwrap() = Some(e),
                    }
                });
            }
        });
        if let Some(e) = failed.into_inner().unwrap() {
            return Err(e);
        }
        if stop.load(Ordering::Relaxed) {
            return Ok(false);
        }
        if let Ok(d) = std::fs::File::open(tmp) {
            d.sync_all().map_err(io)?;
        }
        let rows = rows.into_inner().unwrap();
        // A build from the stored blocks counts its rows from file sizes (an estimate).
        if res.bf.is_none() {
            for i in kinds {
                if rows[*i] != res.counts[*i] {
                    return Err(arcade_store::StoreError::Other(format!(
                        "address build: the {} run files hold {} rows, step 1 recorded {}; the log is kept",
                        STEP_NAMES[i + 1], rows[*i], res.counts[*i]
                    )));
                }
            }
        }
        Ok(true)
    }

    /// After step 1 and the tx index: check every run file still to be written, then delete the
    /// build's log rows. The tables written next reuse the log's pages instead of growing the
    /// file (on Bitcoin the log is ~1 TB). From here on the run files are the only copy of those
    /// rows: LOG_CLEARED, set before the first row is deleted, stops a build that would otherwise
    /// start over from the log. The record says `logcleared` only once the deletion is done, so
    /// a deletion cut short goes on at the next start. False when stopped.
    fn clear_log_early(&self, c: u16, res: &mut Resume, runs: &[(u8, PathBuf)], tmp: &Path, stop: &AtomicBool, note: Note) -> Result<bool> {
        let pre = k_chain(c);
        let upto = res.upto;
        let marked = self.store(c).read(|r| r.get(STATE, &k_state(c, LOG_CLEARED)))?.is_some();
        if !marked {
            note("building addresses: checking the run files before the log is cleared".into());
            let todo: Vec<usize> = (0..3).filter(|i| !res.merged.contains(&KINDS[*i].0)).collect();
            if !self.verify_runs(res, runs, &todo, tmp, stop)? {
                return Ok(false);
            }
            let s = self.wstore(c)?;
            s.write(|w| w.put(STATE, &k_state(c, LOG_CLEARED), &upto.to_be_bytes()))?;
            s.sync()?;
        }
        note("building addresses: clearing the log (its rows are in the run files)".into());
        // The whole table at once when it holds only this chain's rows of this build (its own
        // file, nothing logged since): mdbx frees the pages without reading every row. Both
        // ends checked inside the write (another chain sharing the file, or the syncer, may have
        // logged a row). Should it fail, a batch at a time instead.
        let ours = |f: Option<Vec<u8>>, l: Option<Vec<u8>>| match (f, l) {
            (Some(f), Some(l)) => f.starts_with(&pre) && l.starts_with(&pre) && be_u32(&l, 2) <= upto,
            _ => true,
        };
        let cleared = self
            .wstore(c)?
            .write(|w| {
                let first = w.scan_prefix_limit(ADDR_LOG, b"", 1)?.into_iter().next().map(|(k, _)| k);
                let last = w.last_with_prefix(ADDR_LOG, b"")?.map(|(k, _)| k);
                if !ours(first, last) {
                    return Ok(false);
                }
                w.clear(ADDR_LOG).map(|_| true)
            })
            .unwrap_or_else(|e| {
                eprintln!("addrbuild: clearing the log at once failed ({e}); a batch at a time");
                false
            });
        if !cleared && !self.delete_log_upto(c, upto, stop)? {
            return Ok(false);
        }
        // No tx row waits in the log any more (the tx index was written first): protocol index
        // walks needn't wait for the rest of the build.
        self.wstore(c)?.write(|w| {
            let left = w.scan_prefix_limit(ADDR_LOG, &pre, 1_000_000)?;
            if left.len() < 1_000_000 && !left.iter().any(|(_, v)| v.first() == Some(&TXROW)) {
                w.del(STATE, &k_state(c, TXS_PENDING))?;
            }
            Ok(())
        })?;
        res.log_cleared = true;
        self.save_resume(c, res, true)?;
        Ok(true)
    }

    /// Delete the log rows at heights <= upto, a batch per write. False when stopped.
    fn delete_log_upto(&self, c: u16, upto: u32, stop: &AtomicBool) -> Result<bool> {
        let pre = k_chain(c);
        loop {
            if stop.load(Ordering::Relaxed) {
                return Ok(false);
            }
            let more = self.wstore(c)?.write(|w| {
                let page = w.scan_prefix_limit(ADDR_LOG, &pre, 50_000)?;
                let mut n = 0;
                for (k, _) in &page {
                    if be_u32(k, 2) > upto {
                        break;
                    }
                    w.del(ADDR_LOG, k)?;
                    n += 1;
                }
                Ok(n > 0)
            })?;
            if !more {
                return Ok(true);
            }
        }
    }

    /// Save the build's record; `durable` also flushes the file to disk before returning (the
    /// chain file is SafeNoSync), for a record that must not come back older after a power cut.
    fn save_resume(&self, c: u16, res: &Resume, durable: bool) -> Result<()> {
        let s = self.wstore(c)?;
        s.write(|w| w.put(STATE, &k_state(c, RUNS_STATE), &res.encode()))?;
        if durable {
            s.sync()?;
        }
        Ok(())
    }

    /// After step 1: the address coins of the logged heights (first..=upto), from the coins
    /// still unspent, as run files. The log no longer carries them: most coins a catch-up makes
    /// are spent before it ends, and step 4 kept only those still unspent anyway. A coin made by
    /// a live block in that range has its row already; it is put again with the same bytes. A
    /// coin spent after it is read here is skipped at the write (step 4 checks the coin).
    /// Recorded as it goes (`coins_after`), so a restart goes on. False when stopped.
    fn coin_runs(&self, params: &ChainParams, res: &mut Resume, tmp: &Path, stop: &AtomicBool, note: Note) -> Result<bool> {
        let c = params.chain_no;
        // Nothing was logged (a build from the stored blocks only, whose step 1 made its coins),
        // or the coins were built from the log already by an older version.
        if res.log_rows == 0 || res.merged.contains(&COIN) {
            res.coins_done = true;
            res.coins_after = None;
            self.save_resume(c, res, false)?;
            return Ok(true);
        }
        // Coins still in the coin cache must be in the table the scan reads.
        self.flush_coins(c)?;
        let (lo, hi) = (res.first.max(1), res.upto);
        let pre = k_chain(c);
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).clamp(1, 8);
        let mut bufs: [Vec<Vec<u8>>; 4] = Default::default();
        let mut bytes = 0usize;
        let mut after = res.coins_after.clone();
        let mut seen = 0u64;
        loop {
            if stop.load(Ordering::Relaxed) {
                return Ok(false);
            }
            let page = self.store(c).read(|r| r.scan_after(OUTPUTS, &pre, after.as_deref(), LOG_PAGE))?;
            let Some((last, _)) = page.last() else { break };
            let last = last.clone();
            seen += page.len() as u64;
            // A coin's script may sit in its tx (segwit and taproot coins): one block read each,
            // so the page is decoded on several threads.
            let per = page.len().div_ceil(threads);
            let parts: Vec<Result<Vec<Vec<u8>>>> = std::thread::scope(|sc| {
                let hs: Vec<_> = page
                    .chunks(per)
                    .map(|part| {
                        sc.spawn(move || {
                            self.store(c).read(|r| {
                                let mut out = Vec::new();
                                for (k, v) in part {
                                    let height = u32::from_le_bytes(v[8..12].try_into().unwrap());
                                    if height < lo || height > hi {
                                        continue;
                                    }
                                    let (b, p, vout) = (be_u32(k, 2), be_u32(k, 6), be_u32(k, 10));
                                    let coin = crate::db::decode_coin(r, params, b, p, vout, v)?;
                                    let mut val = coin.value.to_le_bytes().to_vec();
                                    val.extend_from_slice(&coin.height.to_le_bytes());
                                    out.push(record(&k_by_script(c, &script_id(&coin.script), b, p, vout), &val));
                                }
                                Ok(out)
                            })
                        })
                    })
                    .collect();
                hs.into_iter().map(|h| h.join().unwrap_or_else(|_| Err(arcade_store::StoreError::Other("coin scan thread panicked".into())))).collect()
            });
            for part in parts {
                for r in part? {
                    bytes += r.len() + 24;
                    bufs[2].push(r);
                    res.counts[2] += 1;
                }
            }
            after = Some(last);
            if bytes >= RUN_BYTES {
                flush_runs(c, "coins", tmp, &mut bufs, &mut res.files)?;
                bytes = 0;
                res.coins_after = after.clone();
                self.save_resume(c, res, false)?;
            }
            note(format!("building addresses: step 1 of 6, the unspent coins of the logged blocks ({seen} coins read, {} kept)", res.counts[2]));
        }
        flush_runs(c, "coins", tmp, &mut bufs, &mut res.files)?;
        res.coins_after = None;
        res.coins_done = true;
        self.save_resume(c, res, false)?;
        Ok(true)
    }

    /// Steps 2-5: merge one kind's runs and write them in key order. Rows whose key is at or
    /// before `after` were written by an earlier start (a key is written only once all its
    /// rows are combined) and are skipped; `saved` records the last key written now and then.
    #[allow(clippy::too_many_arguments)]
    fn merge_into(
        &self,
        c: u16,
        step: usize,
        recs_total: u64,
        kind: u8,
        table: &str,
        files: &[&PathBuf],
        after: Option<&[u8]>,
        saved: &mut dyn FnMut(&[u8]) -> Result<()>,
        recs_out: &mut u64,
        stop: &AtomicBool,
        note: &mut dyn FnMut(String),
    ) -> Result<bool> {
        let mut recs_read = 0u64;
        let mut readers: Vec<RunReader> = files.iter().map(|p| RunReader::open(p)).collect::<Result<_>>()?;
        let total: u64 = files.iter().filter_map(|p| std::fs::metadata(p).ok()).map(|m| m.len()).sum();
        let mut read_bytes = 0u64;
        let next = |r: &mut RunReader, read_bytes: &mut u64| r.next(read_bytes);
        // Min-heap on (key, run): the smallest key next; equal keys come out together.
        let mut heap: BinaryHeap<std::cmp::Reverse<(Vec<u8>, usize, Vec<u8>)>> = BinaryHeap::new();
        for (i, r) in readers.iter_mut().enumerate() {
            if let Some(rec) = next(r, &mut read_bytes)? {
                heap.push(std::cmp::Reverse((key_of(&rec).to_vec(), i, rec)));
            }
        }
        let mut batch: Vec<Vec<u8>> = Vec::with_capacity(WRITE_ROWS);
        let mut cur: Option<Vec<u8>> = None;
        let mut written = 0u64;
        let mut writes = 0u32;
        while let Some(std::cmp::Reverse((key, i, rec))) = heap.pop() {
            recs_read += 1;
            if let Some(rec2) = next(&mut readers[i], &mut read_bytes)? {
                heap.push(std::cmp::Reverse((key_of(&rec2).to_vec(), i, rec2)));
            }
            // Written already (tx index rows aren't combined, so the last key may have more).
            if let Some(a) = after {
                if key.as_slice() < a || (key.as_slice() == a && kind != TXROW) {
                    if recs_read % (WRITE_ROWS as u64 * 10) == 0 {
                        let pct = if total > 0 { read_bytes * 100 / total } else { 100 };
                        self.set_step(c, step, recs_read.min(recs_total.max(recs_read)), recs_total.max(recs_read), "rows", 1);
                        note(format!("{} {pct}% (skipping rows written before the restart)", match kind { HIST => "address history", SPEND => "spends", TXROW => "transaction index", _ => "address coins" }));
                        if stop.load(Ordering::Relaxed) {
                            return Ok(false);
                        }
                    }
                    continue;
                }
            }
            cur = Some(match cur.take() {
                Some(prev) if key_of(&prev) == key.as_slice() && kind != TXROW => combine(kind, &prev, &rec),
                Some(prev) => {
                    batch.push(prev);
                    rec
                }
                None => rec,
            });
            if batch.len() >= WRITE_ROWS {
                if stop.load(Ordering::Relaxed) {
                    return Ok(false);
                }
                written += self.write_batch(c, kind, table, &batch)?;
                writes += 1;
                if writes.is_multiple_of(SAVE_EVERY) {
                    saved(key_of(batch.last().unwrap()))?;
                }
                batch.clear();
                let pct = if total > 0 { read_bytes * 100 / total } else { 100 };
                self.set_step(c, step, recs_read.min(recs_total.max(recs_read)), recs_total.max(recs_read), "rows", 1);
                note(format!("{} {pct}% ({written} rows)", match kind { HIST => "address history", SPEND => "spends", TXROW => "transaction index", _ => "address coins" }));
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        if let Some(prev) = cur {
            batch.push(prev);
        }
        self.write_batch(c, kind, table, &batch)?;
        *recs_out = recs_read;
        Ok(true)
    }

    fn write_batch(&self, c: u16, kind: u8, table: &str, batch: &[Vec<u8>]) -> Result<u64> {
        if batch.is_empty() {
            return Ok(0);
        }
        // An address coin is kept only while the coin is unspent: C|SID(21)|B|P|vout -> C|B|P|vout.
        let coin_key = |k: &[u8]| -> Vec<u8> {
            let mut o = k[..2].to_vec();
            o.extend_from_slice(&k[23..]);
            o
        };
        if kind == COIN {
            // Fault the coins in from several threads first (the database may not fit in memory).
            let threads = crate::cpushare::threads(crate::cpushare::all_cores().min(8));
            let per = batch.len().div_ceil(threads);
            std::thread::scope(|sc| {
                for part in batch.chunks(per) {
                    sc.spawn(move || {
                        let _ = self.store(c).read(|r| {
                            for rec in part {
                                let _ = r.get(OUTPUTS, &coin_key(key_of(rec)));
                            }
                            Ok(())
                        });
                    });
                }
            });
        }
        self.wstore(c)?.write(|w| {
            let mut n = 0;
            for rec in batch {
                let k = key_of(rec);
                if kind == COIN && w.get(OUTPUTS, &coin_key(k))?.is_none() {
                    continue;
                }
                w.put(table, k, val_of(rec))?;
                n += 1;
            }
            Ok(n)
        })
    }

    /// Delete the built log rows; the chain is done when none are left.
    fn clear_log(&self, c: u16, upto: u32, log_rows: u64, stop: &AtomicBool) -> Result<bool> {
        let pre = k_chain(c);
        let mut cleared = 0u64;
        loop {
            self.set_step(c, 5, cleared.min(log_rows.max(cleared)), log_rows.max(cleared), "rows", 1);
            if stop.load(Ordering::Relaxed) {
                return Ok(false);
            }
            let left = self.store(c).write(|w| {
                let page = w.scan_prefix_limit(ADDR_LOG, &pre, 50_000)?;
                let mut n = 0;
                for (k, _) in &page {
                    if be_u32(k, 2) > upto {
                        break;
                    }
                    w.del(ADDR_LOG, k)?;
                    n += 1;
                }
                cleared += n;
                if n == 0 {
                    if page.is_empty() {
                        w.del(STATE, &k_state(c, PENDING))?;
                        w.del(STATE, &k_state(c, TXS_PENDING))?;
                        // Every tx row is in TXS now: the runs go (txruns).
                        crate::txruns::drop_all(w, c)?;
                    }
                    return Ok(false);
                }
                Ok(true)
            })?;
            if !left {
                return Ok(true);
            }
        }
    }
}

// ---------------- run files ----------------
//
// Fixed (written now): "ARUN" | version 2 | kind | klen u16 | vlen u16 | 0u16, then every row as
// key | value (all the same length), then rows u64 | checksum u64 (all BE). The reader checks
// the length, the row count and the checksum, so a short or damaged file is an error, never
// a silently shorter run. Older files (u32 length | klen u16 | key | value per row, no footer)
// are still read, so a build begun by an older version goes on.

const RUN_MAGIC: &[u8; 4] = b"ARUN";
const RUN_HEAD: u64 = 12;
const RUN_FOOT: u64 = 16;

/// The checksum of a fixed run: FNV-1a over each row, folded in order.
fn run_sum(sum: u64, row: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in row {
        h = (h ^ *b as u64).wrapping_mul(0x0100_0000_01b3);
    }
    sum.rotate_left(5) ^ h
}

#[cfg(test)]
thread_local! {
    /// Tests: write run files the way older versions did.
    pub(crate) static LEGACY_RUNS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Sort each kind's rows and write them as one run file each (synced to disk).
fn flush_runs(c: u16, from: &str, tmp: &Path, bufs: &mut [Vec<Vec<u8>>; 4], runs: &mut Vec<(u8, PathBuf)>) -> Result<()> {
    let mut wrote = false;
    for (i, (kind, _)) in KINDS.iter().enumerate() {
        let b = &mut bufs[i];
        if b.is_empty() {
            continue;
        }
        b.sort_unstable_by(|x, y| key_of(x).cmp(key_of(y)));
        // A fresh name: files leave the record as kinds are written, so the count can repeat a
        // number a listed file still has.
        let mut n = runs.len();
        let (path, file) = loop {
            let path = tmp.join(format!("addr-{c}-{from}-{}-{n}.run", *kind as char));
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(f) => break (path, f),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
                Err(e) => return Err(io(e)),
            }
        };
        let mut f = BufWriter::with_capacity(1 << 20, file);
        let klen = key_of(&b[0]).len();
        let rlen = b[0].len();
        let fixed = b.iter().all(|r| r.len() == rlen && key_of(r).len() == klen);
        #[cfg(test)]
        let fixed = fixed && !LEGACY_RUNS.with(|l| l.get());
        if fixed {
            let mut head = RUN_MAGIC.to_vec();
            head.extend_from_slice(&[2, *kind]);
            head.extend_from_slice(&(klen as u16).to_be_bytes());
            head.extend_from_slice(&((rlen - 2 - klen) as u16).to_be_bytes());
            head.extend_from_slice(&[0, 0]);
            f.write_all(&head).map_err(io)?;
            let (mut rows, mut sum) = (0u64, 0u64);
            for r in b.drain(..) {
                f.write_all(&r[2..]).map_err(io)?;
                sum = run_sum(sum, &r[2..]);
                rows += 1;
            }
            f.write_all(&rows.to_be_bytes()).map_err(io)?;
            f.write_all(&sum.to_be_bytes()).map_err(io)?;
        } else {
            for r in b.drain(..) {
                f.write_all(&(r.len() as u32).to_be_bytes()).map_err(io)?;
                f.write_all(&r).map_err(io)?;
            }
        }
        f.flush().map_err(io)?;
        f.get_ref().sync_all().map_err(io)?;
        runs.push((*kind, path));
        wrote = true;
    }
    if wrote {
        // The new names too, before the record lists them.
        if let Ok(d) = std::fs::File::open(tmp) {
            let _ = d.sync_all();
        }
    }
    Ok(())
}

/// Reads one run file's rows in order, as records (klen u16 | key | value).
struct RunReader {
    r: BufReader<std::fs::File>,
    path: PathBuf,
    /// Fixed format: (klen, vlen, rows left, rows in all, checksum so far).
    fixed: Option<(usize, usize, u64, u64, u64)>,
    /// Read to the end (and, fixed, the footer checked).
    done: bool,
    /// The last key read: a run is sorted, so a key below it means a damaged file.
    last: Vec<u8>,
}

impl RunReader {
    fn open(path: &Path) -> Result<RunReader> {
        let file = std::fs::File::open(path).map_err(io)?;
        let size = file.metadata().map_err(io)?.len();
        let mut r = BufReader::with_capacity(1 << 20, file);
        let bad = |why: &str| arcade_store::StoreError::Other(format!("run file {}: {why}", path.display()));
        let mut head = [0u8; RUN_HEAD as usize];
        let fixed = if size >= RUN_HEAD + RUN_FOOT && {
            r.read_exact(&mut head[..4]).map_err(io)?;
            &head[..4] == RUN_MAGIC
        } {
            r.read_exact(&mut head[4..]).map_err(io)?;
            if head[4] != 2 {
                return Err(bad("unknown version"));
            }
            let klen = u16::from_be_bytes([head[6], head[7]]) as usize;
            let vlen = u16::from_be_bytes([head[8], head[9]]) as usize;
            let body = size - RUN_HEAD - RUN_FOOT;
            if klen + vlen == 0 || !body.is_multiple_of((klen + vlen) as u64) {
                return Err(bad("length is not a whole number of rows (cut short?)"));
            }
            let rows = body / (klen + vlen) as u64;
            Some((klen, vlen, rows, rows, 0))
        } else {
            // An older file: from its start again.
            use std::io::Seek;
            r.seek(std::io::SeekFrom::Start(0)).map_err(io)?;
            None
        };
        Ok(RunReader { r, path: path.to_path_buf(), fixed, done: false, last: Vec::new() })
    }

    /// The next row, or None at the end. `read` counts the file bytes taken.
    fn next(&mut self, read: &mut u64) -> Result<Option<Vec<u8>>> {
        let rec = self.next_raw(read)?;
        if let Some(r) = &rec {
            let k = key_of(r);
            if k < self.last.as_slice() {
                return Err(arcade_store::StoreError::Other(format!("run file {}: rows out of order (damaged)", self.path.display())));
            }
            self.last.clear();
            self.last.extend_from_slice(k);
        }
        Ok(rec)
    }

    fn next_raw(&mut self, read: &mut u64) -> Result<Option<Vec<u8>>> {
        if self.done {
            return Ok(None);
        }
        let Some((klen, vlen, left, rows, sum)) = self.fixed.as_mut() else {
            let mut n = [0u8; 4];
            match self.r.read_exact(&mut n) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    self.done = true;
                    return Ok(None);
                }
                Err(e) => return Err(io(e)),
            }
            let mut rec = vec![0u8; u32::from_be_bytes(n) as usize];
            self.r.read_exact(&mut rec).map_err(io)?;
            *read += 4 + rec.len() as u64;
            if rec.len() < 2 || 2 + u16::from_be_bytes([rec[0], rec[1]]) as usize > rec.len() {
                return Err(arcade_store::StoreError::Other(format!("run file {}: a row too short (damaged)", self.path.display())));
            }
            return Ok(Some(rec));
        };
        if *left == 0 {
            let mut foot = [0u8; RUN_FOOT as usize];
            self.r.read_exact(&mut foot).map_err(io)?;
            let (n, s) = (u64::from_be_bytes(foot[..8].try_into().unwrap()), u64::from_be_bytes(foot[8..].try_into().unwrap()));
            if n != *rows || s != *sum {
                return Err(arcade_store::StoreError::Other(format!("run file {}: row count or checksum does not match (damaged)", self.path.display())));
            }
            self.done = true;
            return Ok(None);
        }
        let mut rec = vec![0u8; 2 + *klen + *vlen];
        rec[..2].copy_from_slice(&(*klen as u16).to_be_bytes());
        self.r.read_exact(&mut rec[2..]).map_err(io)?;
        *sum = run_sum(*sum, &rec[2..]);
        *left -= 1;
        *read += (*klen + *vlen) as u64;
        Ok(Some(rec))
    }
}

fn io(e: std::io::Error) -> arcade_store::StoreError {
    arcade_store::StoreError::Other(e.to_string())
}
