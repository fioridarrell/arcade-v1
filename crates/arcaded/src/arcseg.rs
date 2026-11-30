//! The ARCADE chain's catalog from this arcade's side (docs/ARCADECHAIN.md §2, §14.13, build
//! step 2b): storage items waiting for a block, shared over the mesh like transactions; the
//! segments this arcade cuts from the listed chains it keeps in full; and the catalog entries
//! and attestations it posts for them by itself.
//!
//! - **Items** wait here until a block holds them (or the chain can no longer take them). A
//!   writer puts the ones the next block can carry in it (`FixedHolders::fitting`). Every 30 s
//!   (and when there are new ones) each linked arcade on the chain is sent them all ("ac" frame
//!   op "it", the items one after another as blocks hold them).
//! - **Segments**: for a listed chain this arcade keeps in full, every complete range of
//!   heights (100 blocks below its tip, so a reorg of that chain can't move it) is measured
//!   once per family, and cut by the catalog's rule (segment::cut). Families: the blocks (0),
//!   and each index this arcade journals from its start (arcade_chaindb::journal; ord = 1).
//!   A segment's root is made from the blocks as the chain sends them, or from the journal
//!   records of those heights.
//! - **Posting**: with draw weight, this arcade offers the next segment of each such chain when
//!   nobody has, and attests every waiting entry whose root it made itself. It never stands
//!   behind two entries for the same heights (the catalog refuses that anyway).

use crate::node::Node;
use arcade_arc::block::{self, Attest, CatalogEntry, Item, RegCommit, RegProof};
use arcade_arc::registry::{self, Registry};
use arcade_arc::catalog::Catalog;
use arcade_arc::merkle::Hash;
use arcade_arc::params::{Net, RANGE};
use arcade_arc::segment::{self, Rooter, Span};
use arcade_chain::Reader;
use arcade_chain::params::ChainParams;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Most items kept waiting here.
const MAX_ITEMS: usize = 500;
/// Each peer is sent the waiting items this often (and when there are new ones).
/// Every waiting item goes to each peer again this often (new ones go at once): a peer that lost some (a link that
/// ended mid-send) gets them back.
const SEND_ALL_EVERY: Duration = Duration::from_secs(600);
/// A range is measured only this many blocks below its chain's tip.
const SETTLED: u32 = 100;

struct Pool {
    items: Vec<(Vec<u8>, Item)>,
    /// The items' hashes, for telling a new one from one kept (was a byte compare with every item, under this lock).
    keys: BTreeSet<Hash>,
    /// Bumped on every new item: a peer told an older number is sent what it hasn't had.
    version: u64,
    /// Per peer: the version it was last told, when it was last sent everything, and the items sent since.
    told: BTreeMap<String, Told>,
}

struct Told {
    version: u64,
    all_at: Instant,
    sent: HashSet<Hash>,
}

static POOL: Mutex<Pool> = Mutex::new(Pool { items: Vec::new(), keys: BTreeSet::new(), version: 0, told: BTreeMap::new() });

fn key(e: &[u8]) -> Hash {
    arcade_arc::merkle::leaf_hash(e)
}

fn encoded(item: &Item) -> Vec<u8> {
    let mut v = Vec::new();
    item.encode(&mut v);
    v
}

/// Keep `item` until a block holds it. Whether it was new.
pub fn add(item: Item) -> bool {
    let e = encoded(&item);
    let k = key(&e);
    let mut p = POOL.lock().unwrap();
    if p.keys.contains(&k) || p.items.len() >= MAX_ITEMS {
        return false;
    }
    p.keys.insert(k);
    p.items.push((e, item));
    p.version += 1;
    true
}

/// The waiting items, oldest first.
pub fn waiting() -> Vec<Item> {
    POOL.lock().unwrap().items.iter().map(|(_, i)| i.clone()).collect()
}

/// A block holds these, or the chain will never take them: they stop waiting.
pub fn forget(gone: &[Item]) {
    let gone: HashSet<Hash> = gone.iter().map(|i| key(&encoded(i))).collect();
    let mut p = POOL.lock().unwrap();
    p.items.retain(|(e, _)| !gone.contains(&key(e)));
    p.keys.retain(|k| !gone.contains(k));
}

/// The most item bytes in one "it" frame: under the mesh's 64 KB frame limit with room for the frame's head. One
/// blob of every waiting item went over it once the pool grew past 64 KB, and the link dropped it whole, so
/// arcades that don't write blocks never got their audit answers into one and were never paid.
pub const ITEMS_FRAME: usize = 48 * 1024;
/// Most bytes of waiting items one peer is sent in one turn of its link's loop (an item bigger than that goes alone).
const TURN_BYTES: usize = 2 * ITEMS_FRAME;

/// Items for a peer, when it is due them: all of them, one after another, cut into blobs of at most
/// ITEMS_FRAME bytes (an item is never split; one bigger than that goes alone). Empty when none are due.
pub fn due_for(peer: &str) -> Vec<Vec<u8>> {
    let mut p = POOL.lock().unwrap();
    if p.items.is_empty() {
        return Vec::new();
    }
    let v = p.version;
    let now = Instant::now();
    // What this peer hasn't had: new items since it was last told, and everything again every SEND_ALL_EVERY (2026-11-22:
    // the whole pool went to every peer every 30 s, megabytes on a slow link, and its thread sat in the writes until
    // the peer gave up on it; the GX10's links ended one after another).
    let all = match p.told.get(peer) {
        None => true,
        Some(t) if now.duration_since(t.all_at) >= SEND_ALL_EVERY => true,
        Some(t) if t.version == v => return Vec::new(),
        Some(_) => false,
    };
    let t = p.told.entry(peer.to_string()).or_insert_with(|| Told { version: v.wrapping_sub(1), all_at: now, sent: HashSet::new() });
    if all {
        t.all_at = now;
        t.sent.clear();
    }
    // At most TURN_BYTES in one turn of the link, the rest in its next turns (2026-11-29: after a restart the GX10 and
    // an overloaded Kiko each wrote their whole pool to the other on every new link before reading; both sat in their
    // writes for 10 s and more, the link timed out, and the next link began the same way, twice a minute for an hour).
    let mut picked: Vec<(Hash, Vec<u8>)> = Vec::new();
    let (mut bytes, mut more) = (0usize, false);
    {
        let sent = &p.told[peer].sent;
        for (e, _) in p.items.iter() {
            let k = key(e);
            if sent.contains(&k) {
                continue;
            }
            if !picked.is_empty() && bytes + e.len() > TURN_BYTES {
                more = true;
                break;
            }
            bytes += e.len();
            picked.push((k, e.clone()));
        }
    }
    let t = p.told.get_mut(peer).unwrap();
    // The peer is up to date only once nothing is left over: until then the next turn goes on from here.
    if !more {
        t.version = v;
    }
    t.sent.extend(picked.iter().map(|(k, _)| *k));
    let mut out: Vec<Vec<u8>> = Vec::new();
    for (_, e) in picked {
        match out.last_mut() {
            Some(last) if last.len() + e.len() <= ITEMS_FRAME => last.extend_from_slice(&e),
            _ => out.push(e),
        }
    }
    out
}

/// Items a peer sent: each kept when its signature is right (the chain checks the rest).
pub fn on_items(net: &Net, blob: &[u8]) -> usize {
    let mut r = Reader::new(blob);
    let mut n = 0;
    while !r.is_empty() {
        let Ok(item) = Item::decode(&mut r) else { break };
        let signed = match &item {
            Item::CatalogEntry(e) => block::verify(&e.poster, &e.message(net), &e.sig),
            Item::Attest(a) => block::verify(&a.attester, &a.message(net), &a.sig),
            // Checked by the chain (a commit's or a verdict's signature covers a block's id): a
            // writer carries only what the next block can.
            Item::RegCommit(_) | Item::RegProof(_) | Item::Verdict(_) | Item::AuditCommit(_) | Item::AuditOpening(_) | Item::Reaudit(_) => true,
            // Only a real proof of two blocks signed on one parent.
            Item::Equivocation(e) => e.proves(net),
            // Checked by the chain against its own source headers (§2.4).
            Item::BadHeader(_) | Item::BadCoins(_) | Item::BadOrd(_) => true,
            Item::TxChallenge(c) => block::verify(&c.challenger, &c.message(net), &c.sig),
            Item::TxAnswer(_) => true,
            Item::RevealDemand(d) => block::verify(&d.demander, &d.message(net), &d.sig),
            Item::RevealAnswer(_) => true,
        };
        if signed && add(item) {
            n += 1;
        }
    }
    n
}

// ---------------- segments ----------------

/// Per (chain, family): bytes of each complete range, from range 0 on, and the roots made
/// (first height -> (last, bytes, root)).
#[derive(Default)]
struct Cut {
    ranges: Vec<u64>,
    /// The range being measured, part way: (its next height, bytes so far). A round's measuring stops when its time is
    /// up, mid-range too, and the next round goes on from here.
    part: Option<(u64, u64)>,
    roots: BTreeMap<u64, (u64, u64, Hash)>,
}

static CUTS: Mutex<BTreeMap<(u16, u8), Cut>> = Mutex::new(BTreeMap::new());
/// Ranges were left to measure at the last round: the next comes soon.
static BUSY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn busy() -> bool {
    BUSY.load(std::sync::atomic::Ordering::Relaxed)
}

/// Block `h` of a kept chain as its segments hold it: a coin's as its network sends it; the
/// ARCADE chain's as the chain writes it (its stored copy has another shape).
pub fn block_bytes(node: &Node, p: &ChainParams, h: u32) -> Option<Vec<u8>> {
    if crate::arcsvc::runs(p) {
        return crate::arcsvc::raw_block_at(h as u64);
    }
    let id = node.chain.hash_at(p.chain_no, h).ok()??;
    node.chain.block_raw(p.chain_no, &id).ok()?
}

/// Height `h`'s unit of a family's segments: the block, or its index journal record (the
/// empty record before the index starts).
pub fn unit_bytes(node: &Node, p: &ChainParams, family: u8, h: u32) -> Option<Vec<u8>> {
    if family == segment::FAMILY_BLOCKS {
        return block_bytes(node, p, h);
    }
    if family == segment::FAMILY_COINS {
        return coins_record(node, p, h);
    }
    if family == segment::FAMILY_BLOBS || family == segment::FAMILY_BLOBS_TEMP {
        return crate::arcsvc::runs(p).then(|| crate::arcsvc::blobs_unit_of(family, h as u64)).flatten();
    }
    let (start, _) = journal_span(node, p, family)?;
    if h < start {
        return Some(arcade_chaindb::journal::EMPTY.to_vec());
    }
    node.chain.journal(p.chain_no, family, h).ok()?
}

