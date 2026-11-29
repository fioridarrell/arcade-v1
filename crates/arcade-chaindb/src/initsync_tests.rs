//! Init installs (initsync): headers agreed by several sources, blocks stored only and checked
//! against their headers, then the bulk build; the result equals a chain synced block by block.

use crate::db::*;
use crate::initsync::*;
use crate::schema::*;
use crate::sync::{BlockSource, Syncer};
use arcade_chain::encode::write_varint;
use arcade_chain::hash::{merkle_root, sha256d};
use arcade_chain::p2p::HeaderEntry;
use arcade_chain::params::{BlockRules, ChainParams, ValueRules, BITCOIN_BLOCK_RULES, BITCOIN_MAIN, SCRIPT_WITNESS};
use arcade_chain::pow::{meets_target, try_pow_hash, PowAlgo};
use arcade_chain::{Block, Format, Hash256, Header, Tx};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

const T0: u32 = 1_600_000_000;
const EASY: u32 = 0x207fffff;

/// A block of `txs` on `prev`, mined (sha256d, easy target).
fn mine(prev: Hash256, txs: &[Tx], height: u32) -> Block {
    let ids: Vec<Hash256> = txs.iter().map(|t| t.txid).collect();
    let mut header = Header { version: 1, prev, merkle_root: merkle_root(&ids), time: T0 + 60 * height, bits: EASY, nonce: 0 };
    while try_pow_hash(PowAlgo::Sha256d, &header.encode()).is_some_and(|h| !meets_target(&h, EASY)) {
        header.nonce += 1;
    }
    let mut raw = header.encode().to_vec();
    write_varint(&mut raw, txs.len() as u64);
    for t in txs {
        raw.extend_from_slice(&t.raw);
    }
    Block::parse(&raw).unwrap()
}

/// The coin-set test chain (coreimport_tests::chain: coinbases, spends, OP_RETURNs), mined.
fn chain(n: u32) -> Vec<Block> {
    let mut out: Vec<Block> = Vec::new();
    for (h, b) in crate::coreimport_tests::chain(n).into_iter().enumerate() {
        let prev = out.last().map(|x| x.hash()).unwrap_or(Hash256::ZERO);
        out.push(mine(prev, &b.txs, h as u32));
    }
    out
}

fn coinbase(tag: u32, extra_out: Option<Vec<u8>>, witness_nonce: bool) -> Tx {
    let mut o = 1i32.to_le_bytes().to_vec();
    if witness_nonce {
        o.extend_from_slice(&[0, 1]);
    }
    write_varint(&mut o, 1);
    o.extend_from_slice(&[0; 32]);
    o.extend_from_slice(&u32::MAX.to_le_bytes());
    write_varint(&mut o, 4);
    o.extend_from_slice(&tag.to_le_bytes());
    o.extend_from_slice(&u32::MAX.to_le_bytes());
    let outs: Vec<(u64, Vec<u8>)> = std::iter::once((50, vec![0x51, tag as u8])).chain(extra_out.map(|s| (0, s))).collect();
    write_varint(&mut o, outs.len() as u64);
    for (v, s) in &outs {
        o.extend_from_slice(&v.to_le_bytes());
        write_varint(&mut o, s.len() as u64);
        o.extend_from_slice(s);
    }
    if witness_nonce {
        write_varint(&mut o, 1);
        write_varint(&mut o, 32);
        o.extend_from_slice(&[0; 32]);
    }
    o.extend_from_slice(&0u32.to_le_bytes());
    Tx::parse(&o).unwrap()
}

/// A transaction spending `prev`:0, with a witness or (stripped) without one.
fn spend(prev: Hash256, witness: bool) -> Tx {
    let mut o = 2i32.to_le_bytes().to_vec();
    if witness {
        o.extend_from_slice(&[0, 1]);
    }
    write_varint(&mut o, 1);
    o.extend_from_slice(&prev.0);
    o.extend_from_slice(&0u32.to_le_bytes());
    write_varint(&mut o, 0);
    o.extend_from_slice(&u32::MAX.to_le_bytes());
    write_varint(&mut o, 1);
    o.extend_from_slice(&40u64.to_le_bytes());
    write_varint(&mut o, 2);
    o.extend_from_slice(&[0x51, 0x52]);
    if witness {
        write_varint(&mut o, 2);
        write_varint(&mut o, 3);
        o.extend_from_slice(&[1, 2, 3]);
        write_varint(&mut o, 1);
        o.push(0x51);
    }
    o.extend_from_slice(&0u32.to_le_bytes());
    Tx::parse(&o).unwrap()
}

fn params(genesis: &Block, tweak: impl FnOnce(&mut ChainParams)) -> &'static ChainParams {
    let mut p = BITCOIN_MAIN.clone();
    // Made-up chains: no coin or block rules (consensus has its own tests).
    p.value_rules = None;
    p.block_rules = None;
    p.genesis = Box::leak(genesis.hash().to_hex().into_boxed_str());
    p.genesis_header = "";
    p.pow_limit_bits = EASY;
    p.checkpoints = &[];
    p.min_chain_work = "";
    // The init checkpoint: the made-up genesis (tests of the floor move it).
    p.init_checkpoint = Some((0, p.genesis));
    tweak(&mut p);
    Box::leak(Box::new(p))
}

/// A source holding some blocks: honest, or one that damages what it sends.
#[derive(Clone)]
struct Src {
    headers: Vec<Header>,
    blocks: HashMap<Hash256, Vec<u8>>,
    /// Send each block with one byte of its last transaction changed (merkle root no longer matches).
    corrupt: bool,
    /// Send this instead of the block with that hash.
    swap: HashMap<Hash256, Vec<u8>>,
    asked: usize,
    /// Answer every headers request with nothing.
    mute: bool,
    /// Send each header this many times over (1: once), as a source wasting bandwidth would.
    repeat: usize,
}

impl Src {
    fn new(blocks: &[Block]) -> Src {
        Src { headers: blocks.iter().map(|b| b.header).collect(), blocks: blocks.iter().map(|b| (b.hash(), b.encode())).collect(), corrupt: false, swap: HashMap::new(), asked: 0, mute: false, repeat: 1 }
    }
}

impl BlockSource for Src {
    fn get_headers(&mut self, locator: &[Hash256]) -> Result<Vec<HeaderEntry>, String> {
        if self.mute {
            return Ok(vec![]);
        }
        let ids: Vec<Hash256> = self.headers.iter().map(|h| h.hash()).collect();
        let from = locator.iter().find_map(|l| ids.iter().position(|x| x == l)).map(|i| i + 1).unwrap_or(0);
        let r = self.repeat.max(1);
        Ok(self.headers[from..].iter().take(2000 / r).flat_map(|h| std::iter::repeat_n(HeaderEntry { header: *h, auxpow: None }, r)).collect())
    }
    fn get_blocks(&mut self, hashes: &[Hash256]) -> Result<Vec<Vec<u8>>, String> {
        self.asked += hashes.len();
        hashes
            .iter()
            .map(|h| {
                if let Some(x) = self.swap.get(h) {
                    return Ok(x.clone());
                }
                let mut raw = self.blocks.get(h).cloned().ok_or_else(|| format!("no block {h}"))?;
                if self.corrupt {
                    let n = raw.len();
                    raw[n - 5] ^= 1;
                }
                Ok(raw)
            })
            .collect()
    }
    fn describe(&self) -> String {
        "test".into()
    }
}

/// A test's directory, holding the lock that lets one of these tests run at a time: each chain file reserves 4 TiB
/// of address space (CHAIN_SCHEMA.max_size), and many of them open at once on a many-core machine ran out of it
/// (Mdbx(OutOfMemory) at open). A second directory in the same test doesn't wait on its own lock.
struct TestDir {
    dir: tempfile::TempDir,
    _turn: Option<std::sync::MutexGuard<'static, ()>>,
}

impl std::ops::Deref for TestDir {
    type Target = tempfile::TempDir;
    fn deref(&self) -> &tempfile::TempDir {
        &self.dir
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        if self._turn.is_some() {
            HELD.with(|h| h.set(false));
        }
    }
}

static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
thread_local!(static HELD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });

fn tmpdir() -> TestDir {
    let turn = (!HELD.with(|h| h.get())).then(|| {
        let g = TURN.lock().unwrap_or_else(|e| e.into_inner());
        HELD.with(|h| h.set(true));
        g
    });
    TestDir { dir: tempfile::tempdir().unwrap(), _turn: turn }
}

