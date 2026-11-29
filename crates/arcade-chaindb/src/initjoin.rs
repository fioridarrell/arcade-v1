//! The init build's coin set and rules check past the coin set's memory budget, by sorted runs
//! instead of a tx index lookup per input (docs/INITSYNC.md "Speed", docs/INDEXINIT.md §2).
//!
//! The one pass (crate::initpass) keeps the coin set in memory while it fits its budget
//! (`ARCADE_INIT_COINS_MB`). Past it, the older way looked every input's coin up in the tx index:
//! once for the coin set (`DiskReplay`) and once more for the rules check (`rules::replay`), a
//! random read or two per input, which on a spinning disk is days for a big chain. Here:
//!
//! 1. **emit** (in the one pass, on its replay thread, from the block where the budget was
//!    passed): the coins in memory at that block, then every later output and every later
//!    spend, go into one sorted run set keyed by the outpoint (txid, vout), then the place it
//!    happens (height, position), spends before outputs at the same place. The memory is given
//!    back as the coins are written out.
//! 2. **join**: one merge over those runs. Per outpoint, in place order: an output becomes the
//!    outpoint's coin (a copy made again, BIP30, takes over: the older copy, if unspent, stays in
//!    the coin set and nothing spends it, as the one pass and the steps keep it); a spend takes
//!    the coin if it has not been taken. A spend with nothing to take (an output never made,
//!    made later, or spent already) counts as missing and the build refuses the blocks, as
//!    before. Every coin nothing took goes to the coin set's runs (keyed as OUTPUTS rows), every
//!    spend that found its coin to the rules' runs keyed by the spender (height, position,
//!    input).
//! 3. **rules**: a second pass over the blocks from where the rules check stopped (the same
//!    readers and checkers as the one pass), each block's spent coins read in order from the
//!    rules' runs. A block with an input that found no coin is checked the older way once the tx
//!    index is there (as the one pass does), so the build answers a broken chain as before.
//!
//! Every read is sequential: the blocks in height order, run files written and merged. The
//! result is the coin set and the rules report the older way gives (tested), with the one pass's
//! two differences: a txid made twice spends the later copy made before the spend, and a txid is
//! matched in full, not by its tx index prefix.
//!
//! Scratch: about 90 bytes per output and 55 per input from the block where the budget was
//! passed (the join's runs), 60 more per input for the rules' runs, and the coin set's rows.

use crate::coreimport::{Note, Sorted, Sorter};
use crate::db::encode_coin;
use crate::schema::k_pos;
use arcade_chain::Block;
use arcade_store::key::be_u32;
use arcade_store::{Result, StoreError};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// Rows between checks for a stop, the pacers and progress notes.
const CHECK_EVERY: u64 = if cfg!(test) { 7 } else { 1 << 20 };

/// Kinds at the end of a join key: a spend sorts before an output made at the same place.
const SPEND: u8 = 0;
const OUTPUT: u8 = 1;

fn err(s: impl Into<String>) -> StoreError {
    StoreError::Other(s.into())
}

/// txid (32) | vout | height | position | kind.
fn join_key(txid: &[u8; 32], vout: u32, h: u32, p: u32, kind: u8) -> [u8; 45] {
    let mut k = [0u8; 45];
    k[..32].copy_from_slice(txid);
    k[32..36].copy_from_slice(&vout.to_be_bytes());
    k[36..40].copy_from_slice(&h.to_be_bytes());
    k[40..44].copy_from_slice(&p.to_be_bytes());
    k[44] = kind;
    k
}

/// A spender's place: height | position | input.
fn spent_key(h: u32, p: u32, i: u32) -> [u8; 12] {
    let mut k = [0u8; 12];
    k[..4].copy_from_slice(&h.to_be_bytes());
    k[4..8].copy_from_slice(&p.to_be_bytes());
    k[8..].copy_from_slice(&i.to_be_bytes());
    k
}