/// The coins block `h` spends (segment::FAMILY_COINS), made from the blocks: each input's coin read from the
/// transaction that made it. The same bytes on every arcade that keeps the chain.
pub fn coins_record(node: &Node, p: &ChainParams, h: u32) -> Option<Vec<u8>> {
    Units::new(node, p, segment::FAMILY_COINS).get(h)
}

/// Height `h`'s coins record from its block's transactions, each spent coin from `recent` (made in the heights just before, as a
/// [`Units`] walks them) or else from `lookup` (the transaction that made it and the height it was made at). The
/// block's own transactions go into `recent` as they come, so a spend later in the same block or a later height finds
/// them there. Only transactions that aren't coinbases go in: a coinbase's txid can repeat (BIP30), and `lookup` gives
/// the copy the store gives.
fn coins_record_from(txs: &[arcade_chain::Tx], h: u32, mut recent: Option<&mut Recent>, lookup: &mut dyn FnMut(&arcade_chain::Hash256) -> Option<(arcade_chain::Tx, u32)>) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut n = 0u32;
    for tx in txs {
        if !tx.is_coinbase() {
            for i in &tx.inputs {
                let txid = &i.prevout.txid;
                let (value, script, made_at, coinbase) = match recent.as_deref().and_then(|r| r.txs.get(txid)) {
                    Some((at, outs)) => {
                        let o = outs.get(i.prevout.vout as usize)?;
                        (o.value, o.script_pubkey.clone(), *at, false)
                    }
                    None => {
                        let (prev, at) = lookup(txid)?;
                        let o = prev.outputs.get(i.prevout.vout as usize)?;
                        (o.value, o.script_pubkey.clone(), at, prev.is_coinbase())
                    }
                };
                out.extend_from_slice(&txid.0);
                out.extend_from_slice(&i.prevout.vout.to_le_bytes());
                out.extend_from_slice(&value.to_le_bytes());
                out.extend_from_slice(&made_at.to_le_bytes());
                out.push(coinbase as u8);
                out.extend_from_slice(&(script.len() as u32).to_le_bytes());
                out.extend_from_slice(&script);
                n += 1;
            }
        }
        if let Some(r) = recent.as_deref_mut().filter(|_| !tx.is_coinbase()) {
            r.add(tx.txid, h, tx.outputs.clone());
        }
    }
    let mut rec = n.to_le_bytes().to_vec();
    rec.extend(out);
    Some(rec)
}

/// The outputs of the transactions a [`Units`] walk passed most recently (at most RECENT_TXS), by txid.
#[derive(Default)]
struct Recent {
    txs: std::collections::HashMap<arcade_chain::Hash256, (u32, Vec<arcade_chain::TxOut>)>,
    order: std::collections::VecDeque<arcade_chain::Hash256>,
}

/// About 100-200 MB at most: on Pepecoin a few days of blocks, which most spends come from.
const RECENT_TXS: usize = 500_000;

impl Recent {
    fn add(&mut self, txid: arcade_chain::Hash256, h: u32, outs: Vec<arcade_chain::TxOut>) {
        if self.txs.insert(txid, (h, outs)).is_none() {
            self.order.push_back(txid);
        }
        while self.order.len() > RECENT_TXS {
            if let Some(old) = self.order.pop_front() {
                self.txs.remove(&old);
            }
        }
    }
}

/// A family's units read one after another, heights going up (measuring, a root, a sealing run). For the coins family
/// the walk keeps what it passed: a spend of a coin made a little earlier needs no store read, and above all no
/// unsealing of the block that made it once the blocks are sealed (2026-11-28: node 9 sealed about 1,000 heights of
/// Pepecoin coins in 7 minutes that way, a whole old block opened for each input). Another height than the next one
/// starts the walk over.
pub struct Units<'a> {
    node: &'a Node,
    p: &'a ChainParams,
    family: u8,
    next: Option<u32>,
    recent: Recent,
    heights: std::collections::HashMap<u32, Option<u32>>,
}

impl<'a> Units<'a> {
    pub fn new(node: &'a Node, p: &'a ChainParams, family: u8) -> Self {
        Units { node, p, family, next: None, recent: Recent::default(), heights: Default::default() }
    }

    pub fn get(&mut self, h: u32) -> Option<Vec<u8>> {
        if self.family != segment::FAMILY_COINS {
            return unit_bytes(self.node, self.p, self.family, h);
        }
        if self.next != Some(h) {
            self.recent = Recent::default();
        }
        self.next = None;
        let (node, p) = (self.node, self.p);
        let block = arcade_chain::Block::parse_with(&block_bytes(node, p, h)?, &p.format).ok()?;
        if self.heights.len() > 200_000 {
            self.heights.clear();
        }
        let heights = &mut self.heights;
        let mut lookup = |txid: &arcade_chain::Hash256| {
            let (raw, b) = node.chain.tx_raw(p, txid).ok()??;
            let prev = arcade_chain::Tx::parse_with(&raw, &p.format).ok()?;
            let at = *heights.entry(b).or_insert_with(|| node.chain.block_height_of(p.chain_no, b).ok().flatten());
            Some((prev, at?))
        };
        let rec = coins_record_from(&block.txs, h, Some(&mut self.recent), &mut lookup)?;
        self.next = Some(h + 1);
        Some(rec)
    }
}

/// The index families, with the indexer each comes from (the riders come with ord's).
const JOURNALED: &[(u8, &str)] = {
    use arcade_chaindb::journal::*;
    &[(ORD, "ord.v1"), (LEDGER, "ledger.v1"), (PROFILES, "profiles.v1"), (MESSAGES, "messages.v1"), (NAMES, "ord.v1"), (TOKENS, "ord.v1"), (MAPS, "ord.v1"), (TAGS, "tags.v1"), (DOGEFEED, "dproto.v1")]
};

/// The journal family of an index as Chains & Coins names it; None for an index with no journal (addresses,
/// collections, ...), which is never sealed and earns nothing. Dogefeed's is listed from rules version 4 only
/// ([`listing_at`], segment::family_at).
pub fn index_family(index: &str) -> Option<u8> {
    use arcade_chaindb::journal::*;
    Some(match index {
        "ord" => ORD,
        "ledger" => LEDGER,
        "profiles" => PROFILES,
        "names" => NAMES,
        "tokens" => TOKENS,
        "maps" => MAPS,
        "dogefeed" => DOGEFEED,
        _ => return None,
    })
}

/// Of a family's journals on a chain: the index's first height and the last height journaled,
/// when they run here from the index's start (an index taken in as a copy has no journals for
/// the heights before; its family isn't offered or sealed).
pub(crate) fn journal_span(node: &Node, p: &ChainParams, family: u8) -> Option<(u32, u32)> {
    let (_, name) = JOURNALED.iter().find(|(f, _)| *f == family)?;
    let start = node.chain.indexer_start(p, name)?;
    let from = node.chain.journal_from(p.chain_no, family).ok()??;
    if from > start {
        return None;
    }
    let to = node.chain.indexed_to(p.chain_no, name).ok()??;
    Some((start, to))
}

/// The ARCADE network, and the height of its next block: what [`families`] is asked with (which families the catalog
/// takes, segment::family_at). None while no ARCADE chain is defined here. Never call it holding the chain's lock.
fn params_v5(net: &Net, at: u64) -> bool {
    arcade_arc::params::rules_v5(net, at)
}

pub fn listing_at() -> Option<(Net, u64)> {
    let net = crate::arcsvc::svc_net().or_else(|| crate::arcsvc::defined_net().map(|d| d.0))?;
    Some((net, crate::arcsvc::height().map_or(0, |h| h + 1)))
}

/// The families of a chain this arcade can cut: the blocks, and every journaled index the catalog of `net` takes at
/// ARCADE height `at` (dogefeed from rules version 4).
pub fn families(node: &Node, p: &ChainParams, net: &Net, at: u64) -> Vec<u8> {
    let mut v = vec![segment::FAMILY_BLOCKS];
    if crate::arcsvc::runs(p) {
        // The ARCADE chain's blobs, sealed and paid as its blocks are. From rules version 5 only the segments this
        // arcade keeps by choice (crate::fogstore), and Temporary blobs in their own family.
        if !params_v5(net, at) || crate::fogstore::keeps_any(node, segment::FAMILY_BLOBS) {
            v.push(segment::FAMILY_BLOBS);
        }
        if segment::family_at(net, segment::FAMILY_BLOBS_TEMP, at) && crate::fogstore::keeps_any(node, segment::FAMILY_BLOBS_TEMP) {
            v.push(segment::FAMILY_BLOBS_TEMP);
        }
    } else {
        // The coins each block spends: from the blocks, on every coin kept here.
        v.push(segment::FAMILY_COINS);
        // The index journals kept here.
        v.extend(JOURNALED.iter().map(|(f, _)| *f).filter(|f| segment::family_at(net, *f, at) && journal_span(node, p, *f).is_some()));
    }
    v
}

/// A family's name for people.
pub fn family_name(family: u8) -> &'static str {
    use arcade_chaindb::journal::*;
    match family {
        segment::FAMILY_BLOCKS => "blocks",
        ORD => "ord index",
        LEDGER => "ledger",
        PROFILES => "profiles",
        MESSAGES => "messages",
        NAMES => "names",
        TOKENS => "tokens",
        MAPS => "maps",
        TAGS => "tags",
        DOGEFEED => "dogefeed",
        segment::FAMILY_COINS => "coins",
        segment::FAMILY_BLOBS => "blobs",
        segment::FAMILY_BLOBS_TEMP => "temporary blobs",
        _ => "index",
    }
}

/// A chain's height here.
fn tip_of(node: &Node, p: &ChainParams) -> u32 {
    if crate::arcsvc::runs(p) {
        return crate::arcsvc::height().unwrap_or(0) as u32;
    }
    node.chain.tip(p.chain_no).ok().flatten().map(|t| t.height).unwrap_or(0)
}