fn open(dir: &Path) -> ChainDb {
    ChainDb::open(dir.join("chain.mdbx")).unwrap()
}

fn table(db: &ChainDb, t: &str) -> Vec<(Vec<u8>, Vec<u8>)> {
    db.scan_all(t).unwrap()
}

fn round(db: &ChainDb, p: &'static ChainParams, srcs: &mut [(&str, &mut Src)]) -> Agreement {
    let s = Syncer::new(db, p);
    let mut v: Vec<(String, &mut dyn BlockSource)> = srcs.iter_mut().map(|(k, s)| (k.to_string(), &mut **s as &mut dyn BlockSource)).collect();
    db.init_headers_round(&s, &mut v, &AtomicBool::new(false)).unwrap()
}

fn begin(db: &ChainDb, p: &'static ChainParams, src: &mut Src) {
    Syncer::new(db, p).ensure_genesis(src).unwrap();
    db.init_start(p.chain_no).unwrap();
}

fn build(db: &ChainDb, p: &'static ChainParams, tmp: &Path, tail: u32) -> Built {
    build_with(db, p, tmp, tail, usize::MAX).unwrap()
}

/// The build with a coin budget (0: the coin set is derived on disk).
fn build_with(db: &ChainDb, p: &'static ChainParams, tmp: &Path, tail: u32, budget: usize) -> arcade_store::Result<Built> {
    db.init_build(p, tail, 2, budget, tmp, &AtomicBool::new(false), &mut |_| {})
}

/// The tail the build leaves: connected the normal way.
fn finish_normally(db: &ChainDb, p: &'static ChainParams, src: &mut Src) {
    let s = Syncer::new(db, p);
    while s.sync_headers_once(src).unwrap() > 0 {}
    s.sync_blocks(src, 100_000, 50).unwrap();
}

fn same_as(db: &ChainDb, reference: &ChainDb, what: &str) {
    for t in [OUTPUTS, TXS, HEIGHT, HEADERS, BLOCK_TX, BLOCK_META] {
        assert!(table(db, t) == table(reference, t), "table {t} ({what})");
    }
}

fn reference(dir: &Path, p: &'static ChainParams, blocks: &[Block]) -> ChainDb {
    let r = ChainDb::open(dir.join("ref.mdbx")).unwrap();
    r.connect_blocks(p, blocks).unwrap();
    r
}

#[test]
fn an_init_install_ends_as_a_normal_sync() {
    let blocks = chain(40);
    let p = params(&blocks[0], |_| {});
    let c = p.chain_no;
    let d = tmpdir();
    let r = reference(d.path(), p, &blocks);
    let db = open(d.path());
    let (mut a, mut b, mut x) = (Src::new(&blocks), Src::new(&blocks), Src::new(&blocks));
    begin(&db, p, &mut a);
    assert_eq!(db.init_phase(c).unwrap(), Some(Phase::Headers));
    let ag = round(&db, p, &mut [("a", &mut a), ("b", &mut b), ("x", &mut x)]);
    assert!(ag.done(), "{}", ag.text());
    assert_eq!((ag.height, ag.new_headers), (40, 40));
    db.set_init_phase(c, Phase::Blocks).unwrap();
    assert_eq!(db.init_missing(c).unwrap().len(), 40);
    assert_eq!(db.init_fetch_blocks(p, &mut [&mut a as &mut dyn BlockSource, &mut b as &mut dyn BlockSource], 7, &AtomicBool::new(false)).unwrap(), 40);
    assert!(db.init_missing(c).unwrap().is_empty());
    // Nothing connected, nothing indexed: the tip is still genesis.
    assert_eq!(db.tip(c).unwrap().unwrap().height, 0);
    assert!(table(&db, OUTPUTS).is_empty());
    // Headers again: nothing new, so on to the build.
    let ag = round(&db, p, &mut [("a", &mut a), ("b", &mut b), ("x", &mut x)]);
    assert!(ag.done() && ag.new_headers == 0);
    db.set_init_phase(c, Phase::Build).unwrap();
    let built = build(&db, p, &d.path().join("tmp"), 5);
    assert_eq!(built.height, 35);
    assert_eq!(db.init_phase(c).unwrap(), Some(Phase::Done));
    assert!(!db.init_active(c));
    assert_eq!(db.tip(c).unwrap().unwrap().height, 35);
    assert!(db.addresses_pending(c).unwrap());
    finish_normally(&db, p, &mut a);
    assert_eq!(db.tip(c).unwrap(), r.tip(c).unwrap());
    same_as(&db, &r, "init install");
    assert_eq!(db.coin_totals(c).unwrap(), r.coin_totals(c).unwrap());
}

#[test]
fn blocks_stored_in_any_order_give_the_same_coins() {
    let blocks = chain(30);
    let p = params(&blocks[0], |_| {});
    let c = p.chain_no;
    let d = tmpdir();
    let r = reference(d.path(), p, &blocks);
    let db = open(d.path());
    let mut a = Src::new(&blocks);
    begin(&db, p, &mut a);
    round(&db, p, &mut [("a", &mut a)]);
    let mut todo = db.init_missing(c).unwrap();
    todo.reverse();
    todo.rotate_left(11);
    for ch in todo.chunks(4) {
        let raws = a.get_blocks(ch).unwrap();
        assert_eq!(db.init_store(p, ch, &raws).unwrap().stored, ch.len());
    }
    // Stored in any order, numbered by height: the main chain's block numbers run in height
    // order, as a block-by-block sync leaves them (the compressed index needs that).
    let bs: Vec<u32> = blocks[1..].iter().map(|b| db.stored_b(c, &b.hash()).unwrap().unwrap()).collect();
    assert!(bs.windows(2).all(|w| w[1] == w[0] + 1), "{bs:?}");
    assert!(bs[0] > db.stored_b(c, &blocks[0].hash()).unwrap().unwrap());
    build(&db, p, &d.path().join("tmp"), 0);
    let (x, y) = (db.tip(c).unwrap().unwrap(), r.tip(c).unwrap().unwrap());
    assert_eq!((x.hash, x.height), (y.hash, y.height));
    assert_eq!(db.coin_totals(c).unwrap(), r.coin_totals(c).unwrap());
    for b in &blocks[1..] {
        for t in &b.txs {
            for v in 0..t.outputs.len() as u32 {
                let op = arcade_chain::OutPoint { txid: t.txid, vout: v };
                assert_eq!(db.coin(p, &op).unwrap(), r.coin(p, &op).unwrap());
            }
            assert!(db.tx_location(p, &t.txid).unwrap().is_some());
        }
    }
}

#[test]
fn agreement_needs_three_independent_sources_on_one_tip() {
    let blocks = chain(20);
    let p = params(&blocks[0], |_| {});
    let d = tmpdir();
    let db = open(d.path());
    // A shorter branch from 17: its source has another tip.
    let mut fork = blocks[..=17].to_vec();
    for h in 18..=19 {
        let prev = fork.last().unwrap().hash();
        fork.push(mine(prev, &[coinbase(1000 + h, None, false)], h));
    }
    let (mut a, mut b, mut f, mut a2, mut e) = (Src::new(&blocks), Src::new(&blocks), Src::new(&fork), Src::new(&blocks), Src::new(&blocks));
    begin(&db, p, &mut a);
    let ag = round(&db, p, &mut [("a", &mut a), ("f", &mut f), ("b", &mut b)]);
    assert_eq!(ag.height, 20);
    assert_eq!(ag.agree, vec!["a".to_string(), "b".to_string()]);
    assert!(ag.differ.iter().any(|x| x.starts_with("f:")), "{:?}", ag.differ);
    assert!(!ag.done());
    // The same source twice (one key) still counts once.
    let ag = round(&db, p, &mut [("a", &mut a), ("f", &mut f), ("b", &mut b), ("a", &mut a2)]);
    assert!(!ag.done());
    let ag = round(&db, p, &mut [("a", &mut a), ("f", &mut f), ("b", &mut b), ("e", &mut e)]);
    assert!(ag.done(), "{}", ag.text());
    // Asked from our best header's parent: one block behind sends nothing, which never agrees.
    let parent = blocks[19].hash();
    let mut behind = Src::new(&blocks[..20]);
    assert!(!agrees(p, &ag.best, &behind.get_headers(&[parent]).unwrap()));
    // One ahead sends our best header first: it agrees.
    let next = mine(blocks[20].hash(), &[coinbase(77, None, false)], 21);
    let mut ahead = Src::new(&[blocks.clone(), vec![next]].concat());
    assert!(agrees(p, &ag.best, &ahead.get_headers(&[parent]).unwrap()));
    // A source that answers nothing to anything isn't heard as agreeing.
    let mut mute = Src::new(&blocks);
    mute.mute = true;
    let ag = round(&db, p, &mut [("a", &mut a), ("b", &mut b), ("m", &mut mute)]);
    assert_eq!(ag.agree, vec!["a".to_string(), "b".to_string()]);
    assert!(!ag.done(), "{}", ag.text());
    // Total work below the chain's minimum: not done however many agree.
    let p2 = params(&blocks[0], |p| p.min_chain_work = "00000000000000000000000000000000000000000000000000000000ffffffff");
    let d2 = tmpdir();
    let db2 = open(d2.path());
    begin(&db2, p2, &mut a);
    let ag = round(&db2, p2, &mut [("a", &mut a), ("b", &mut b), ("e", &mut e)]);
    assert_eq!(ag.agree.len(), 3);
    assert!(!ag.work_ok && !ag.done());
}