/// The coin set and the spends from the block where the one pass passed its budget, in sorted
/// runs (step 1).
pub(crate) struct Emit {
    c: u16,
    /// The block whose coins were in memory when the budget was passed: spends and outputs
    /// after it are emitted.
    pub at: u32,
    join: Sorter,
    coins: Sorter,
    coins_n: u64,
    pub outputs: u64,
    pub spends: u64,
}

impl Emit {
    pub(crate) fn new(tmp: &Path, c: u16, at: u32) -> Result<Emit> {
        Ok(Emit { c, at, join: Sorter::new(tmp, &format!("join-{c}"))?, coins: Sorter::new(tmp, &format!("jcoins-{c}"))?, coins_n: 0, outputs: 0, spends: 0 })
    }

    /// An output that may be spent: made at height `h`, position `p` of block number `b`;
    /// `coin` = value (LE) | height (LE) | coinbase | script (initpass's full coin); `hogex`:
    /// its transaction is a Litecoin HogEx (its outputs after the first are peg-outs).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn output(&mut self, txid: &[u8; 32], vout: u32, h: u32, b: u32, p: u32, hogex: bool, coin: &[u8]) -> Result<()> {
        let mut v = Vec::with_capacity(5 + coin.len());
        v.extend_from_slice(&b.to_be_bytes());
        v.push(hogex as u8);
        v.extend_from_slice(coin);
        self.outputs += 1;
        self.join.push(&join_key(txid, vout, h, p, OUTPUT), &v)
    }

    /// Input `i` of the transaction at height `h`, position `p`, spending (txid, vout).
    pub(crate) fn spend(&mut self, txid: &[u8; 32], vout: u32, h: u32, p: u32, i: u32) -> Result<()> {
        self.spends += 1;
        self.join.push(&join_key(txid, vout, h, p, SPEND), &i.to_be_bytes())
    }

    /// A coin nothing can spend any more (an older copy of a txid made again, still unspent):
    /// straight into the coin set.
    pub(crate) fn kept(&mut self, b: u32, p: u32, vout: u32, coin: &[u8]) -> Result<()> {
        self.coins_n += 1;
        self.coins.push(&k_pos(self.c, b, p, vout), &row_of(coin))
    }

    /// Step 2: the merge. `rules_from`: spends from this height on go to the rules' runs (None:
    /// no rules check wanted).
    pub(crate) fn join(self, rules_from: Option<u32>, tmp: &Path, stop: &AtomicBool, note: Note) -> Result<Joined> {
        let Emit { c, join, mut coins, coins_n, outputs, spends, .. } = self;
        let total = outputs + spends;
        let mut s = join.finish()?;
        let mut spent = match rules_from {
            Some(_) => Some(Sorter::new(tmp, &format!("jspent-{c}"))?),
            None => None,
        };
        let mut out = Joined { coins_n, ..Default::default() };
        // The outpoint's coin now: (key, value, taken).
        let mut cur: Option<(Vec<u8>, Vec<u8>, bool)> = None;
        let mut keep = |cur: Option<(Vec<u8>, Vec<u8>, bool)>, out: &mut Joined| -> Result<()> {
            if let Some((k, v, false)) = cur {
                out.coins_n += 1;
                coins.push(&k_pos(c, be_u32(&v, 0), be_u32(&k, 40), be_u32(&k, 32)), &row_of(&v[5..]))?;
            }
            Ok(())
        };
        let mut rows = 0u64;
        while let Some((k, v)) = s.next_kv()? {
            rows += 1;
            if rows.is_multiple_of(CHECK_EVERY) {
                if stop.load(Ordering::Relaxed) {
                    return Err(err("stopped"));
                }
                crate::cpushare::pace();
                crate::pace::wait(c);
                note(format!("joining the spends to their coins in sorted runs: {rows} of {total} rows"));
            }
            if k.len() != 45 {
                return Err(err("a join run row has the wrong size"));
            }
            if cur.as_ref().is_some_and(|(ck, _, _)| ck[..36] != k[..36]) {
                keep(cur.take(), &mut out)?;
            }
            if k[44] == OUTPUT {
                // A copy made again takes over; the older one, if unspent, stays as it is.
                keep(cur.take(), &mut out)?;
                cur = Some((k, v, false));
                continue;
            }
            let (h, p, i) = (be_u32(&k, 36), be_u32(&k, 40), be_u32(&v, 0));
            let wanted = rules_from.is_some_and(|f| h >= f);
            match cur.as_mut() {
                Some((ck, cv, taken)) if !*taken => {
                    *taken = true;
                    out.matched += 1;
                    if let (true, Some(sp)) = (wanted, spent.as_mut()) {
                        let pegout = cv[4] != 0 && be_u32(ck, 32) > 0;
                        let mut x = Vec::with_capacity(cv.len() - 4);
                        x.push(pegout as u8);
                        x.extend_from_slice(&cv[5..]);
                        sp.push(&spent_key(h, p, i), &x)?;
                    }
                }
                _ => {
                    out.missing += 1;
                    if wanted {
                        out.lacks.insert(h);
                    }
                }
            }
        }
        keep(cur.take(), &mut out)?;
        drop(s);
        note(format!("joined {} spends to their coins in sorted runs; {} coins kept", out.matched, out.coins_n));
        out.coins = Some(coins.finish()?);
        if let Some(sp) = spent {
            out.feed = Some(Feed::new(sp.finish()?, std::mem::take(&mut out.lacks))?);
        }
        Ok(out)
    }
}