/// Measure the ranges of a family of `p` not measured yet, up to `SETTLED` below its tip (and
/// for an index, no further than it has journaled), a few at a time: every unit is read once.
/// Whether some are left. Stops at `until` (mid-range too: the next call goes on where this one stopped).
fn measure_until(node: &Node, p: &ChainParams, family: u8, most: usize, until: Option<Instant>) -> bool {
    let tip = tip_of(node, p);
    let mut settled = tip.saturating_sub(SETTLED) as u64;
    // Blocks, the coins they spend and the ARCADE chain's blobs are made from the chain itself: as far as it is settled.
    // An index journal no further than the index has journaled. (Until 2026-11-14 the coins family was measured as a
    // journal, found none, and was never cut.)
    if !matches!(family, segment::FAMILY_BLOCKS | segment::FAMILY_COINS | segment::FAMILY_BLOBS | segment::FAMILY_BLOBS_TEMP) {
        let Some((_, to)) = journal_span(node, p, family) else { return false };
        settled = settled.min(to as u64);
    }
    // Read outside the lock (the fraud watch and the status read the cuts meanwhile); kept only if nobody else
    // measured this family in between.
    let (done, part) = {
        let mut cuts = CUTS.lock().unwrap();
        let cut = cuts.entry((p.chain_no, family)).or_default();
        (cut.ranges.len() as u64, cut.part)
    };
    // Ranges measured before (a restart): their sums are kept beside the roots (S2 in the 2026-11-27 scan; until then
    // every restart read each family of each earning chain again from block 0 just to add up sizes).
    let jstart = journal_start(node, p, family);
    let mut kept = Vec::new();
    if part.is_none() {
        loop {
            let i = done + kept.len() as u64;
            let last = i * RANGE + RANGE - 1;
            if last > settled {
                break;
            }
            match last_id(node, p, last).and_then(|id| kept_sum(node, p, family, i, jstart, &id)) {
                Some(sum) => kept.push(sum),
                None => break,
            }
        }
    }
    let from = done + kept.len() as u64;
    let mut units = Units::new(node, p, family);
    let t = tally(from, part, settled, most, until, |h| units.get(h as u32).map(|b| b.len() as u64));
    for (k, sum) in t.ranges.iter().enumerate() {
        let i = from + k as u64;
        if let Some(id) = last_id(node, p, i * RANGE + RANGE - 1) {
            keep_sum(node, p, family, i, jstart, &id, *sum);
        }
    }
    let mut cuts = CUTS.lock().unwrap();
    let cut = cuts.entry((p.chain_no, family)).or_default();
    if cut.ranges.len() as u64 == done && cut.part == part {
        cut.ranges.extend(&kept);
        cut.ranges.extend(&t.ranges);
        cut.part = t.part;
    }
    t.more
}

/// Where a family's units start being real records: an index journal's first height (records before it are the empty
/// record), 0 for the families made from the chain. Part of a kept sum's key, so an index installed again from
/// another height is measured again.
fn journal_start(node: &Node, p: &ChainParams, family: u8) -> u32 {
    if matches!(family, segment::FAMILY_BLOCKS | segment::FAMILY_COINS | segment::FAMILY_BLOBS | segment::FAMILY_BLOBS_TEMP) {
        return 0;
    }
    journal_span(node, p, family).map(|s| s.0).unwrap_or(0)
}

fn sum_key(p: &ChainParams, family: u8, range: u64, jstart: u32, id: &str) -> Vec<u8> {
    format!("segsum:{}:{family}:{range}:{jstart}:{id}", p.chain_no).into_bytes()
}

/// A range's measured bytes, kept under the id of its last block (another chain there: measured again).
fn kept_sum(node: &Node, p: &ChainParams, family: u8, range: u64, jstart: u32, id: &str) -> Option<u64> {
    let raw = node.app.store.read(|r| r.get(arcade_app::META, &sum_key(p, family, range, jstart, id))).ok()??;
    Some(u64::from_le_bytes(raw.as_slice().try_into().ok()?))
}

fn keep_sum(node: &Node, p: &ChainParams, family: u8, range: u64, jstart: u32, id: &str, sum: u64) {
    let _ = node.app.store.write(|w| w.put(arcade_app::META, &sum_key(p, family, range, jstart, id), &sum.to_le_bytes()));
}

/// What one measuring call added up: whole ranges, the range it stopped in (next height, bytes so far), and whether
/// some are left.
#[derive(Debug, PartialEq)]
struct Tally {
    ranges: Vec<u64>,
    part: Option<(u64, u64)>,
    more: bool,
}

/// Unit sizes added up from range `done` on (or from `part` within it), at most `most` ranges, none past `settled`,
/// stopping at `until`. `size` is a unit's bytes (None: not here, so nothing past it is measured now).
fn tally(done: u64, part: Option<(u64, u64)>, settled: u64, most: usize, until: Option<Instant>, mut size: impl FnMut(u64) -> Option<u64>) -> Tally {
    let mut out = Tally { ranges: Vec::new(), part, more: true };
    for i in done..done.saturating_add(most as u64) {
        let last = i * RANGE + RANGE - 1;
        if last > settled {
            out.more = false;
            return out;
        }
        let (mut h, mut sum) = out.part.filter(|(h, _)| (i * RANGE..=last).contains(h)).unwrap_or((i * RANGE, 0));
        while h <= last {
            if until.is_some_and(|u| Instant::now() >= u) {
                out.part = Some((h, sum));
                return out;
            }
            let Some(b) = size(h) else {
                out.part = Some((h, sum));
                out.more = false;
                return out;
            };
            sum += b;
            h += 1;
        }
        out.ranges.push(sum);
        out.part = None;
    }
    out
}

/// A catalog round's measuring time, shared by the families with ranges left (S1 in the 2026-11-27 scan: 50 ranges a
/// family in one round kept the round, and the sealing after it, waiting for over 25 minutes on a hard disk).
const MEASURE_BUDGET: Duration = Duration::from_secs(2);

/// The segments a family of `p` is cut into so far, by the catalog's size.
pub fn spans(c: u16, family: u8, full: u64) -> Vec<Span> {
    CUTS.lock().unwrap().get(&(c, family)).map(|cut| segment::cut(&cut.ranges, full)).unwrap_or_default()
}

/// A segment's (bytes, root), made from the stored units (and kept).
pub fn root_of(node: &Node, p: &ChainParams, family: u8, first: u64, last: u64) -> Option<(u64, Hash)> {
    if let Some(hit) = cut_root(p, family, first, last) {
        return Some(hit);
    }
    // One root is made at a time (2026-11-22: the catalog and the fraud watch made the same roots at once after a
    // restart); whoever waited finds it made.
    static MAKING: Mutex<()> = Mutex::new(());
    let _one = MAKING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(hit) = cut_root(p, family, first, last) {
        return Some(hit);
    }
    let last_id = last_id(node, p, last);
    if let Some(hit) = last_id.as_deref().and_then(|id| kept_root(node, p, family, first, last, id)) {
        CUTS.lock().unwrap().entry((p.chain_no, family)).or_default().roots.insert(first, (last, hit.0, hit.1));
        return Some(hit);
    }
    let mut sizes = Vec::with_capacity((last - first + 1) as usize);
    let mut r = Rooter::new();
    let mut slice = std::time::Instant::now();
    let mut units = Units::new(node, p, family);
    for h in first..=last {
        let u = units.get(h as u32)?;
        sizes.push(u.len() as u64);
        r.push(&u);
        // A short rest every MAKE_SLICE: reading the units takes locks link threads wait on (the ARCADE chain's own,
        // for its blocks), and a thread taking one thousands of times a second starved them for seconds (2026-11-22:
        // the GX10's links ended one after another while its catalog and fraud watch remade every root).
        if slice.elapsed() >= MAKE_SLICE {
            std::thread::sleep(MAKE_REST);
            slice = std::time::Instant::now();
        }
    }
    r.push(&segment::table(&sizes));
    let (root, bytes) = r.finish().ok()?;
    CUTS.lock().unwrap().entry((p.chain_no, family)).or_default().roots.insert(first, (last, bytes, root));
    if let Some(id) = last_id {
        keep_root(node, p, family, first, last, &id, bytes, root);
    }
    Some((bytes, root))
}

/// Work between rests while a root is made, and the rest.
const MAKE_SLICE: std::time::Duration = std::time::Duration::from_millis(20);
const MAKE_REST: std::time::Duration = std::time::Duration::from_millis(5);

fn cut_root(p: &ChainParams, family: u8, first: u64, last: u64) -> Option<(u64, Hash)> {
    let (l, bytes, root) = CUTS.lock().unwrap().get(&(p.chain_no, family)).and_then(|c| c.roots.get(&first).copied())?;
    (l == last).then_some((bytes, root))
}

/// The id of block `last`: roots kept on disk are kept under it, so a chain that reorganized below it never gets back
/// the root of blocks it no longer has.
fn last_id(node: &Node, p: &ChainParams, last: u64) -> Option<String> {
    let id = if crate::arcsvc::runs(p) { crate::arcsvc::id_at(last)? } else { node.chain.hash_at(p.chain_no, u32::try_from(last).ok()?).ok()?? };
    Some(hex::encode(id.0))
}

/// Roots made here, kept on disk (META `segroot:<chain>:<family>:<first>:<last>:<last block id>`): a restart used to
/// remake every listed segment's root from its blocks.
fn root_key(p: &ChainParams, family: u8, first: u64, last: u64, id: &str) -> Vec<u8> {
    format!("segroot:{}:{family}:{first}:{last}:{id}", p.chain_no).into_bytes()
}

fn kept_root(node: &Node, p: &ChainParams, family: u8, first: u64, last: u64, id: &str) -> Option<(u64, Hash)> {
    let raw = node.app.store.read(|r| r.get(arcade_app::META, &root_key(p, family, first, last, id))).ok()??;
    let v: serde_json::Value = serde_json::from_slice(&raw).ok()?;
    let root: Hash = hex::decode(v["root"].as_str()?).ok()?.try_into().ok()?;
    Some((v["bytes"].as_u64()?, root))
}

fn keep_root(node: &Node, p: &ChainParams, family: u8, first: u64, last: u64, id: &str, bytes: u64, root: Hash) {
    let v = serde_json::json!({"bytes": bytes, "root": hex::encode(root)}).to_string();
    let _ = node.app.store.write(|w| w.put(arcade_app::META, &root_key(p, family, first, last, id), v.as_bytes()));
}

/// The listed chains of `net` this arcade keeps in full, as listed for the block at `height` (the next block's: a
/// chain listed from a rules version is offered, sealed and watched from its height on).
pub fn kept(node: &Node, net: &Net, height: u64) -> Vec<&'static ChainParams> {
    net.listed_at(height)
        .filter_map(|k| match crate::arcsvc::defined().filter(|d| d.key == k) {
            // The ARCADE chain itself, while it runs here.
            Some(d) => crate::arcsvc::runs(d).then_some(d),
            None => node.chain_params(k).filter(|p| node.mode_of(p.key).as_deref() == Some("full") && crate::chains::kept(node, p)),
        })
        .collect()
}