#[test]
fn bad_blocks_are_refused_and_fetched_again() {
    let blocks = chain(12);
    let p = params(&blocks[0], |_| {});
    let c = p.chain_no;
    let d = tmpdir();
    let db = open(d.path());
    let mut good = Src::new(&blocks);
    begin(&db, p, &mut good);
    round(&db, p, &mut [("a", &mut good)]);
    // A wrong merkle root, and a block not asked for: refused, nothing stored.
    let mut bad = Src::new(&blocks);
    bad.corrupt = true;
    let want = [blocks[3].hash()];
    let r = db.init_store(p, &want, bad.get_blocks(&want).unwrap()).unwrap();
    assert_eq!((r.stored, r.again.len(), r.refused.len()), (0, 1, 1));
    assert!(r.refused[0].1.contains("merkle"), "{:?}", r.refused);
    let r = db.init_store(p, &want, &[blocks[4].encode()]).unwrap();
    assert_eq!((r.stored, r.refused.len()), (0, 1));
    assert_eq!(db.stored_b(c, &blocks[3].hash()).unwrap(), Some(0));
    // The blocks phase takes each batch again from the next source.
    let mut liar = Src::new(&blocks);
    liar.swap.insert(blocks[7].hash(), blocks[8].encode());
    let n = db.init_fetch_blocks(p, &mut [&mut bad as &mut dyn BlockSource, &mut liar as &mut dyn BlockSource, &mut good as &mut dyn BlockSource], 3, &AtomicBool::new(false)).unwrap();
    assert_eq!(n, 12);
    assert!(db.init_missing(c).unwrap().is_empty());
    for b in &blocks[1..] {
        assert_eq!(db.block_raw(c, &b.hash()).unwrap(), Some(b.encode()));
    }
}

#[test]
fn a_block_with_its_witnesses_stripped_is_refused() {
    let g = mine(Hash256::ZERO, &[coinbase(0, None, false)], 0);
    let b1 = mine(g.hash(), &[coinbase(1, None, false)], 1);
    // Block 2: a transaction with a witness, committed to in the coinbase (BIP141).
    let full = spend(b1.txs[0].txid, true);
    let stripped = spend(b1.txs[0].txid, false);
    assert_eq!(full.txid, stripped.txid);
    let nonce = [0u8; 32];
    let mut buf = merkle_root(&[Hash256::ZERO, sha256d(&full.raw)]).0.to_vec();
    buf.extend_from_slice(&nonce);
    let mut commit = vec![0x6a, 0x24, 0xaa, 0x21, 0xa9, 0xed];
    commit.extend_from_slice(&sha256d(&buf).0);
    let cb_full = coinbase(2, Some(commit.clone()), true);
    let cb_stripped = coinbase(2, Some(commit), false);
    let b2 = mine(b1.hash(), &[cb_full.clone(), full], 2);
    let b2_stripped = {
        let mut raw = b2.header.encode().to_vec();
        write_varint(&mut raw, 2);
        raw.extend_from_slice(&cb_stripped.raw);
        raw.extend_from_slice(&stripped.raw);
        raw
    };
    let blocks = vec![g.clone(), b1, b2.clone()];
    let witness_rules = BlockRules { script_flags: |_| SCRIPT_WITNESS, ..BITCOIN_BLOCK_RULES };
    let p = params(&g, |p| p.block_rules = Some(witness_rules));
    let c = p.chain_no;
    let d = tmpdir();
    let db = open(d.path());
    let mut good = Src::new(&blocks);
    begin(&db, p, &mut good);
    round(&db, p, &mut [("a", &mut good)]);
    // Same txids, same merkle root: only the witness commitment tells.
    assert!(Block::parse(&b2_stripped).unwrap().check().is_ok());
    let want = [b2.hash()];
    let r = db.init_store(p, &want, [&b2_stripped]).unwrap();
    assert_eq!(r.stored, 0, "a stripped block must not be stored");
    assert!(r.refused[0].1.contains("witness"), "{:?}", r.refused);
    let mut stripper = Src::new(&blocks);
    stripper.swap.insert(b2.hash(), b2_stripped);
    db.init_fetch_blocks(p, &mut [&mut stripper as &mut dyn BlockSource, &mut good as &mut dyn BlockSource], 2, &AtomicBool::new(false)).unwrap();
    assert_eq!(db.block_raw(c, &b2.hash()).unwrap(), Some(b2.encode()));
}

#[test]
fn an_init_install_resumes_in_each_phase() {
    let blocks = chain(40);
    let p = params(&blocks[0], |_| {});
    let c = p.chain_no;
    let d = tmpdir();
    let r = reference(d.path(), p, &blocks);
    let tmp = d.path().join("tmp");
    let (mut a, mut b, mut x) = (Src::new(&blocks), Src::new(&blocks), Src::new(&blocks));
    {
        // Headers: a source with only the first 25 stops the round short.
        let db = open(d.path());
        begin(&db, p, &mut a);
        let mut short = Src::new(&blocks[..=25]);
        let ag = round(&db, p, &mut [("s", &mut short)]);
        assert_eq!(ag.height, 25);
    }
    {
        let db = open(d.path());
        assert_eq!(db.init_phase(c).unwrap(), Some(Phase::Headers));
        let ag = round(&db, p, &mut [("a", &mut a), ("b", &mut b), ("x", &mut x)]);
        assert!(ag.done());
        assert_eq!(ag.new_headers, 15);
        db.set_init_phase(c, Phase::Blocks).unwrap();
        // Blocks: a source with only blocks up to 20; the rest stay missing.
        let mut half = Src::new(&blocks[..=20]);
        assert!(db.init_fetch_blocks(p, &mut [&mut half as &mut dyn BlockSource], 5, &AtomicBool::new(false)).is_err());
        assert_eq!(db.init_missing(c).unwrap().len(), 20);
    }
    {
        let db = open(d.path());
        assert_eq!(db.init_phase(c).unwrap(), Some(Phase::Blocks));
        assert_eq!(db.init_fetch_blocks(p, &mut [&mut a as &mut dyn BlockSource], 5, &AtomicBool::new(false)).unwrap(), 20);
        db.set_init_phase(c, Phase::Build).unwrap();
        // Build: stopped while deriving the coin set (in the one pass over the blocks).
        let stop = AtomicBool::new(false);
        let e = db.init_build(p, 3, 2, usize::MAX, &tmp, &stop, &mut |s| {
            if s.contains("coin set") || s.contains("block 20 of") {
                stop.store(true, Ordering::Relaxed);
            }
        });
        assert!(e.is_err());
        assert_eq!(db.tip(c).unwrap().unwrap().height, 0, "the tip moves only at the end");
        assert_eq!(db.init_built(c), vec!["main".to_string()], "the tx index is written after the pass");
    }
    let db = open(d.path());
    assert_eq!(db.init_phase(c).unwrap(), Some(Phase::Build));
    assert_eq!(build(&db, p, &tmp, 3).height, 37);
    finish_normally(&db, p, &mut a);
    same_as(&db, &r, "resumed init install");
}