/// An OUTPUTS row's value from initpass's full coin.
fn row_of(coin: &[u8]) -> Vec<u8> {
    encode_coin(u64::from_le_bytes(coin[0..8].try_into().unwrap()), u32::from_le_bytes(coin[8..12].try_into().unwrap()), coin[12] != 0, &coin[13..])
}

/// What the join gives.
#[derive(Default)]
pub(crate) struct Joined {
    /// The coin set nothing spent, as OUTPUTS rows in key order, and how many.
    pub coins: Option<Sorted>,
    pub coins_n: u64,
    /// Spends that found their coin (each one a tx index lookup or two the older way saved).
    pub matched: u64,
    /// Spends that found none (a broken chain).
    pub missing: u64,
    /// The rules' spent coins (when a rules check was wanted).
    pub feed: Option<Feed>,
    lacks: BTreeSet<u32>,
}

/// A block's spent coins, per transaction, per input: initpass's full coin and whether it is a
/// peg-out.
pub(crate) type BlockSpent = Vec<Vec<(Box<[u8]>, bool)>>;

/// Each block's spent coins for the rules check, in height order (step 3).
pub(crate) struct Feed {
    spent: Sorted,
    next: Option<(Vec<u8>, Vec<u8>)>,
    /// Heights with an input that found no coin: checked the older way.
    pub lacks: BTreeSet<u32>,
}

impl Feed {
    fn new(mut spent: Sorted, lacks: BTreeSet<u32>) -> Result<Feed> {
        let next = spent.next_kv()?;
        Ok(Feed { spent, next, lacks })
    }

    /// Block `h`'s spent coins. None: the block lacks a coin (checked the older way).
    pub(crate) fn take(&mut self, h: u32, blk: &Block) -> Result<Option<BlockSpent>> {
        if self.lacks.contains(&h) {
            while self.next.as_ref().is_some_and(|(k, _)| be_u32(k, 0) == h) {
                self.next = self.spent.next_kv()?;
            }
            return Ok(None);
        }
        let mut out = Vec::with_capacity(blk.txs.len());
        for (p, tx) in blk.txs.iter().enumerate() {
            let mut sv = Vec::new();
            if !tx.is_coinbase() {
                sv.reserve(tx.inputs.len());
                for i in 0..tx.inputs.len() {
                    let want = spent_key(h, p as u32, i as u32);
                    match self.next.take() {
                        Some((k, v)) if k == want => {
                            sv.push((v[1..].to_vec().into_boxed_slice(), v[0] != 0));
                            self.next = self.spent.next_kv()?;
                        }
                        _ => return Err(err(format!("the joined spent coins are out of step at block {h} (transaction {p}, input {i})"))),
                    }
                }
            }
            out.push(sv);
        }
        Ok(Some(out))
    }
}