/// One round of the "arc catalog" thread: sealing starts first (on its own thread: it doesn't use the measured cuts,
/// seal_work), then the round measures within its time, attests and offers. 2026-11-27: with measuring first, an
/// ARCADE chain installed at runtime sealed nothing for 25+ minutes while the first round measured.
///
/// While a chain installs (install_holding), neither sealing nor measuring starts: both read the disks
/// hard, and an install comes first (S3 in the 2026-11-27 scan: load 70 on 8 cores, a timed install past its limit).
/// A sealing run under way stops at its next batch. The round still attests and offers what it has.
pub fn catalog_round(node: &Node, net: &Net, catalog: &Catalog, weight: u64, height: u64) {
    let hold = install_holding(node);
    STATE.lock().unwrap().install = hold.map(|p| p.name.to_string());
    seal_then_measure(hold.is_some(), || auto_seal_with(node, net, catalog, height, true), |measuring| round(node, net, catalog, weight, height, measuring));
}

/// The chain whose install holds sealing back (crate::chains::install_hold). The ARCADE chain only while it is really
/// behind: "caught up" drops for a moment at each new block a peer tells of, and a run stopped each time would barely
/// seal (crate::arcsvc::answers, caught up or a moment ago).
fn install_holding(node: &Node) -> Option<&'static ChainParams> {
    crate::chains::install_hold(node).filter(|(_, h)| *h != crate::chains::Hold::Arcade || crate::arcsvc::answers().is_none()).map(|h| h.0).or_else(|| extras_building(node))
}

/// How far an index may be behind its chain's tip and still count as caught up (a few blocks arrive while it folds).
const EXTRAS_SLACK: u32 = 100;

/// A kept coin whose indexes are still being built (in bulk, or catching up to its tip): sealing and measuring wait
/// for them too, not only for its blocks. 2026-11-28: with Earn really on, node 9 sealed and pruned Pepecoin blocks
/// from the moment the blocks were in, and its ord build, reading old transactions back by unsealing them while
/// sealing took every core, fell to one block a second (the same build without sealing: every extra in 3.05 h).
fn extras_building(node: &Node) -> Option<&'static ChainParams> {
    let mut ps: Vec<&'static ChainParams> = node.extra.lock().unwrap().values().filter(|r| !r.paused.load(std::sync::atomic::Ordering::Relaxed)).map(|r| r.params).collect();
    if crate::homeinst::installed() {
        ps.push(node.params);
    }
    ps.into_iter().find(|p| {
        let c = p.chain_no;
        if crate::ixinitsvc::building(c) {
            return true;
        }
        let tip = node.chain.tip(c).ok().flatten().map(|t| t.height).unwrap_or(0);
        node.chain.indexers_for(c).iter().any(|ix| behind(node.chain.indexed_to(c, ix).ok().flatten(), tip))
    })
}

/// Whether an index folded in to `at` (None: not started, so nothing to wait for) is behind a tip at `tip`.
fn behind(at: Option<u32>, tip: u32) -> bool {
    at.is_some_and(|at| at.saturating_add(EXTRAS_SLACK) < tip)
}

/// A catalog round's order: sealing first, then the round (measuring too, unless `held` by an install).
fn seal_then_measure(held: bool, seal: impl FnOnce(), round: impl FnOnce(bool)) {
    if !held {
        seal();
    }
    round(!held);
}

/// One round: measure, then offer the next segment of each kept chain nobody offered, and
/// attest every waiting entry this arcade made the same root for. `catalog` is the chain's
/// now; `weight` this arcade's draw weight; `height` the next block's.
pub fn round(node: &Node, net: &Net, catalog: &Catalog, weight: u64, height: u64, measuring_on: bool) {
    let me = node.identity.verifying_key().to_bytes();
    // Items the chain is past: an entry for heights already listed or no longer next, an
    // attestation of an entry that no longer waits (and isn't waiting here either).
    let stale: Vec<Item> = waiting()
        .into_iter()
        .filter(|i| match i {
            Item::CatalogEntry(e) => catalog.next(&e.chain, e.family) > e.first && !catalog.all_waiting().any(|(_, o)| o.entry.chain == e.chain && o.entry.family == e.family && o.entry.first == e.first),
            Item::Attest(a) => catalog.waiting(&a.segment).is_none() && !waiting().iter().any(|w| matches!(w, Item::CatalogEntry(e) if e.segment(net) == a.segment)),
            _ => true,
        })
        .collect();
    forget(&stale);
    let mut more = false;
    let mut measuring = None;
    // Only chains this arcade earns on (and the ARCADE chain itself): measuring a family reads every unit's bytes from
    // block 0, again after every start (the cuts are kept in memory only), which on a large chain kept on a hard disk
    // (Bitcoin, 2 TB) keeps the disk busy for hours and starves every other chain's sync. Earn ARCADE switched off for
    // a chain means it is neither measured, offered nor attested here.
    let todo: Vec<(&'static ChainParams, u8)> =
        kept(node, net, height).into_iter().filter(|p| crate::arcsvc::runs(p) || earn_on(node, p.key)).flat_map(|p| families(node, p, net, height).into_iter().map(move |f| (p, f))).collect();
    // The round's measuring time, shared: each family gets an even share of what is left, so time a caught-up family
    // doesn't use goes to the ones after it.
    let end = Instant::now() + MEASURE_BUDGET;
    for (k, &(p, family)) in todo.iter().enumerate() {
        let share = end.saturating_duration_since(Instant::now()) / (todo.len() - k) as u32;
        if measuring_on && measure_until(node, p, family, usize::MAX, Some(Instant::now() + share)) {
            more = true;
            measuring.get_or_insert_with(|| format!("{} {}", p.name, family_name(family)));
        }
        if weight == 0 {
            continue;
        }
        // Attest what matches our own root.
        for (id, cand) in catalog.all_waiting() {
            let e = &cand.entry;
            if e.chain != p.key || e.family != family || cand.behind.contains(&me) {
                continue;
            }
            // Never behind two entries for the same heights.
            if catalog.all_waiting().any(|(_, o)| o.entry.chain == e.chain && o.entry.family == e.family && o.entry.first == e.first && o.behind.contains(&me)) {
                continue;
            }
            if root_of(node, p, family, e.first, e.last) == Some((e.bytes, e.root)) {
                let mut a = Attest { segment: *id, attester: me, sig: [0; 64] };
                a.sig = block::sign(&node.identity, &a.message(net));
                add(Item::Attest(a));
            }
        }
        // Offer the next segment when nobody has.
        let next = catalog.next(p.key, family);
        if catalog.all_waiting().any(|(_, o)| o.entry.chain == p.key && o.entry.family == family && o.entry.first == next) {
            continue;
        }
        let Some(span) = spans(p.chain_no, family, catalog.segment_bytes()).into_iter().find(|s| s.first == next) else { continue };
        let Some((bytes, root)) = root_of(node, p, family, span.first, span.last) else { continue };
        let mut e = CatalogEntry { chain: p.key.to_string(), family, first: span.first, last: span.last, bytes, manifest: [0; 32], root, poster: me, sig: [0; 64] };
        e.sig = block::sign(&node.identity, &e.message(net));
        add(Item::CatalogEntry(e));
    }
    BUSY.store(more, std::sync::atomic::Ordering::Relaxed);
    STATE.lock().unwrap().measuring = measuring;
}

/// Bytes free on the disk holding `path` (unknown on Windows: sealing doesn't wait for space there yet).
#[cfg(not(unix))]
fn free_bytes(_path: &std::path::Path) -> Option<u64> {
    None
}

/// Bytes free on the disk holding `path`.
#[cfg(unix)]
fn free_bytes(path: &std::path::Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    (unsafe { libc::statvfs(c.as_ptr(), &mut s) } == 0).then(|| s.f_bavail as u64 * s.f_frsize as u64)
}



/// What automatic sealing is waiting on, when it isn't sealing (shown in the cards).
static SEAL_NOTE: Mutex<String> = Mutex::new(String::new());

pub fn seal_note() -> String {
    SEAL_NOTE.lock().unwrap().clone()
}

/// What the automatic sealer found at its last round, for the state code.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Sealer {
    /// No round yet.
    NotYet,
    /// Nothing settled is left to seal.
    CaughtUp,
    /// Work is left: the next round's run goes on with it.
    Queued,
    /// Waiting for disk space (SEAL_NOTE says where).
    Space,
    /// The last run failed (SEAL_NOTE says why); the next round tries again.
    Failed,
}

/// The sealer's last finding, the family the catalog round was measuring when its time ran out, and the chain whose
/// install holds sealing and measuring back.
struct State {
    sealer: Sealer,
    measuring: Option<String>,
    install: Option<String>,
    /// Coins kept here in full with Earn ARCADE switched off (their names): the sealer skips them, so "caught up"
    /// alone would read as if they were sealed.
    off: Vec<String>,
}

static STATE: Mutex<State> = Mutex::new(State { sealer: Sealer::NotYet, measuring: None, install: None, off: Vec::new() });

/// A fresh start (the ARCADE chain started or was installed again): nothing found yet.
pub fn reset_state() {
    *STATE.lock().unwrap() = State { sealer: Sealer::NotYet, measuring: None, install: None, off: Vec::new() };
}

/// Earn ARCADE's state as a stable code and a sentence (shown by arc.earn, arc.sealing and arc.replicas), so a person
/// or an agent can tell working from waiting from stuck with one call. Fields are added, never renamed.
pub fn earn_state() -> serde_json::Value {
    let (sealer, measuring, install, off) = {
        let st = STATE.lock().unwrap();
        (st.sealer, st.measuring.clone(), st.install.clone(), st.off.clone())
    };
    let busy = crate::arcseal::sealing().map(|b| b.0);
    let (code, mut why) = state_of(busy.as_deref(), install.as_deref(), sealer, measuring.as_deref(), &seal_note());
    if code == "idle" {
        if let Some(n) = off_note(&off) {
            why = format!("{why} ({n})");
        }
    }
    serde_json::json!({"code": code, "why": why, "measuring": measuring.is_some(), "waiting_for": install, "earn_off": off})
}

/// [`earn_state`] for one coin (arc.earn): with Earn ARCADE switched off for it, that is its state, whatever the sealer
/// is doing for the others ("caught up" read as if it were sealed; 2026-11-28, a test run left it off and waited hours).
pub fn earn_state_for(on: bool, name: &str) -> serde_json::Value {
    let mut v = earn_state();
    if !on {
        v["code"] = "earn_off".into();
        v["why"] = format!("Earn ARCADE is off for {name}: none of it is sealed or measured (arc.earn with on: true switches it on)").into();
    }
    v
}