/// The test chain's own rules, switched on: a subsidy (`subsidy`), coinbase maturity 0, sizes,
/// versions and lock times; scripts aren't run (the test scripts aren't signed).
fn ruled(g: &Block, subsidy: fn(u32, &Hash256) -> u64) -> &'static ChainParams {
    params(g, |p| {
        p.value_rules = Some(ValueRules { max_money: 21_000_000 * 100_000_000, subsidy, maturity: |_| 0, pegout_maturity: 0, coinbase_rule: None, stake_reward: None, enforced: true });
        p.block_rules = Some(BlockRules { script_flags: |_| 0, bip34_height: u32::MAX, min_version: |_| 1, version_rule: None, scripts: false, ..BITCOIN_BLOCK_RULES });
    })
}

/// Headers agreed, every block stored, the phase at build.
fn stored_all(db: &ChainDb, p: &'static ChainParams, blocks: &[Block]) {
    let mut a = Src::new(blocks);
    begin(db, p, &mut a);
    round(db, p, &mut [("a", &mut a)]);
    db.init_fetch_blocks(p, &mut [&mut a as &mut dyn BlockSource], 7, &AtomicBool::new(false)).unwrap();
    db.set_init_phase(p.chain_no, Phase::Build).unwrap();
}

#[test]
fn the_build_checks_the_rules_and_ends_as_a_normal_sync() {
    let blocks = chain(40);
    let p = ruled(&blocks[0], |_, _| 1_000_000);
    let c = p.chain_no;
    let d = tmpdir();
    let r = reference(d.path(), p, &blocks);
    let db = open(d.path());
    stored_all(&db, p, &blocks);
    // Until it is built, its coins and addresses aren't answered.
    let op = arcade_chain::OutPoint { txid: blocks[1].txs[0].txid, vout: 0 };
    assert!(db.coin(p, &op).is_err());
    assert!(db.coins_for_script(p, &blocks[1].txs[0].outputs[0].script_pubkey).is_err());
    assert!(db.history_for_script(c, &blocks[1].txs[0].outputs[0].script_pubkey).is_err());
    let built = build(&db, p, &d.path().join("tmp"), 5);
    assert_eq!((built.height, built.refetch), (35, 0));
    assert!(db.coin(p, &op).is_ok());
    assert!(built.timing.iter().any(|l| l.starts_with("build rules:") && l.contains("blocks/s")), "{:?}", built.timing);
    assert!(built.rules_checked >= 35, "every block's rules checked: {}", built.rules_checked);
    assert!(db.init_built(c).contains(&"rules".to_string()));
    finish_normally(&db, p, &mut Src::new(&blocks));
    same_as(&db, &r, "init install with the rules on");
}

#[test]
fn a_block_the_rules_refuse_is_fetched_again_once_then_the_build_stops() {
    let blocks = chain(20);
    // Block 7's coinbase pays more than its subsidy.
    let p = ruled(&blocks[0], |h, _| if h == 7 { 1 } else { 1_000_000 });
    let c = p.chain_no;
    let d = tmpdir();
    let tmp = d.path().join("tmp");
    let db = open(d.path());
    stored_all(&db, p, &blocks);
    let built = build(&db, p, &tmp, 0);
    assert_eq!(built.refetch, 1);
    assert_eq!(db.init_phase(c).unwrap(), Some(Phase::Blocks));
    assert_eq!(db.stored_b(c, &blocks[7].hash()).unwrap(), Some(0), "its body was dropped");
    assert_eq!(db.init_missing(c).unwrap(), vec![blocks[7].hash()]);
    assert!(db.init_built(c).is_empty(), "the build starts over");
    // ...with a target fixed afresh and the rules checked afresh, the old join undone.
    assert_eq!(db.state_text(c, INIT_TO).unwrap(), None);
    assert_eq!(db.state_text(c, INIT_RULES_TO).unwrap(), None);
    assert!(table(&db, HEIGHT).len() <= 1, "only genesis keeps a height row");
    assert_eq!(db.tip(c).unwrap().unwrap().height, 0);
    assert!(table(&db, OUTPUTS).is_empty(), "no coin is written before the rules pass");
    // Fetched again (the same block: it is the chain's own), refused again: the build stops.
    let mut a = Src::new(&blocks);
    assert_eq!(db.init_fetch_blocks(p, &mut [&mut a as &mut dyn BlockSource], 7, &AtomicBool::new(false)).unwrap(), 1);
    db.set_init_phase(c, Phase::Build).unwrap();
    let e = build_with(&db, p, &tmp, 0, usize::MAX).unwrap_err();
    assert!(matches!(e, arcade_store::StoreError::InvalidBlock { .. }), "{e}");
    assert!(e.to_string().contains("break the chain's rules"), "{e}");
    assert_eq!(db.tip(c).unwrap().unwrap().height, 0);
    assert!(table(&db, OUTPUTS).is_empty());
}

#[test]
fn the_coin_set_derived_on_disk_ends_as_a_normal_sync() {
    let blocks = chain(40);
    let p = params(&blocks[0], |_| {});
    let d = tmpdir();
    let r = reference(d.path(), p, &blocks);
    let db = open(d.path());
    stored_all(&db, p, &blocks);
    let built = build_with(&db, p, &d.path().join("tmp"), 5, 0).unwrap();
    assert!(built.on_disk);
    assert_eq!(built.height, 35);
    finish_normally(&db, p, &mut Src::new(&blocks));
    same_as(&db, &r, "coin set derived on disk");
}

#[test]
fn a_spend_of_an_output_made_later_in_its_block_is_refused_in_memory_and_on_disk() {
    let g = mine(Hash256::ZERO, &[coinbase(0, None, false)], 0);
    let b1 = mine(g.hash(), &[coinbase(1, None, false)], 1);
    let earlier = spend(b1.txs[0].txid, false);
    let later = spend(earlier.txid, false);
    for (in_order, budget) in [(true, usize::MAX), (true, 0), (false, usize::MAX), (false, 0)] {
        let txs = if in_order { vec![coinbase(2, None, false), earlier.clone(), later.clone()] } else { vec![coinbase(2, None, false), later.clone(), earlier.clone()] };
        let b2 = mine(b1.hash(), &txs, 2);
        let blocks = vec![g.clone(), b1.clone(), b2];
        let p = params(&g, |_| {});
        let d = tmpdir();
        let db = open(d.path());
        stored_all(&db, p, &blocks);
        let r = build_with(&db, p, &d.path().join("tmp"), 0, budget);
        if in_order {
            let b = r.unwrap();
            assert_eq!((b.height, b.on_disk), (2, budget == 0));
        } else {
            let e = r.unwrap_err();
            assert!(matches!(e, arcade_store::StoreError::InvalidBlock { .. }), "budget {budget}: {e}");
            assert!(e.to_string().contains("never made"), "{e}");
            assert!(table(&db, OUTPUTS).is_empty(), "budget {budget}: nothing written");
            assert_eq!(db.tip(p.chain_no).unwrap().unwrap().height, 0);
        }
    }
}

#[test]
fn junk_after_the_transactions_or_a_bad_auxpow_is_refused() {
    let blocks = chain(3);
    let p = params(&blocks[0], |_| {});
    let d = tmpdir();
    let db = open(d.path());
    let mut a = Src::new(&blocks);
    begin(&db, p, &mut a);
    round(&db, p, &mut [("a", &mut a)]);
    // Junk appended: same txids, same merkle root, byte-identical rebuild.
    let b = &blocks[2];
    let mut raw = b.encode();
    raw.extend_from_slice(&[7u8; 100]);
    let r = db.init_store(p, &[b.hash()], &[raw]).unwrap();
    assert_eq!(r.stored, 0);
    assert!(r.refused[0].1.contains("after its transactions"), "{:?}", r.refused);
    // A merge-mined block whose own AuxPoW doesn't prove anything.
    let pa = params(&blocks[0], |p| p.format = Format { auxpow: true, ..Format::BITCOIN });
    let cb = coinbase(9, None, false);
    let header = Header { version: 1 | 0x100, prev: b.hash(), merkle_root: merkle_root(&[cb.txid]), time: T0, bits: EASY, nonce: 0 };
    let mut raw = header.encode().to_vec();
    raw.extend_from_slice(&cb.raw);
    raw.extend_from_slice(&[0u8; 32]);
    for _ in 0..2 {
        write_varint(&mut raw, 0);
        raw.extend_from_slice(&0u32.to_le_bytes());
    }
    raw.extend_from_slice(&Header { version: 1, prev: Hash256::ZERO, merkle_root: Hash256::ZERO, time: T0, bits: EASY, nonce: 0 }.encode());
    write_varint(&mut raw, 1);
    raw.extend_from_slice(&cb.raw);
    let blk = Block::parse_with(&raw, &pa.format).unwrap();
    assert!(blk.auxpow.is_some());
    let r = db.init_store(pa, &[blk.hash()], &[raw]).unwrap();
    assert_eq!(r.stored, 0);
    assert!(r.refused[0].1.contains("AuxPoW"), "{:?}", r.refused);
}