/// The coins kept in full with Earn ARCADE off, as a note beside "caught up" (None: none).
fn off_note(off: &[String]) -> Option<String> {
    match off {
        [] => None,
        [one] => Some(format!("Earn ARCADE is off for {one}: it isn't sealed")),
        _ => Some(format!("Earn ARCADE is off for {}: they aren't sealed", off.join(", "))),
    }
}

/// The state code from its parts: the sealing run under way (its label), the chain whose install holds sealing back,
/// the sealer's last finding, the family still being measured, and the sealer's note. In this order: sealing,
/// waiting_install, waiting_space, seal_failed, queued, measuring, starting, idle.
fn state_of(sealing: Option<&str>, install: Option<&str>, sealer: Sealer, measuring: Option<&str>, note: &str) -> (&'static str, String) {
    if let Some(what) = sealing {
        return ("sealing", format!("sealing {what}"));
    }
    if let Some(name) = install {
        return ("waiting_install", format!("waiting for {name} to finish installing or building its indexes (or catching up): installs and index builds come first, then sealing and measuring"));
    }
    match sealer {
        Sealer::Space => return ("waiting_space", note.to_string()),
        Sealer::Failed => return ("seal_failed", format!("{note}; tried again at the next round")),
        Sealer::Queued => return ("queued", "more is settled to seal: the next round's run goes on with it (within a minute)".into()),
        Sealer::NotYet | Sealer::CaughtUp => {}
    }
    if let Some(what) = measuring {
        return ("measuring", format!("measuring the catalog's ranges of {what} (a little every round, before segments can be offered)"));
    }
    if sealer == Sealer::NotYet {
        return ("starting", "the first catalog round hasn't run yet".into());
    }
    ("idle", "caught up: nothing settled is left to seal or measure".into())
}

// ---------------- Earn ARCADE (docs/ARCADECHAIN.md §14.17) ----------------

fn earn_key(chain: &str) -> Vec<u8> {
    format!("arc_earn:{chain}").into_bytes()
}

/// Whether Earn ARCADE is on for this coin: on by default for every coin kept here in full (Martin 2026-11-15: "make
/// earn on by default for every chain we keep"); off only when the operator switched it off.
pub fn earn_on(node: &Node, chain: &str) -> bool {
    node.app.store.read(|r| r.get(arcade_app::META, &earn_key(chain))).ok().flatten().is_none_or(|v| v == b"1")
}

/// chains.remove: the coin's Earn ARCADE switch goes with it, so installing it again starts at the default (on). A
/// switch left off by an earlier install had a new one wait for sealing that never started (2026-11-28).
pub fn forget_earn(node: &Node, chain: &str) {
    let _ = node.app.store.write(|w| w.del(arcade_app::META, &earn_key(chain)));
}

pub fn set_earn(node: &Node, chain: &str, on: bool) -> Result<(), String> {
    node.app.store.write(|w| w.put(arcade_app::META, &earn_key(chain), if on { b"1" } else { b"0" })).map_err(|e| e.to_string())
}

/// Free space a seal needs beyond the segment itself (its working copy and the sealed file
/// exist side by side for a moment, then the plain blocks go).
const FREE_FLOOR: u64 = 2_000_000_000;

/// Earn ARCADE: for each kept coin switched on, and always for the ARCADE chain itself (sealing it is not an option,
/// §14.17), every settled unit is sealed as it comes, block by block (Martin 2026-11-12), from block 0 up: into the
/// family's open segment (arcseal::Open). Once a segment is closed into sealed/, the plain copies of its heights are
/// pruned so the sealed copy is the database's only copy (reads unseal it, arcseal::reader); never before, so an open
/// segment that is lost or set aside costs no data. When a range ends with a full segment's bytes in, the table goes on the end
/// and the segment becomes a replica to register. Blocks first, then each index, per coin; one run at a time, in the
/// background.
pub fn auto_seal(node: &Node, net: &Net, catalog: &Catalog, height: u64) {
    auto_seal_with(node, net, catalog, height, false);
}

/// [`auto_seal`]; `yield_to_installs`: the run stops at its next batch once a chain is installing (the catalog
/// round's; the genesis list's sealing goes on regardless, its window closes).
fn auto_seal_with(node: &Node, net: &Net, catalog: &Catalog, height: u64, yield_to_installs: bool) {
    if crate::arcseal::sealing().is_some() {
        return;
    }
    // Every chain and family with work this round, each in turn: the ARCADE chain has newly settled blocks almost
    // every round, and taking only the first with work starved the families after it.
    let kept_here = kept(node, net, height);
    STATE.lock().unwrap().off = kept_here.iter().filter(|p| !crate::arcsvc::runs(p) && !earn_on(node, p.key)).map(|p| p.name.to_string()).collect();
    let work: Vec<(&'static ChainParams, u8)> = kept_here
        .into_iter()
        .filter(|p| crate::arcsvc::runs(p) || earn_on(node, p.key))
        .flat_map(|p| families(node, p, net, height).into_iter().filter(|f| seal_work(node, net, p, *f).is_some_and(|(next, settled)| next <= settled)).map(move |f| (p, f)))
        .collect();
    let work = coins_first(work, |p| p.key);
    let Some(&(p0, f0)) = work.first() else {
        *SEAL_NOTE.lock().unwrap() = String::new();
        STATE.lock().unwrap().sealer = Sealer::CaughtUp;
        return;
    };
    if free_bytes(&node.home.join("arc")).is_some_and(|f| f < FREE_FLOOR) {
        *SEAL_NOTE.lock().unwrap() = format!("waiting for disk space to seal {} {}", p0.name, family_name(f0));
        STATE.lock().unwrap().sealer = Sealer::Space;
        return;
    }
    *SEAL_NOTE.lock().unwrap() = String::new();
    STATE.lock().unwrap().sealer = Sealer::Queued;
    let (n, net, full) = (node.self_arc(), *net, catalog.segment_bytes());
    crate::arcseal::set_sealing(Some((format!("{} {}", p0.key, family_name(f0)), 0, 0)));
    let _ = std::thread::Builder::new().name("arc sealing".into()).spawn(move || {
        // Sealing takes every core; chain sync and the rest come first.
        crate::rulecheck::lowest_priority();
        let mut after = Sealer::CaughtUp;
        // Coins whose coins family isn't caught up this run: their blocks wait (coins_first).
        let mut coins_behind: Vec<&str> = Vec::new();
        for (p, family) in work {
            let what = family_name(family);
            if family == segment::FAMILY_BLOCKS && coins_behind.contains(&p.key) {
                if after != Sealer::Failed {
                    after = Sealer::Queued;
                }
                continue;
            }
            match seal_on(&n, &net, p, family, full, yield_to_installs) {
                Ok(true) => {}
                // More left (time up, or an install came first); a failure stays shown.
                Ok(false) => {
                    if family == segment::FAMILY_COINS {
                        coins_behind.push(p.key);
                    }
                    if after != Sealer::Failed {
                        after = Sealer::Queued;
                    }
                }
                Err(why) => {
                    eprintln!("arc: sealing {} {what}: {why}", p.key);
                    *SEAL_NOTE.lock().unwrap() = format!("sealing {} {what} failed: {why}", p.name);
                    after = Sealer::Failed;
                }
            }
        }
        STATE.lock().unwrap().sealer = after;
        crate::arcseal::set_sealing(None);
    });
}

/// The next height of a family to seal here, and the last that is settled (no further than its index has journaled);
/// None while nothing is settled.
fn seal_work(node: &Node, net: &Net, p: &ChainParams, family: u8) -> Option<(u64, u64)> {
    let closed = crate::arcseal::replicas(node, net).iter().filter(|r| r.chain == p.key && r.family == family).map(|r| r.last + 1).max().unwrap_or(0).max(crate::fogkeep::released_end(p.key, family));
    let open = crate::arcseal::opens(node, net).into_iter().find(|o| o.chain == p.key && o.family == family && o.first == closed);
    let next = open.and_then(|o| o.through).map(|t| t + 1).unwrap_or(closed);
    let tip = tip_of(node, p) as u64;
    let mut settled = tip.checked_sub(SETTLED as u64)?;
    // An index family no further than its index has journaled; blocks and the coins they spend (made from the blocks)
    // as far as the chain is settled.
    if !matches!(family, segment::FAMILY_BLOCKS | segment::FAMILY_COINS | segment::FAMILY_BLOBS | segment::FAMILY_BLOBS_TEMP) {
        settled = settled.min(journal_span(node, p, family)?.1 as u64);
    }
    Some((next, settled))
}

/// A round's sealing order: each coin's coins family just before its blocks (the run then seals its blocks only once
/// its coins are caught up). Sealing blocks prunes their plain copies, and from then on each coin a block spends is
/// read by unsealing the whole old block that made it: made from the plain blocks first, the coins family took
/// minutes where it took hours (2026-11-28). A failed coins run doesn't hold the blocks back (it isn't "behind").
fn coins_first<T: Copy, K: PartialEq>(mut work: Vec<(T, u8)>, key: impl Fn(T) -> K) -> Vec<(T, u8)> {
    let mut i = 0;
    while i < work.len() {
        if work[i].1 == segment::FAMILY_BLOCKS {
            let k = key(work[i].0);
            if let Some(j) = (i + 1..work.len()).find(|&j| key(work[j].0) == k && work[j].1 == segment::FAMILY_COINS) {
                let c = work.remove(j);
                work.insert(i, c);
                i += 1;
            }
        }
        i += 1;
    }
    work
}

/// Units the sealing run takes at a time before it saves where it is.
const SEAL_BATCH: u64 = 1_000;

/// Seal what is settled of a family into its open segment, closing segments as ranges fill them, until it's caught up
/// (or a few minutes have passed: the next round goes on). Whether it caught up.
fn seal_on(node: &Node, net: &Net, p: &'static ChainParams, family: u8, full: u64, yield_to_installs: bool) -> Result<bool, String> {
    let me = node.identity.verifying_key().to_bytes();
    let what = family_name(family);
    let t0 = std::time::Instant::now();
    let mut walk = Units::new(node, p, family);
    let prune = |first: u64, last: u64| {
        prune_closed(node, p, family, first, last);
    };
    while t0.elapsed().as_secs() < 300 {
        // A chain began installing: it comes first (the next round, after it, goes on from here).
        if yield_to_installs && install_holding(node).is_some() {
            return Ok(false);
        }
        // A close whose folder move didn't go (Windows refused it): finished first, then its plain copies go.
        if let Some(r) = crate::arcseal::recover(node, net, p.key, family)? {
            prune(r.first, r.last);
        }
        let Some((next, settled)) = seal_work(node, net, p, family).filter(|(n, s)| n <= s) else { return Ok(true) };
        let closed = crate::arcseal::replicas(node, net).iter().filter(|r| r.chain == p.key && r.family == family).map(|r| r.last + 1).max().unwrap_or(0).max(crate::fogkeep::released_end(p.key, family));
        let mut open = crate::arcseal::Open::start(node, net, p.key, family, closed)?;
        // A segment that ended at its range's end but whose close didn't go: closed again before anything is added.
        if open.is_full(RANGE, full) {
            close_then_prune(open, full, true, |o| o.close(node, net, &me), prune)?;
            continue;
        }
        // No further than the end of the range `next` is in: a segment can only end there.
        let range_end = next - next % RANGE + RANGE - 1;
        let to = settled.min(range_end).min(next + SEAL_BATCH - 1);
        crate::arcseal::set_sealing_at(format!("{} {what} {next}..={to}", p.key), 0, to - next + 1, (p.key.to_string(), family, next, to));
        let mut units = Vec::with_capacity((to - next + 1) as usize);
        for h in next..=to {
            units.push(walk.get(h as u32).ok_or_else(|| format!("{} {what} {h} isn't here", p.name))?);
        }
        open.append(&me, &units)?;
        let t1 = std::time::Instant::now();
        if let Some(r) = close_then_prune(open, full, to == range_end, |o| o.close(node, net, &me), prune)? {
            eprintln!("arc: sealed {} {what} {}..={} ({} leaves, {} bytes), block by block; closed in {:.1} s, then its plain copy pruned", r.chain, r.first, r.last, r.leaves, r.bytes, t1.elapsed().as_secs_f64());
        }
    }
    Ok(false)
}

/// After sealing into an open segment: when its range ended (`range_ended`) with a full segment's bytes in, close it,
/// and only once the close went (the segment is a replica in sealed/) do the plain copies of its heights go. Until
/// then nothing is pruned: an open segment is not yet a replica, and losing it (a close Windows refused, a folder set
/// aside) must never lose the data.
fn close_then_prune(open: crate::arcseal::Open, full: u64, range_ended: bool, close: impl FnOnce(crate::arcseal::Open) -> Result<crate::arcseal::Replica, String>, prune: impl FnOnce(u64, u64)) -> Result<Option<crate::arcseal::Replica>, String> {
    if !range_ended || open.bytes < full {
        return Ok(None);
    }
    let r = close(open)?;
    prune(r.first, r.last);
    Ok(Some(r))
}

/// One copy on disk once a segment is closed: the sealed one (the ARCADE chain keeps its own blocks as it writes them).
fn prune_closed(node: &Node, p: &'static ChainParams, family: u8, first: u64, last: u64) -> u64 {
    // Blobs keep their plain copies here: which may go, and when, is their class's (§15 step 3).
    if family == segment::FAMILY_BLOBS || family == segment::FAMILY_BLOBS_TEMP {
        return 0;
    }
    if family == segment::FAMILY_BLOCKS {
        if crate::arcsvc::runs(p) { 0 } else { prune_sealed(node, p, first, last) }
    } else {
        node.chain.prune_journals(p.chain_no, family, first as u32, last as u32).unwrap_or(0)
    }
}

/// After a segment is sealed: its blocks' plain bodies go (the sealed copy answers for them).
fn prune_sealed(node: &Node, p: &'static ChainParams, first: u64, last: u64) -> u64 {
    let c = p.chain_no;
    let mut freed = 0;
    let bs: Vec<u32> = (first..=last).filter_map(|h| Some(node.chain.header(c, &node.chain.hash_at(c, h as u32).ok()??).ok()??.b)).filter(|b| *b != 0).collect();
    freed += prune_gently(node, p, &bs).0;
    freed
}

/// Blocks pruned in commits short enough to leave the chain's write lock to the others between them: tip sync, the
/// coin-cache flush, the HTTP readers. 1,000 Litecoin blocks in one commit (millions of rows on a 766 GB file) held
/// it for minutes, back to back, and the JB20B's website hung behind it (2026-11-17). Stops early when the arcade is
/// stopping (the rest stays as plain copies). (bytes freed, whether all went).
pub fn prune_gently(node: &Node, p: &ChainParams, bs: &[u32]) -> (u64, bool) {
    const BLOCKS_PER_COMMIT: usize = 25;
    let mut freed = 0;
    for chunk in bs.chunks(BLOCKS_PER_COMMIT) {
        if arcade_chaindb::db::STOPPING.load(std::sync::atomic::Ordering::Relaxed) {
            return (freed, false);
        }
        freed += node.chain.prune_blocks(p, chunk).unwrap_or(0);
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    (freed, true)
}

/// Where Earn ARCADE stands for a coin: sealed up to which height of how many.
pub fn earn_progress(node: &Node, net: &Net, p: &ChainParams) -> (u64, u64) {
    family_progress(node, net, p, segment::FAMILY_BLOCKS)
}

/// Where sealing a family of a coin stands: sealed up to which height of how many.
pub fn family_progress(node: &Node, net: &Net, p: &ChainParams, family: u8) -> (u64, u64) {
    let closed = crate::arcseal::replicas(node, net).iter().filter(|r| r.chain == p.key && r.family == family).map(|r| r.last + 1).max().unwrap_or(0).max(crate::fogkeep::released_end(p.key, family));
    // Sealed block by block: the open segment's through counts too.
    let open = crate::arcseal::opens(node, net).into_iter().filter(|o| o.chain == p.key && o.family == family && o.first == closed).find_map(|o| o.through).map(|t| t + 1);
    (open.unwrap_or(closed).max(closed), tip_of(node, p) as u64 + 1)
}

/// A family's bytes below height `to` and its bytes in all, as the catalog has measured them so far (its ranges, plus
/// the range part way measured): what a sealing bar weighs by, so an empty family (a ledger with nothing in it)
/// doesn't count as much as the blocks (2026-11-28: the bar read 86% with the blocks and the ord index a third done).
pub fn family_bytes(p: &ChainParams, family: u8, to: u64) -> (u64, u64) {
    let cuts = CUTS.lock().unwrap();
    let Some(cut) = cuts.get(&(p.chain_no, family)) else { return (0, 0) };
    bytes_below(&cut.ranges, cut.part, to)
}

fn bytes_below(ranges: &[u64], part: Option<(u64, u64)>, to: u64) -> (u64, u64) {
    let (mut below, mut all) = (0u64, 0u64);
    for (i, &b) in ranges.iter().enumerate() {
        let first = i as u64 * RANGE;
        all += b;
        below += if to >= first + RANGE { b } else if to > first { (b as u128 * (to - first) as u128 / RANGE as u128) as u64 } else { 0 };
    }
    if let Some((next, b)) = part {
        let first = ranges.len() as u64 * RANGE;
        all += b;
        if to >= next {
            below += b;
        } else if to > first && next > first {
            below += (b as u128 * (to - first) as u128 / (next - first) as u128) as u64;
        }
    }
    (below.min(all), all)
}

/// When each sealed replica waiting to register was first seen here (for the batch's timing).
static CANDIDATES: Mutex<BTreeMap<Hash, std::time::Instant>> = Mutex::new(BTreeMap::new());
/// A batch goes in once no new sealed replica has come for this long (so segments closing one
/// after another go in one batch), or the oldest has waited QUIET_MAX.
const QUIET: std::time::Duration = std::time::Duration::from_secs(60);
const QUIET_MAX: std::time::Duration = std::time::Duration::from_secs(1_800);

/// Registration (§4, §14.19 1): this arcade's sealed replicas that aren't registered go in
/// one batch: a commit (anchored to the tip, its work stamp mined here), then, once the block
/// `CHALLENGE_DELAY` after the commit's is in, its proof. At most one batch an audit period.
/// Paid to this arcade's wallet on the chain.
pub fn register(node: &Node, net: &Net, p: &ChainParams, reg: &Registry, tip: u64) {
    // Test arcades (timed installs that are deleted afterwards) seal but never register: a registered replica that
    // is gone would miss its audits on the real ARCADE chain.
    if std::env::var("ARCADE_NO_REGISTER").is_ok_and(|v| v == "1") {
        return;
    }
    use arcade_arc::params::{ANSWER_WINDOW, CHALLENGE_DELAY};
    let me = node.identity.verifying_key().to_bytes();
    let Some(payout) = payout_of(node, net, p) else { return };
    let live = reg.commit_of(&me).filter(|(_, hc)| tip <= hc + CHALLENGE_DELAY + ANSWER_WINDOW);
    // Registration items the chain is past go.
    let stale: Vec<Item> = waiting()
        .into_iter()
        .filter(|i| match i {
            Item::RegCommit(c) => c.owner == me && (live.is_some() || c.replica_ids(net).iter().all(|id| reg.registered(id)) || tip > c.anchor + registry::ANCHOR_AGE),
            Item::RegProof(pr) => pr.owner == me && live.is_none(),
            _ => false,
        })
        .collect();
    forget(&stale);
    let mine = crate::arcseal::replicas(node, net);
    if let Some((pairs, hc)) = live {
        let challenge = hc + CHALLENGE_DELAY;
        if tip < challenge || waiting().iter().any(|i| matches!(i, Item::RegProof(x) if x.owner == me)) {
            return;
        }
        let Some((_, seed)) = reg.block_at(challenge) else { return };
        let mut held = Vec::with_capacity(pairs.len());
        for (seg, _) in &pairs {
            match mine.iter().find(|r| r.segment == *seg) {
                Some(r) => held.push(r),
                None => return eprintln!("arc: a replica of the waiting batch isn't here any more"),
            }
        }
        let leaves: Vec<u64> = held.iter().map(|r| r.leaves).collect();
        let mut opened = Vec::new();
        for (at, i) in registry::picks(net, &seed, &me, &leaves) {
            match held[at].open(&me, &[i]) {
                Ok(mut o) => opened.append(&mut o),
                Err(e) => return eprintln!("arc: opening replica of segment {}: {e}", hex::encode(held[at].segment)),
            }
        }
        add(Item::RegProof(RegProof { owner: me, leaves: opened }));
        return;
    }
    // A new batch: what is sealed here, listed (past its challenge window, §15 step 11) and not registered.
    let todo: Vec<&crate::arcseal::Replica> = mine
        .iter()
        .filter(|r| reg.catalog().get(&r.segment).is_some_and(|l| l.settled(tip + 1)) && !reg.registered(&block::replica_id(net, &r.segment, &me)))
        .take(block::MAX_BATCH)
        .collect();
    let now = std::time::Instant::now();
    let (newest, oldest) = {
        let mut seen = CANDIDATES.lock().unwrap();
        seen.retain(|seg, _| todo.iter().any(|r| r.segment == *seg));
        for r in &todo {
            seen.entry(r.segment).or_insert(now);
        }
        (seen.values().max().copied(), seen.values().min().copied())
    };
    let (Some(newest), Some(oldest)) = (newest, oldest) else { return };
    if now - newest < QUIET && now - oldest < QUIET_MAX {
        return;
    }
    let last = reg.last_batch(&me);
    if tip == 0 || (last > 0 && tip + 1 < last + net.audit_period) || waiting().iter().any(|i| matches!(i, Item::RegCommit(c) if c.owner == me)) {
        return;
    }
    let Some((anchor_id, _)) = reg.block_at(tip) else { return };
    let mut c = RegCommit { owner: me, payout, replicas: todo.iter().map(|r| (r.segment, r.replica_root)).collect(), anchor: tip, nonce: 0, sig: [0; 64] };
    c.finish(net, &anchor_id, registry::STAMP_BITS, &node.identity);
    eprintln!("arc: registering a batch of {} replicas", c.replicas.len());
    add(Item::RegCommit(c));
}

/// This arcade's address on the chain (its wallet's first key), as a payout.
pub(crate) fn payout_of(node: &Node, net: &Net, p: &ChainParams) -> Option<block::Payout> {
    let (k, _) = node.app.tag_key(p, 0).ok()?;
    let pk = hex::decode(&k.pubkey).ok()?;
    let mut out = [0u8; 21];
    out[0] = net.p2pkh_version;
    out[1..].copy_from_slice(&arcade_chain::hash::hash160(&pk));
    Some(out)
}

/// What the Chains & Coins row and arc.status say about it.
pub fn status(node: &Node, net: &Net, full: u64, height: u64) -> serde_json::Value {
    let chains: Vec<serde_json::Value> = kept(node, net, height)
        .iter()
        .map(|p| {
            let fams: Vec<serde_json::Value> = families(node, p, net, height)
                .into_iter()
                .map(|f| {
                    let ranges = CUTS.lock().unwrap().get(&(p.chain_no, f)).map(|c| c.ranges.len()).unwrap_or(0);
                    serde_json::json!({"family": f, "name": family_name(f), "ranges": ranges, "segments": spans(p.chain_no, f, full).len()})
                })
                .collect();
            let ranges = CUTS.lock().unwrap().get(&(p.chain_no, segment::FAMILY_BLOCKS)).map(|c| c.ranges.len()).unwrap_or(0);
            serde_json::json!({"chain": p.key, "ranges": ranges, "segments": spans(p.chain_no, segment::FAMILY_BLOCKS, full).len(), "families": fams})
        })
        .collect();
    serde_json::json!({"kept": chains, "waiting_items": POOL.lock().unwrap().items.len()})
}

#[cfg(test)]
mod tests {
    use super::*;
    use arcade_arc::params;

    fn entry(first: u64, poster: u8) -> Item {
        Item::CatalogEntry(CatalogEntry { chain: "peptest".into(), family: 0, first, last: first + RANGE - 1, bytes: 9, manifest: [0; 32], root: [poster; 32], poster: [poster; 32], sig: [0; 64] })
    }

    #[test]
    fn an_index_behind_its_tip_holds_sealing() {
        assert!(behind(Some(800_206), 1_312_661), "node 9's ord, 2026-11-28");
        assert!(!behind(Some(1_312_600), 1_312_661), "a few blocks behind is caught up");
        assert!(!behind(None, 1_312_661), "an index not started holds nothing");
        assert!(!behind(Some(5), 50));
    }

    #[test]
    fn a_sealing_bar_weighs_families_by_their_bytes() {
        // Two ranges measured (100 and 300 bytes) and a third part way (50 bytes to half of it).
        let part = Some((2 * RANGE + RANGE / 2, 50));
        assert_eq!(bytes_below(&[100, 300], part, 0), (0, 450));
        assert_eq!(bytes_below(&[100, 300], part, RANGE), (100, 450));
        assert_eq!(bytes_below(&[100, 300], part, RANGE + RANGE / 2), (250, 450));
        assert_eq!(bytes_below(&[100, 300], part, 2 * RANGE + RANGE / 4), (425, 450));
        assert_eq!(bytes_below(&[100, 300], part, 10 * RANGE), (450, 450));
        // An empty family weighs nothing, sealed or not.
        assert_eq!(bytes_below(&[0, 0], None, 5 * RANGE), (0, 0));
    }

    #[test]
    fn coins_go_before_their_blocks() {
        use segment::{FAMILY_BLOCKS as B, FAMILY_COINS as C};
        let j = arcade_chaindb::journal::ORD;
        assert_eq!(coins_first(vec![("pep", B), ("pep", C), ("pep", j), ("arc", B), ("doge", B), ("doge", C)], |k| k), vec![("pep", C), ("pep", B), ("pep", j), ("arc", B), ("doge", C), ("doge", B)]);
        assert_eq!(coins_first(vec![("pep", B), ("pep", j)], |k| k), vec![("pep", B), ("pep", j)], "caught-up coins: blocks as before");
        assert_eq!(coins_first(vec![("pep", C), ("doge", B)], |k| k), vec![("pep", C), ("doge", B)]);
    }

    fn tx(id: u8, ins: &[(u8, u32)], outs: &[u64]) -> arcade_chain::Tx {
        use arcade_chain::{Hash256, OutPoint, TxIn, TxOut};
        let input = |t: [u8; 32], v: u32| TxIn { prevout: OutPoint { txid: Hash256(t), vout: v }, script_sig: vec![], sequence: 0, witness: vec![] };
        let inputs = if ins.is_empty() { vec![input([0; 32], u32::MAX)] } else { ins.iter().map(|&(t, v)| input([t; 32], v)).collect() };
        arcade_chain::Tx { version: 1, time: None, inputs, outputs: outs.iter().map(|&v| TxOut { value: v, script_pubkey: vec![id, v as u8] }).collect(), lock_time: 0, txid: arcade_chain::Hash256([id; 32]), raw: vec![], hogex: false }
    }

    #[test]
    fn a_walk_makes_the_same_coins_records_as_lookups() {
        // Height 1: coinbase 1. Height 2: coinbase 2, tx 3 spends 1:0, tx 4 spends 3:1 (same block). Height 3: tx 5
        // spends 4:0, 2:0 (a coinbase) and 3:0; tx 6 spends an older coin only the store has (9:2).
        let blocks = [vec![tx(1, &[], &[50])], vec![tx(2, &[], &[50]), tx(3, &[(1, 0)], &[20, 30]), tx(4, &[(3, 1)], &[29])], vec![tx(7, &[], &[50]), tx(5, &[(4, 0), (2, 0), (3, 0)], &[90]), tx(6, &[(9, 2)], &[1])]];
        let made: Vec<(arcade_chain::Tx, u32)> = blocks.iter().enumerate().flat_map(|(h, b)| b.iter().map(move |t| (t.clone(), h as u32 + 1))).chain([(tx(9, &[(8, 0)], &[1, 2, 3]), 0)]).collect();
        let asked = std::cell::Cell::new(0);
        let mut lookup = |id: &arcade_chain::Hash256| {
            asked.set(asked.get() + 1);
            made.iter().find(|(t, _)| t.txid == *id).cloned()
        };
        let alone: Vec<_> = blocks.iter().enumerate().map(|(h, b)| coins_record_from(b, h as u32 + 1, None, &mut lookup)).collect();
        let by_lookup = asked.replace(0);
        let mut recent = Recent::default();
        let walked: Vec<_> = blocks.iter().enumerate().map(|(h, b)| coins_record_from(b, h as u32 + 1, Some(&mut recent), &mut lookup)).collect();
        assert_eq!(alone, walked);
        assert!(alone.iter().all(|r| r.is_some()));
        assert_eq!(by_lookup, 6);
        assert_eq!(asked.get(), 3, "only the two coinbase spends and the older coin are looked up");
    }

    #[test]
    fn earn_off_is_named_beside_caught_up() {
        assert_eq!(off_note(&[]), None);
        assert!(off_note(&["Pepecoin".into()]).unwrap().contains("off for Pepecoin"));
        assert!(off_note(&["Pepecoin".into(), "Dogecoin".into()]).unwrap().contains("Pepecoin, Dogecoin"));
    }

    #[test]
    fn dogefeed_is_a_journaled_family_collections_is_not() {
        use arcade_chaindb::journal::DOGEFEED;
        assert_eq!(DOGEFEED, segment::FAMILY_DOGEFEED);
        assert_eq!(index_family("dogefeed"), Some(DOGEFEED));
        assert_eq!(family_name(DOGEFEED), "dogefeed");
        assert!(JOURNALED.contains(&(DOGEFEED, "dproto.v1")));
        assert_eq!(index_family("collections"), None);
        assert!(!segment::FAMILIES.contains(&segment::FAMILY_COLLECTIONS));
        // The families before it keep their numbers and names.
        for (ix, f) in [("ord", 1), ("ledger", 2), ("profiles", 3), ("names", 5), ("tokens", 6), ("maps", 7)] {
            assert_eq!(index_family(ix), Some(f));
        }
        assert_eq!(JOURNALED.iter().map(|j| j.0).collect::<Vec<_>>(), vec![1, 2, 3, 4, 5, 6, 7, 8, 12]);
    }

    #[test]
    fn items_wait_once_and_go_when_a_block_holds_them() {
        let a = entry(0, 1);
        assert!(add(a.clone()));
        assert!(!add(a.clone()), "the same item once");
        let has = |blobs: &[Vec<u8>], i: &Item| {
            let e = encoded(i);
            blobs.iter().any(|b| b.windows(e.len()).any(|w| w == e.as_slice()))
        };
        // Everything due for a peer, turn after turn of its link (a turn sends at most TURN_BYTES, and other tests
        // share the pool and may have filled it).
        let all_due = |peer: &str| {
            let mut out = Vec::new();
            loop {
                let turn = due_for(peer);
                if turn.is_empty() {
                    return out;
                }
                out.extend(turn);
            }
        };
        assert!(has(&all_due("peer-x"), &a));
        // (Other tests share the pool and may add items meanwhile: what matters is that `a` isn't sent again.)
        assert!(!has(&all_due("peer-x"), &a), "an item a peer has had isn't sent again (until SEND_ALL_EVERY)");
        let b = entry(RANGE, 2);
        add(b.clone());
        let next = all_due("peer-x");
        assert!(has(&next, &b) && !has(&next, &a), "a new item goes, alone: the ones it had stay unsent");
        forget(&[a.clone(), b.clone()]);
        assert!(!waiting().contains(&a) && !waiting().contains(&b));
        // Unsigned items from a peer are not kept.
        let mut blob = Vec::new();
        a.encode(&mut blob);
        assert_eq!(on_items(&params::TESTNET, &blob), 0);
    }
    #[test]
    fn a_pool_over_a_frame_goes_out_in_several_frames_and_comes_back_whole() {
        // Distinct entries until the pool is well past one mesh frame (each about 200 bytes; the pool keeps 500).
        let items: Vec<Item> = (0..400u64).map(|i| entry(RANGE * (1_000 + i), 7)).collect();
        for i in &items {
            add(i.clone());
        }
        // Turn after turn of the peer's link, until nothing is left for it.
        let mut blobs = Vec::new();
        loop {
            let turn = due_for("peer-big");
            if turn.is_empty() {
                break;
            }
            assert!(turn.iter().map(|b| b.len()).sum::<usize>() <= TURN_BYTES, "no more than TURN_BYTES in one turn");
            blobs.extend(turn);
        }
        assert!(blobs.len() > 1, "cut into several frames");
        assert!(blobs.iter().all(|b| b.len() <= ITEMS_FRAME), "each under the frame limit");
        // Every item comes back out whole, in order, from the blobs one after another.
        let mut back = Vec::new();
        for b in &blobs {
            let mut r = Reader::new(b);
            while !r.is_empty() {
                back.push(Item::decode(&mut r).unwrap());
            }
        }
        let mine: Vec<Item> = back.into_iter().filter(|i| items.contains(i)).collect();
        assert_eq!(mine, items);
        forget(&items);
    }

    /// An open segment from height 0 under `arc` with `n` small units sealed.
    fn open_with(arc: &std::path::Path, owner: &[u8; 32], n: usize) -> crate::arcseal::Open {
        let mut o = crate::arcseal::Open::start_at(arc, &params::TESTNET, "peptest", 0, 0, &mut |a, b| std::fs::rename(a, b)).unwrap();
        let units: Vec<Vec<u8>> = (0..n).map(|i| vec![i as u8; 40 + i % 7]).collect();
        o.append(owner, &units).unwrap();
        o
    }

    /// The plain copies of a segment's heights stay until its close has gone: nothing is pruned while it's open, nor
    /// when its close fails; they go once, for exactly its heights, when it's a replica.
    #[test]
    fn plain_copies_stay_until_the_segment_is_closed() {
        let arc = std::env::temp_dir().join(format!("arcseg-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&arc);
        let owner = [3u8; 32];
        let o = open_with(&arc, &owner, 20);
        let pruned = std::cell::RefCell::new(Vec::new());
        let prune = |a: u64, b: u64| pruned.borrow_mut().push((a, b));
        // The range hasn't ended, or the bytes aren't a full segment yet: no close, nothing pruned.
        assert!(close_then_prune(o.clone(), 1, false, |_| panic!("not closed before the range ends"), prune).unwrap().is_none());
        assert!(close_then_prune(o.clone(), o.bytes + 1, true, |_| panic!("not closed short of a full segment"), prune).unwrap().is_none());
        assert!(pruned.borrow().is_empty());
        // The close fails (Windows refused the move): nothing pruned, and the open segment still answers for every unit.
        let net = params::TESTNET;
        let failed = close_then_prune(o.clone(), o.bytes, true, |x| x.close_at(&arc, &net, &owner, &mut |_, _| Err(std::io::Error::other("refused"))), prune);
        assert!(failed.is_err());
        assert!(pruned.borrow().is_empty(), "plain copies kept while the close hasn't gone");
        for h in 0..20u64 {
            assert!(o.unit(&owner, h).is_ok(), "unit {h} still sealed in the open segment");
        }
        // It goes: pruned once, for its heights.
        let r = close_then_prune(o.clone(), o.bytes, true, |x| x.close_at(&arc, &net, &owner, &mut |a, b| std::fs::rename(a, b)), prune).unwrap().unwrap();
        assert_eq!(*pruned.borrow(), vec![(r.first, r.last)]);
        assert_eq!((r.first, r.last), (0, 19));
        std::fs::remove_dir_all(&arc).unwrap();
    }

    /// Measuring stops when its time is up, mid-range too, and the next call goes on where it stopped: the sums come
    /// out the same as measured in one go.
    #[test]
    fn measuring_stops_at_its_time_and_goes_on_where_it_stopped() {
        let size = |h: u64| Some(h % 13 + 1);
        let settled = 3 * RANGE + 5;
        let whole = tally(0, None, settled, usize::MAX, None, size);
        assert_eq!(whole.ranges.len(), 3);
        assert!(!whole.more, "nothing past settled");
        // A slow disk: each unit takes a while; every call has a few milliseconds.
        let slow = |h: u64| {
            std::thread::sleep(Duration::from_micros(200));
            size(h)
        };
        let (mut ranges, mut part, mut calls) = (Vec::new(), None, 0);
        loop {
            let t0 = Instant::now();
            let t = tally(ranges.len() as u64, part, settled, usize::MAX, Some(Instant::now() + Duration::from_millis(5)), slow);
            assert!(t0.elapsed() < Duration::from_millis(200), "a call keeps to its time");
            calls += 1;
            ranges.extend(t.ranges);
            part = t.part;
            if !t.more {
                break;
            }
            assert!(part.is_some() || !ranges.is_empty(), "stopped part way: where it is is kept");
        }
        assert!(calls > 3, "it took several calls");
        assert_eq!(ranges, whole.ranges);
        // A unit not here stops it there, kept as part way, nothing more now.
        let t = tally(0, None, settled, usize::MAX, None, |h| (h < 7).then_some(1));
        assert_eq!((t.ranges.len(), t.part, t.more), (0, Some((7, 7)), false));
        // `most` ranges at a time still holds.
        let t = tally(0, None, settled, 2, None, size);
        assert_eq!((t.ranges.len(), t.more), (2, true));
    }

    /// With measuring left, a round still starts sealing first, and its measuring keeps to the round's time.
    #[test]
    fn a_round_with_measuring_left_still_starts_sealing() {
        let order = std::cell::RefCell::new(Vec::new());
        let t0 = Instant::now();
        seal_then_measure(
            false,
            || order.borrow_mut().push("seal"),
            |measuring| {
                assert!(measuring);
                order.borrow_mut().push("measure");
                // A family with years of ranges left, on a slow disk: the round's time stops it.
                let t = tally(0, None, u64::MAX / 2, usize::MAX, Some(Instant::now() + MEASURE_BUDGET), |_| {
                    std::thread::sleep(Duration::from_micros(100));
                    Some(1)
                });
                assert!(t.more && t.part.is_some());
            },
        );
        assert_eq!(*order.borrow(), vec!["seal", "measure"]);
        assert!(t0.elapsed() < MEASURE_BUDGET + Duration::from_secs(1), "the round ends near its time, the next goes on");
    }

    /// Each state is reachable and says which it is: sealing over everything, then waiting for space, a failed run,
    /// more to seal, measuring, the first round not run yet, idle.
    #[test]
    fn earn_states_tell_sealing_measuring_queued_and_waiting_apart() {
        let code = |sealing, sealer, measuring| state_of(sealing, None, sealer, measuring, "waiting for disk space to seal Pepecoin blocks").0;
        assert_eq!(code(Some("pep blocks 0..=999"), Sealer::Queued, Some("Pepecoin coins")), "sealing");
        assert_eq!(state_of(Some("pep blocks 0..=999"), None, Sealer::Queued, None, "").1, "sealing pep blocks 0..=999");
        assert_eq!(code(None, Sealer::Space, Some("Pepecoin coins")), "waiting_space");
        assert!(state_of(None, None, Sealer::Space, None, "waiting for disk space to seal Pepecoin blocks").1.contains("disk space"));
        assert_eq!(code(None, Sealer::Failed, None), "seal_failed");
        assert_eq!(code(None, Sealer::Queued, Some("Pepecoin coins")), "queued");
        assert_eq!(code(None, Sealer::CaughtUp, Some("Pepecoin coins")), "measuring");
        assert!(state_of(None, None, Sealer::CaughtUp, Some("Pepecoin coins"), "").1.contains("Pepecoin coins"));
        assert_eq!(code(None, Sealer::NotYet, None), "starting");
        assert_eq!(code(None, Sealer::CaughtUp, None), "idle");
    }

    /// While a chain installs, a round starts no sealing and measures nothing (it still attests and offers), and the
    /// state says what it waits for, over everything but a run finishing its batch.
    #[test]
    fn an_install_holds_sealing_and_measuring_and_says_so() {
        let order = std::cell::RefCell::new(Vec::new());
        seal_then_measure(true, || order.borrow_mut().push("seal"), |measuring| order.borrow_mut().push(if measuring { "measure" } else { "round only" }));
        assert_eq!(*order.borrow(), vec!["round only"]);
        let (code, why) = state_of(None, Some("Litecoin"), Sealer::Queued, Some("Pepecoin coins"), "");
        assert_eq!(code, "waiting_install");
        assert!(why.contains("Litecoin"), "{why}");
        assert_eq!(state_of(None, Some("Litecoin"), Sealer::Space, None, "low").0, "waiting_install");
        assert_eq!(state_of(Some("pep blocks 0..=999"), Some("Litecoin"), Sealer::Queued, None, "").0, "sealing", "a batch under way ends first");
        assert_eq!(state_of(None, None, Sealer::Queued, None, "").0, "queued", "once the install is done, sealing goes on");
    }

    /// A segment through its range's end with a full segment's bytes is one whose close is still owed.
    #[test]
    fn a_full_open_segment_is_known_as_owing_its_close() {
        let mut o = crate::arcseal::Open { chain: "peptest".into(), family: 0, first: 0, through: Some(RANGE - 1), bytes: 100, mask: [0; 32], dir: std::path::PathBuf::new() };
        assert!(o.is_full(RANGE, 100));
        assert!(!o.is_full(RANGE, 101), "short of a full segment: goes on into the next range");
        o.through = Some(RANGE - 2);
        assert!(!o.is_full(RANGE, 1));
        o.through = None;
        assert!(!o.is_full(RANGE, 0));
    }
}