#[test]
fn block_numbers_follow_heights_even_when_the_best_chain_moves() {
    let blocks = chain(12);
    let p = params(&blocks[0], |_| {});
    let c = p.chain_no;
    // A longer branch from 8: once its headers arrive it is the best chain.
    let mut fork = blocks[..=8].to_vec();
    for h in 9..=13 {
        let prev = fork.last().unwrap().hash();
        fork.push(mine(prev, &[coinbase(900 + h, None, false)], h));
    }
    let d = tmpdir();
    let r = reference(d.path(), p, &fork);
    let db = open(d.path());
    let mut a = Src::new(&blocks);
    begin(&db, p, &mut a);
    round(&db, p, &mut [("a", &mut a)]);
    // Stored newest first.
    let mut todo = db.init_missing(c).unwrap();
    todo.reverse();
    let raws = a.get_blocks(&todo).unwrap();
    assert_eq!(db.init_store(p, &todo, &raws).unwrap().stored, 12);
    let b9 = db.stored_b(c, &blocks[9].hash()).unwrap().unwrap();
    // The branch: its blocks take the numbers of their heights, the old ones' bodies go.
    let mut f = Src::new(&fork);
    let ag = round(&db, p, &mut [("f", &mut f)]);
    assert_eq!(ag.height, 13);
    assert_eq!(db.init_fetch_blocks(p, &mut [&mut f as &mut dyn BlockSource], 2, &AtomicBool::new(false)).unwrap(), 5);
    assert_eq!(db.stored_b(c, &fork[9].hash()).unwrap(), Some(b9));
    for old in &blocks[9..=12] {
        assert_eq!(db.stored_b(c, &old.hash()).unwrap(), Some(0), "off the best chain: body dropped");
    }
    let bs: Vec<u32> = fork[1..].iter().map(|b| db.stored_b(c, &b.hash()).unwrap().unwrap()).collect();
    assert!(bs.windows(2).all(|w| w[1] == w[0] + 1), "{bs:?}");
    // And it builds as a block-by-block sync of the branch.
    db.set_init_phase(c, Phase::Build).unwrap();
    build(&db, p, &d.path().join("tmp"), 0);
    assert_eq!(db.tip(c).unwrap().unwrap().hash, fork[13].hash());
    assert_eq!(db.coin_totals(c).unwrap(), r.coin_totals(c).unwrap());
    for b in &fork[1..] {
        for t in &b.txs {
            assert_eq!(db.tx_location(p, &t.txid).unwrap().map(|x| x.0), db.stored_b(c, &b.hash()).unwrap());
        }
    }
}

/// A block on `prev` mined at `bits`.
fn mine_bits(prev: Hash256, txs: &[Tx], height: u32, bits: u32) -> Block {
    let ids: Vec<Hash256> = txs.iter().map(|t| t.txid).collect();
    let mut header = Header { version: 1, prev, merkle_root: merkle_root(&ids), time: T0 + 60 * height, bits, nonce: 0 };
    while try_pow_hash(PowAlgo::Sha256d, &header.encode()).is_some_and(|h| !meets_target(&h, bits)) {
        header.nonce += 1;
    }
    let mut raw = header.encode().to_vec();
    write_varint(&mut raw, txs.len() as u64);
    for t in txs {
        raw.extend_from_slice(&t.raw);
    }
    Block::parse(&raw).unwrap()
}

#[test]
fn a_source_feeding_a_low_work_branch_is_left_out_of_the_headers_round() {
    // Our chain at 16x the easiest work per block; a made-up branch from genesis at the easiest
    // (allowed: a block may be up to 4x easier than its parent), longer but with far less work.
    const HARD: u32 = 0x2007ffff;
    let g = mine(Hash256::ZERO, &[coinbase(0, None, false)], 0);
    let p = params(&g, |_| {});
    let mut good = vec![g.clone()];
    for h in 1..=40 {
        let prev = good.last().unwrap().hash();
        good.push(mine_bits(prev, &[coinbase(h, None, false)], h, HARD));
    }
    let mut low = vec![g.clone()];
    for h in 1..=(SIDE_BUDGET + 40) {
        let prev = low.last().unwrap().hash();
        low.push(mine_bits(prev, &[coinbase(5000 + h, None, false)], h, EASY));
    }
    // Ours first: the low branch is spam and its source is left out.
    let d = tmpdir();
    let db = open(d.path());
    let (mut a, mut l) = (Src::new(&good), Src::new(&low));
    begin(&db, p, &mut a);
    let ag = round(&db, p, &mut [("a", &mut a), ("l", &mut l)]);
    assert_eq!(ag.best, good[40].hash());
    assert!(ag.differ.iter().any(|x| x.starts_with("l: sent") && x.contains("less work")), "{:?}", ag.differ);
    assert!(!ag.differ.iter().any(|x| x.starts_with("a:")), "{:?}", ag.differ);
    // The low branch sent first: our chain still wins and its source is never counted against.
    let d = tmpdir();
    let db = open(d.path());
    let (mut a, mut l) = (Src::new(&good), Src::new(&low));
    begin(&db, p, &mut l);
    let ag = round(&db, p, &mut [("l", &mut l), ("a", &mut a)]);
    assert_eq!(ag.best, good[40].hash());
    assert!(!ag.differ.iter().any(|x| x.contains("less work")), "{:?}", ag.differ);
}

#[test]
fn headers_are_done_only_through_the_init_checkpoint() {
    let blocks = chain(30);
    let leak = |b: &Block| -> &'static str { Box::leak(b.hash().to_hex().into_boxed_str()) };
    // Checkpoint at 12 on this chain: done.
    let at12 = leak(&blocks[12]);
    let p = params(&blocks[0], |p| p.init_checkpoint = Some((12, at12)));
    let d = tmpdir();
    let db = open(d.path());
    let (mut a, mut b, mut e) = (Src::new(&blocks), Src::new(&blocks), Src::new(&blocks));
    begin(&db, p, &mut a);
    let ag = round(&db, p, &mut [("a", &mut a), ("b", &mut b), ("e", &mut e)]);
    assert!(ag.floor_ok && ag.done(), "{}", ag.text());
    // Checkpoint above every source's tip: not done, however many agree.
    let p2 = params(&blocks[0], |p| p.init_checkpoint = Some((40, at12)));
    let d2 = tmpdir();
    let db2 = open(d2.path());
    begin(&db2, p2, &mut a);
    let ag = round(&db2, p2, &mut [("a", &mut a), ("b", &mut b), ("e", &mut e)]);
    assert_eq!(ag.agree.len(), 3);
    assert!(!ag.floor_ok && !ag.done(), "{}", ag.text());
    assert!(ag.text().contains("release checkpoint"));
    // Another block named at 12: the sources' chain is refused at 12 and never gets through.
    let other = leak(&blocks[13]);
    let p3 = params(&blocks[0], |p| p.init_checkpoint = Some((12, other)));
    let d3 = tmpdir();
    let db3 = open(d3.path());
    begin(&db3, p3, &mut a);
    let ag = round(&db3, p3, &mut [("a", &mut a), ("b", &mut b), ("e", &mut e)]);
    assert!(ag.height < 12 && !ag.floor_ok && !ag.done(), "{}", ag.text());
    // No init checkpoint at all: never done.
    let p4 = params(&blocks[0], |p| p.init_checkpoint = None);
    let d4 = tmpdir();
    let db4 = open(d4.path());
    begin(&db4, p4, &mut a);
    let ag = round(&db4, p4, &mut [("a", &mut a), ("b", &mut b), ("e", &mut e)]);
    assert!(!ag.done());
}

#[test]
fn a_source_sending_far_more_header_bytes_than_it_brings_is_left_out() {
    let blocks = chain(30);
    let p = params(&blocks[0], |_| {});
    let d = tmpdir();
    let db = open(d.path());
    let (mut a, mut b) = (Src::new(&blocks), Src::new(&blocks));
    // 81 bytes a header, each sent 40 times: 3,240 bytes per new header, over the test's 1,000.
    let mut waste = Src::new(&blocks);
    waste.repeat = 40;
    begin(&db, p, &mut a);
    let ag = round(&db, p, &mut [("w", &mut waste), ("a", &mut a), ("b", &mut b)]);
    assert!(ag.differ.iter().any(|x| x.starts_with("w:") && x.contains("KiB of headers")), "{:?}", ag.differ);
    assert_eq!(ag.agree, vec!["a".to_string(), "b".to_string()]);
    // Sent a few times over, within the allowance: heard as usual.
    let d2 = tmpdir();
    let db2 = open(d2.path());
    let mut twice = Src::new(&blocks);
    twice.repeat = 2;
    begin(&db2, p, &mut a);
    let ag = round(&db2, p, &mut [("t", &mut twice), ("a", &mut a)]);
    assert!(ag.agree.contains(&"t".to_string()), "{}", ag.text());
}

#[test]
fn init_checkpoints_fence_headers_but_leave_scripts_checked() {
    use arcade_chain::params::ALL_CHAINS;
    for p in ALL_CHAINS.iter() {
        let Some((h, hash)) = p.init_floor() else { continue };
        assert_eq!(p.checkpoint_at(h), Some(hash), "{}", p.key);
        assert!(p.last_checkpoint(u32::MAX) >= Some(h), "{}", p.key);
        // assume_valid is only ever an older release checkpoint, never the init one.
        assert!(p.assume_valid().is_none_or(|a| p.checkpoints.iter().any(|(x, _)| *x == a)), "{}", p.key);
        if p.block_rules.is_some_and(|b| b.scripts) && p.assume_valid().is_none_or(|a| a < h) {
            assert!(crate::rules::script_flags(p, h, false).is_some(), "{}: scripts at the init checkpoint are checked", p.key);
        }
    }
}

#[test]
fn bitcoin_has_a_checkpoint_at_its_minimum_chain_work_block() {
    assert_eq!(BITCOIN_MAIN.last_checkpoint(u32::MAX), Some(691_719));
    assert_eq!(BITCOIN_MAIN.checkpoint_at(691_719).unwrap().to_hex(), "00000000000000000008a89e854d57e5667df88f1cdef6fde2fbca1de5b639ad");
    // A header fence only: every script is still checked.
    assert_eq!(BITCOIN_MAIN.assume_valid(), None);
    assert!(crate::rules::script_flags(&BITCOIN_MAIN, 500_000, false).is_some());
}

#[test]
fn a_stored_block_whose_header_we_lack_is_refused_not_checked_at_height_0() {
    let blocks = chain(3);
    let p = params(&blocks[0], |p| p.block_rules = Some(BlockRules { script_flags: |_| SCRIPT_WITNESS, ..BITCOIN_BLOCK_RULES }));
    let d = tmpdir();
    let db = open(d.path());
    let mut a = Src::new(&blocks[..2]);
    begin(&db, p, &mut a);
    round(&db, p, &mut [("a", &mut a)]);
    // Block 2's header never came: refused (it used to be checked as if at height 0).
    let e = crate::coreimport::check_stored_block(&db, p, &blocks[2].encode()).unwrap_err().to_string();
    assert!(e.contains("not in our header chain"), "{e}");
    assert!(crate::coreimport::check_stored_block(&db, p, &blocks[1].encode()).is_ok());
}

#[test]
fn a_build_target_the_best_chain_left_is_given_up_and_its_join_undone() {
    let blocks = chain(12);
    let p = params(&blocks[0], |_| {});
    let c = p.chain_no;
    let mut fork = blocks[..=8].to_vec();
    for h in 9..=13 {
        let prev = fork.last().unwrap().hash();
        fork.push(mine(prev, &[coinbase(900 + h, None, false)], h));
    }
    let d = tmpdir();
    let r = reference(d.path(), p, &fork);
    let db = open(d.path());
    stored_all(&db, p, &blocks);
    // A build that fixed its target on the old chain and joined it (step 1), then stopped.
    let old: Vec<Hash256> = blocks[1..].iter().map(|b| b.hash()).collect();
    db.join_main(p, &old, 0).unwrap();
    db.set_state_text(c, INIT_TO, Some(&format!("12:{}", blocks[12].hash().to_hex()))).unwrap();
    db.set_state_text(c, INIT_BUILT, Some("main")).unwrap();
    db.set_state_text(c, INIT_RULES_TO, Some("5")).unwrap();
    // The best header chain moves to the branch, whose blocks are stored.
    let mut f = Src::new(&fork);
    assert_eq!(round(&db, p, &mut [("f", &mut f)]).height, 13);
    db.init_fetch_blocks(p, &mut [&mut f as &mut dyn BlockSource], 3, &AtomicBool::new(false)).unwrap();
    db.set_init_phase(c, Phase::Build).unwrap();
    let built = build(&db, p, &d.path().join("tmp"), 0);
    assert_eq!(built.height, 13);
    assert_eq!(db.tip(c).unwrap().unwrap().hash, fork[13].hash());
    assert_eq!(db.coin_totals(c).unwrap(), r.coin_totals(c).unwrap());
    // The old branch's blocks are no longer marked main or named by a height.
    for b in &blocks[9..=12] {
        assert_ne!(db.header(c, &b.hash()).unwrap().unwrap().status, STATUS_MAIN, "{}", b.hash());
    }
    for h in 1..=13 {
        assert_eq!(db.hash_at(c, h).unwrap(), Some(fork[h as usize].hash()));
    }
}

#[test]
fn the_build_starts_with_the_newest_blocks_missing_and_ends_as_a_normal_sync() {
    let blocks = chain(40);
    let p = params(&blocks[0], |_| {});
    let c = p.chain_no;
    let d = tmpdir();
    let r = reference(d.path(), p, &blocks);
    let db = open(d.path());
    let (mut a, mut b, mut x) = (Src::new(&blocks), Src::new(&blocks), Src::new(&blocks));
    begin(&db, p, &mut a);
    assert!(round(&db, p, &mut [("a", &mut a), ("b", &mut b), ("x", &mut x)]).done());
    // Nothing stored: the build can't start; nor counted as stored.
    let l = db.init_lacking(c).unwrap();
    assert_eq!((l.tip, l.best, l.missing.len()), (0, 40, 40));
    assert!(!l.ready(5));
    assert_eq!(db.init_stored_count(c), Some((0, 40)));
    // A range near the best header, read without the whole walk.
    let want: Vec<Hash256> = blocks[30..=35].iter().map(|b| b.hash()).collect();
    assert_eq!(db.init_missing_range(c, 30, 35).unwrap(), want);
    assert_eq!(db.init_missing_range(c, 0, 2).unwrap(), vec![blocks[1].hash(), blocks[2].hash()]);
    assert!(db.init_missing_range(c, 41, 50).unwrap().is_empty());
    // Every block but the newest three stored (they came while the last round ran).
    let some: Vec<Hash256> = blocks[1..=37].iter().map(|b| b.hash()).collect();
    let raws: Vec<Vec<u8>> = blocks[1..=37].iter().map(|b| b.encode()).collect();
    assert_eq!(db.init_store(p, &some, &raws).unwrap().stored, 37);
    assert!(db.init_missing_range(c, 30, 35).unwrap().is_empty());
    assert_eq!(db.init_stored_count(c), Some((37, 40)));
    let l = db.init_lacking(c).unwrap();
    assert_eq!(l.missing.iter().map(|m| m.0).collect::<Vec<_>>(), vec![38, 39, 40]);
    assert_eq!(l.build_to(5), 35);
    assert!(l.ready(5), "38..=40 are above the build's height 35");
    assert!(!l.ready(2), "the build to 38 needs 38");
    assert_eq!(l.upto(Some(38)), vec![blocks[38].hash()]);
    // A gap lower down (within the tail) is not left to the normal sync: it would take a block
    // number out of height order.
    let gap = Lacking { tip: 0, best: 40, missing: vec![(37, blocks[37].hash()), (39, blocks[39].hash()), (40, blocks[40].hash())] };
    assert!(!gap.ready(5));
    assert!(Lacking { tip: 0, best: 3, missing: vec![(2, Hash256::ZERO), (3, Hash256::ZERO)] }.ready(5), "nothing to build: the normal sync's");
    // Built to best - 5 with 38..=40 missing; the normal sync fetches them: the same chain, block
    // numbers and all, as a block-by-block sync.
    db.set_init_phase(c, Phase::Build).unwrap();
    assert_eq!(build(&db, p, &d.path().join("tmp"), 5).height, 35);
    finish_normally(&db, p, &mut a);
    assert_eq!(db.tip(c).unwrap(), r.tip(c).unwrap());
    same_as(&db, &r, "init install built with the newest blocks missing");
}

/// The one pass over the blocks (the default) and the steps one by one build the same: every
/// table, the coin set and its totals, the blocks checked; with the coin set in memory, over its
/// memory budget part way (the rest the older way) and on disk from the first block.
#[test]
fn the_one_pass_builds_what_the_steps_one_by_one_build() {
    let blocks = chain(40);
    let p = ruled(&blocks[0], |_, _| 1_000_000);
    let c = p.chain_no;
    let d = tempfile::tempdir().unwrap();
    let r = reference(d.path(), p, &blocks);
    for budget in [usize::MAX, 3000, 0] {
        let mut got = Vec::new();
        for one in [false, true] {
            let dir = d.path().join(format!("{budget}-{one}"));
            std::fs::create_dir_all(&dir).unwrap();
            let db = open(&dir);
            db.set_init_one_pass(one);
            stored_all(&db, p, &blocks);
            let built = build_with(&db, p, &dir.join("tmp"), 5, budget).unwrap();
            assert_eq!((built.height, built.refetch), (35, 0));
            assert_eq!(built.timing.iter().any(|l| l.starts_with("build pass:")), one, "{:?}", built.timing);
            assert_eq!(built.on_disk, budget != usize::MAX, "budget {budget}: {:?}", built.timing);
            assert!(!dir.join("tmp").exists(), "no scratch left");
            got.push((built.txs, built.coins, built.rules_checked, counts(&built), [OUTPUTS, TXS, HEIGHT].map(|t| table(&db, t)), db.coin_totals(c).unwrap()));
            finish_normally(&db, p, &mut Src::new(&blocks));
            same_as(&db, &r, &format!("budget {budget}, one pass {one}"));
        }
        assert!(got[0] == got[1], "budget {budget}: the one pass differs ({:?} vs {:?})", (got[0].0, got[0].1, got[0].2, &got[0].3), (got[1].0, got[1].1, got[1].2, &got[1].3));
        assert_eq!(got[1].2, 35, "every block checked once");
    }
}

/// Stopped in the one pass: nothing is written, the rules checked so far are kept, and the next
/// build checks the rest and ends as a normal sync.
#[test]
fn a_stopped_one_pass_keeps_the_rules_checked_and_resumes() {
    let blocks = chain(40);
    let p = ruled(&blocks[0], |_, _| 1_000_000);
    let c = p.chain_no;
    let d = tempfile::tempdir().unwrap();
    let r = reference(d.path(), p, &blocks);
    let tmp = d.path().join("tmp");
    let db = open(d.path());
    stored_all(&db, p, &blocks);
    let stop = AtomicBool::new(false);
    let e = db.init_build(p, 5, 2, usize::MAX, &tmp, &stop, &mut |s| {
        if s.contains("block 25 of") {
            stop.store(true, Ordering::Relaxed);
        }
    });
    assert!(e.unwrap_err().to_string().contains("stopped"));
    assert_eq!(db.init_built(c), vec!["main".to_string()]);
    assert!(table(&db, TXS).len() <= 2, "no tx index rows of the build yet");
    assert!(table(&db, OUTPUTS).len() <= 1, "no coins written");
    let at: u32 = db.state_text(c, INIT_RULES_TO).unwrap().map(|s| s.parse().unwrap()).unwrap_or(0);
    assert!(at < 25, "rules checked to {at}");
    let built = build(&db, p, &tmp, 5);
    assert_eq!(built.height, 35);
    assert_eq!(built.rules_checked, 35 - at as u64, "the rest checked once");
    finish_normally(&db, p, &mut Src::new(&blocks));
    same_as(&db, &r, "resumed one pass");
}

/// A block spending an output made later in it, with the rules on: the replay lacks the coin,
/// so the block is checked the older way once the tx index is there; the build answers as the
/// steps one by one do.
#[test]
fn a_block_whose_coin_the_one_pass_lacks_is_answered_as_the_steps_answer() {
    let g = mine(Hash256::ZERO, &[coinbase(0, None, false)], 0);
    let b1 = mine(g.hash(), &[coinbase(1, None, false)], 1);
    let earlier = spend(b1.txs[0].txid, false);
    let later = spend(earlier.txid, false);
    for in_order in [true, false] {
        let txs = if in_order { vec![coinbase(2, None, false), earlier.clone(), later.clone()] } else { vec![coinbase(2, None, false), later.clone(), earlier.clone()] };
        let b2 = mine(b1.hash(), &txs, 2);
        let blocks = vec![g.clone(), b1.clone(), b2];
        let p = ruled(&g, |_, _| 50 * 100_000_000);
        let mut answers = Vec::new();
        for one in [false, true] {
            let d = tempfile::tempdir().unwrap();
            let db = open(d.path());
            db.set_init_one_pass(one);
            stored_all(&db, p, &blocks);
            let a = match build_with(&db, p, &d.path().join("tmp"), 0, usize::MAX) {
                Ok(b) => format!("built to {}, refetch {}, checked {}", b.height, b.refetch, b.rules_checked),
                Err(e) => format!("{} {e}", matches!(e, arcade_store::StoreError::InvalidBlock { .. })),
            };
            answers.push((a, table(&db, OUTPUTS), db.tip(p.chain_no).unwrap().unwrap().height));
        }
        assert_eq!(answers[0], answers[1], "in order {in_order}");
        if !in_order {
            assert!(answers[1].0.contains("never made") || answers[1].0.contains("refetch 1"), "{}", answers[1].0);
        }
    }
}

/// A rules report's counts, comparable.
type Counts = (u32, u32, u32, u64, u64, u64, u64, u64, u64, u64, Vec<(u32, String, String)>);

fn counts(b: &Built) -> Option<Counts> {
    b.rules.as_ref().map(|r| (r.from, r.to, r.done_to, r.checked, r.txs, r.inputs, r.no_body, r.no_coin, r.full_reward, r.broken_count, r.broken.clone()))
}

/// Past the coin set's memory budget, the sorted join (crate::initjoin) builds what the older
/// way (a tx index lookup per input) builds: every table, the coin set and its totals, the
/// rules report; over the budget part way and from the first block. Both end as a normal sync.
#[test]
fn the_join_builds_what_the_older_way_builds() {
    let blocks = chain(60);
    let p = ruled(&blocks[0], |_, _| 1_000_000);
    let c = p.chain_no;
    let d = tempfile::tempdir().unwrap();
    let r = reference(d.path(), p, &blocks);
    for budget in [0, 1500, 4000] {
        let mut got = Vec::new();
        for join in [false, true] {
            let dir = d.path().join(format!("{budget}-{join}"));
            std::fs::create_dir_all(&dir).unwrap();
            let db = open(&dir);
            db.set_init_join(join);
            stored_all(&db, p, &blocks);
            let built = build_with(&db, p, &dir.join("tmp"), 5, budget).unwrap();
            assert_eq!((built.height, built.refetch, built.on_disk), (55, 0, true));
            assert_eq!(built.timing.iter().any(|l| l.starts_with("build join:")), join, "{:?}", built.timing);
            assert_eq!(built.timing.iter().any(|l| l.starts_with("build rules joined:")), join, "{:?}", built.timing);
            assert!(!dir.join("tmp").exists(), "no scratch left");
            got.push((built.txs, built.coins, built.rules_checked, counts(&built), [OUTPUTS, TXS, HEIGHT].map(|t| table(&db, t)), db.coin_totals(c).unwrap()));
            finish_normally(&db, p, &mut Src::new(&blocks));
            same_as(&db, &r, &format!("budget {budget}, join {join}"));
        }
        assert!(got[0] == got[1], "budget {budget}: the join differs ({:?} vs {:?})", (got[0].0, got[0].1, got[0].2, &got[0].3), (got[1].0, got[1].1, got[1].2, &got[1].3));
        assert_eq!(got[1].2, 55, "every block checked once");
        assert_eq!(got[1].3.as_ref().map(|x| (x.0, x.2, x.3)), Some((1, 55, 55)));
    }
}

/// Stopped in the join (its merge, or its rules check): nothing is written, the rules checked
/// so far are kept, and the next build checks the rest and ends as a normal sync.
#[test]
fn a_stopped_join_keeps_the_rules_checked_and_resumes() {
    let blocks = chain(60);
    let p = ruled(&blocks[0], |_, _| 1_000_000);
    let c = p.chain_no;
    let d = tempfile::tempdir().unwrap();
    let r = reference(d.path(), p, &blocks);
    for at in ["joining the spends", "with the joined coins: block 40 of"] {
        let dir = d.path().join(at.replace([' ', ':'], "-"));
        std::fs::create_dir_all(&dir).unwrap();
        let tmp = dir.join("tmp");
        let db = open(&dir);
        stored_all(&db, p, &blocks);
        let stop = AtomicBool::new(false);
        let e = db.init_build(p, 5, 2, 1500, &tmp, &stop, &mut |s| {
            if s.contains(at) {
                stop.store(true, Ordering::Relaxed);
            }
        });
        assert!(e.unwrap_err().to_string().contains("stopped"), "{at}");
        assert_eq!(db.init_built(c), vec!["main".to_string(), "txs".to_string()], "{at}");
        assert!(table(&db, OUTPUTS).len() <= 1, "no coins written ({at})");
        let done: u32 = db.state_text(c, INIT_RULES_TO).unwrap().map(|s| s.parse().unwrap()).unwrap_or(0);
        assert!(done > 0 && done < 40, "rules checked to {done} ({at})");
        let built = build_with(&db, p, &tmp, 5, 1500).unwrap();
        assert_eq!(built.height, 55);
        assert_eq!(built.rules_checked, 55 - done as u64, "the rest checked once ({at})");
        assert!(built.timing.iter().any(|l| l.starts_with("build join:")), "{:?}", built.timing);
        finish_normally(&db, p, &mut Src::new(&blocks));
        same_as(&db, &r, &format!("resumed join ({at})"));
    }
}

/// A transaction spending `prev`:`vout` to one output of `value` (no witness).
fn spend_to(prev: Hash256, vout: u32, value: u64) -> Tx {
    let mut o = 2i32.to_le_bytes().to_vec();
    write_varint(&mut o, 1);
    o.extend_from_slice(&prev.0);
    o.extend_from_slice(&vout.to_le_bytes());
    write_varint(&mut o, 0);
    o.extend_from_slice(&u32::MAX.to_le_bytes());
    write_varint(&mut o, 1);
    o.extend_from_slice(&value.to_le_bytes());
    write_varint(&mut o, 2);
    o.extend_from_slice(&[0x51, 0x52]);
    o.extend_from_slice(&0u32.to_le_bytes());
    Tx::parse(&o).unwrap()
}

/// Blocks on `g`: each a coinbase (tag = height + 100) and the given transactions.
fn blocks_of(g: &Block, txs: Vec<Vec<Tx>>) -> Vec<Block> {
    let mut out = vec![g.clone()];
    for (i, t) in txs.into_iter().enumerate() {
        let h = i as u32 + 1;
        let mut all = vec![coinbase(h + 100, None, false)];
        all.extend(t);
        let prev = out.last().unwrap().hash();
        out.push(mine(prev, &all, h));
    }
    out
}

/// What a build answers, comparable: the result or the error, the rules report, the coin set,
/// the tip.
type Answer = (String, Option<Counts>, Vec<(Vec<u8>, Vec<u8>)>, u32);

fn answer(blocks: &[Block], p: &'static ChainParams, budget: usize, join: bool) -> Answer {
    let d = tempfile::tempdir().unwrap();
    let db = open(d.path());
    db.set_init_join(join);
    stored_all(&db, p, blocks);
    let (a, rep) = match build_with(&db, p, &d.path().join("tmp"), 0, budget) {
        Ok(b) => (format!("built to {}, refetch {}, checked {}, coins {}", b.height, b.refetch, b.rules_checked, b.coins), counts(&b)),
        Err(e) => (format!("{} {e}", matches!(e, arcade_store::StoreError::InvalidBlock { .. })), None),
    };
    (a, rep, table(&db, OUTPUTS), db.tip(p.chain_no).unwrap().unwrap().height)
}

/// A broken chain past the budget: a spend of an output its block makes later, a coin spent
/// twice, a spend of a transaction that never was. The join refuses each as the older way does
/// (the same error, nothing written), with the rules on and off.
#[test]
fn the_join_refuses_a_broken_chain_as_the_older_way_does() {
    let g = mine(Hash256::ZERO, &[coinbase(0, None, false)], 0);
    let cb1 = coinbase(101, None, false);
    let earlier = spend_to(cb1.txid, 0, 40);
    let later = spend_to(earlier.txid, 0, 30);
    let cases: Vec<(&str, Vec<Vec<Tx>>)> = vec![
        ("made later in its block", vec![vec![], vec![later.clone(), earlier.clone()], vec![]]),
        ("spent twice", vec![vec![], vec![spend_to(cb1.txid, 0, 40)], vec![spend_to(cb1.txid, 0, 39)], vec![]]),
        ("spent twice in one block", vec![vec![], vec![spend_to(cb1.txid, 0, 40), spend_to(cb1.txid, 0, 39)]]),
        ("never made", vec![vec![], vec![spend_to(Hash256([9; 32]), 0, 40)], vec![]]),
        ("a vout never made", vec![vec![], vec![spend_to(cb1.txid, 5, 40)]]),
    ];
    for (what, txs) in cases {
        let blocks = blocks_of(&g, txs);
        assert_eq!(blocks[1].txs[0].txid, cb1.txid);
        for ruled_on in [false, true] {
            let p = if ruled_on { ruled(&g, |_, _| 50 * 100_000_000) } else { params(&g, |_| {}) };
            for budget in [0, 200] {
                let old = answer(&blocks, p, budget, false);
                let new = answer(&blocks, p, budget, true);
                assert_eq!(old, new, "{what}, rules {ruled_on}, budget {budget}");
                assert!(new.0.contains("never made"), "{what}: {}", new.0);
                assert!(new.2.is_empty() && new.3 == 0, "{what}: nothing written");
            }
        }
    }
}

/// A txid made twice (BIP30-style: two identical coinbases), the later copy spent afterwards:
/// the join builds what the older way builds, the older copy staying in the coin set. A txid
/// spent and then made again: the older way refuses it (its tx index lookup finds the later
/// copy), the join builds it as the one pass in memory does.
#[test]
fn a_txid_made_twice_is_joined_as_documented() {
    let g = mine(Hash256::ZERO, &[coinbase(0, None, false)], 0);
    let p = ruled(&g, |_, _| 50 * 100_000_000);
    let twice = |txs_at: Vec<(u32, Vec<Tx>)>, n: u32| -> Vec<Block> {
        let mut out = vec![g.clone()];
        for h in 1..=n {
            let mut all = vec![if h == 2 || h == 4 { coinbase(7, None, false) } else { coinbase(h + 100, None, false) }];
            if let Some((_, t)) = txs_at.iter().find(|(x, _)| *x == h) {
                all.extend(t.clone());
            }
            let prev = out.last().unwrap().hash();
            out.push(mine(prev, &all, h));
        }
        out
    };
    let cb7 = coinbase(7, None, false).txid;
    // Both copies made, the later one spent.
    let blocks = twice(vec![(6, vec![spend_to(cb7, 0, 40)])], 8);
    for budget in [0, 200] {
        let old = answer(&blocks, p, budget, false);
        let new = answer(&blocks, p, budget, true);
        assert_eq!(old, new, "budget {budget}");
        // Eight coinbase coins (both copies), one spent, one made: the older copy's coin stays.
        assert_eq!(new.0, "built to 8, refetch 0, checked 8, coins 8", "budget {budget}");
    }
    // Made, spent, made again, spent again.
    let blocks = twice(vec![(3, vec![spend_to(cb7, 0, 40)]), (6, vec![spend_to(cb7, 0, 39)])], 8);
    let in_memory = answer(&blocks, p, usize::MAX, true);
    assert!(in_memory.0.starts_with("built to 8"), "{}", in_memory.0);
    for budget in [0, 200] {
        assert_eq!(answer(&blocks, p, budget, true), in_memory, "budget {budget}");
        assert_ne!(answer(&blocks, p, budget, false), in_memory, "the older way refuses it");
    }
}
