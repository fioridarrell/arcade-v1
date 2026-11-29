//! The bulk build of the ord index (arcade_chaindb::ixbulk, docs/INDEXINIT.md §2) against the walk, on made-up
//! chains: every table of the index and its riders, every journal record and the index's state rows must come out
//! byte for byte the same, however the build is cut short and restarted, and whether its stream is written by its
//! own read of the blocks or by the address build's.
use arcade_chain::encode::write_varint;
use arcade_chain::hash::merkle_root;
use arcade_chain::params::{ChainParams, DIGIBYTE_MAIN, LITECOIN_MAIN};
use arcade_chain::{Block, Hash256, Header, Tx};
use arcade_chaindb::ixbulk::{Plan, Ran};
use arcade_chaindb::{ChainDb, Indexer};
use arcade_ledger::ord::OrdIndexer;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

fn push(v: &[u8]) -> Vec<u8> {
    let mut s = Vec::new();
    if v.is_empty() {
        s.push(0);
    } else if v.len() <= 75 {
        s.push(v.len() as u8);
        s.extend_from_slice(v);
    } else {
        s.push(0x4c);
        s.push(v.len() as u8);
        s.extend_from_slice(v);
    }
    s
}

fn p2pkh(n: u8) -> Vec<u8> {
    [vec![0x76, 0xa9, 0x14], vec![n; 20], vec![0x88, 0xac]].concat()
}

fn coinbase(outs: &[u64], nonce: u32) -> Tx {
    let mut o = 1i32.to_le_bytes().to_vec();
    write_varint(&mut o, 1);
    o.extend_from_slice(&[0; 32]);
    o.extend_from_slice(&u32::MAX.to_le_bytes());
    write_varint(&mut o, 4);
    o.extend_from_slice(&nonce.to_le_bytes());
    o.extend_from_slice(&u32::MAX.to_le_bytes());
    write_varint(&mut o, outs.len() as u64);
    for (i, v) in outs.iter().enumerate() {
        o.extend_from_slice(&v.to_le_bytes());
        let s = p2pkh((nonce as u8).wrapping_mul(16).wrapping_add(i as u8));
        write_varint(&mut o, s.len() as u64);
        o.extend_from_slice(&s);
    }
    o.extend_from_slice(&0u32.to_le_bytes());
    Tx::parse(&o).unwrap()
}

/// A plain transaction: inputs (coin, scriptSig), outputs (value, address tag).
fn txn(ins: &[(Hash256, u32, Vec<u8>)], outs: &[(u64, u8)]) -> Tx {
    let mut o = 1i32.to_le_bytes().to_vec();
    write_varint(&mut o, ins.len() as u64);
    for (prev, vout, sig) in ins {
        o.extend_from_slice(&prev.0);
        o.extend_from_slice(&vout.to_le_bytes());
        write_varint(&mut o, sig.len() as u64);
        o.extend_from_slice(sig);
        o.extend_from_slice(&u32::MAX.to_le_bytes());
    }
    write_varint(&mut o, outs.len() as u64);
    for (v, tag) in outs {
        o.extend_from_slice(&v.to_le_bytes());
        let s = p2pkh(*tag);
        write_varint(&mut o, s.len() as u64);
        o.extend_from_slice(&s);
    }
    o.extend_from_slice(&0u32.to_le_bytes());
    Tx::parse(&o).unwrap()
}

fn block(prev: Hash256, txs: Vec<Tx>, time: u32) -> Block {
    let ids: Vec<_> = txs.iter().map(|t| t.txid).collect();
    let header = Header { version: 1, prev, merkle_root: merkle_root(&ids), time, bits: 0x207fffff, nonce: 0 };
    let mut raw = header.encode().to_vec();
    write_varint(&mut raw, txs.len() as u64);
    for t in &txs {
        raw.extend_from_slice(&t.raw);
    }
    Block::parse(&raw).unwrap()
}

/// A signature and a key: what an ordinary spend's scriptSig looks like (never an envelope piece).
fn sig() -> Vec<u8> {
    [push(&[0x30; 71]), push(&[2; 33])].concat()
}

/// A whole inscription in one scriptSig: "ord", 1 piece, content type, piece 0.
fn insc(ct: &str, body: &[u8]) -> Vec<u8> {
    [push(b"ord"), vec![0x51], push(ct.as_bytes()), push(&[]), push(body)].concat()
}

struct Chain {
    p: &'static ChainParams,
    blocks: Vec<Block>,
    /// With witness data (connected without Block::check).
    unchecked: bool,
}

impl Chain {
    fn add(&mut self, txs: Vec<Tx>) {
        let n = self.blocks.len() as u32;
        let mut all = vec![coinbase(&[5_000_000_000, 10_000], 1000 + n)];
        all.extend(txs);
        self.blocks.push(block(self.blocks.last().unwrap().hash(), all, n + 1));
    }
    fn empty(&mut self, n: usize) {
        for _ in 0..n {
            self.add(vec![]);
        }
    }
    fn connect(&self, db: &ChainDb, blocks: &[Block]) {
        if self.unchecked {
            db.connect_blocks_checked(self.p, blocks, false).unwrap();
        } else {
            db.connect_blocks(self.p, blocks).unwrap();
        }
    }
}

fn params(base: &ChainParams, net: &'static str, g: &Block, scriptsig: bool) -> &'static ChainParams {
    let mut p: ChainParams = base.clone();
    p.net = net;
    p.genesis = Box::leak(g.hash().to_hex().into_boxed_str());
    p.genesis_header = "";
    if scriptsig {
        p.format = arcade_chain::params::PEPECOIN_TEST.format.clone();
    }
    Box::leak(Box::new(p))
}

/// A Wojakcoin-shaped chain (ord from block 1, the Doginals dialect, WJK-20 tokens): single and multi-piece
/// inscriptions, a piece chain left unfinished, moves on input 0 and on a later input, an inscription sent to the
/// fee, a reinscription, a coin carrying two, tokens deployed, minted and sent, names and maps; then more than
/// UNDO_DEPTH blocks so the first part is settled, with a few events near the tip for the walk that follows.
fn wonky_chain() -> Chain {
    let g = block(Hash256::ZERO, vec![coinbase(&[50], 0)], 1);
    let p = params(&DIGIBYTE_MAIN, "wjk", &g, true);
    let mut ch = Chain { p, blocks: vec![g], unchecked: false };
    let cb = coinbase(&[10_000; 16], 1);
    let prev = ch.blocks[0].hash();
    ch.blocks.push(block(prev, vec![cb.clone()], 2));
    let coin = |i: u32, s: Vec<u8>| (cb.txid, i, s);
    let j = |s: &str| insc("text/plain;charset=utf-8", s.as_bytes());

    // 2: a first inscription (#0), a token deploy, a name, a map.
    let t_first = txn(&[coin(0, insc("text/plain", b"hello"))], &[(9000, 0xa0)]);
    let t_deploy = txn(&[coin(1, j(r#"{"p":"wjk-20","op":"deploy","tick":"frog","max":"1000","lim":"100"}"#))], &[(9000, 0xa0)]);
    let t_name = txn(&[coin(2, insc("text/plain", b"frog.wjk"))], &[(9000, 0xa1)]);
    let t_map = txn(&[coin(3, insc("text/plain", b"1.dogemap"))], &[(9000, 0xa1)]);
    ch.add(vec![t_first.clone(), t_deploy, t_name.clone(), t_map]);
    // 3: a mint; the first piece of three; an ordinary spend.
    let t_mint = txn(&[coin(4, j(r#"{"p":"wjk-20","op":"mint","tick":"frog","amt":"100"}"#))], &[(9000, 0xa0)]);
    let p1 = txn(&[coin(5, [push(b"ord"), vec![0x53], push(b"text/plain"), vec![0x52], push(b"ab")].concat())], &[(9000, 0xa2)]);
    let t_plain = txn(&[coin(6, sig())], &[(4000, 0xb0), (5000, 0xb1)]);
    ch.add(vec![t_mint, p1.clone(), t_plain.clone()]);
    ch.empty(3);
    // 7: the other two pieces in one block; a transfer note; a two-piece chain that is never finished.
    let p2 = txn(&[(p1.txid, 0, [vec![0x51], push(b"cd")].concat())], &[(8000, 0xa2)]);
    let p3 = txn(&[(p2.txid, 0, [push(&[]), push(b"e")].concat())], &[(7000, 0xa2)]);
    let t_note = txn(&[coin(7, j(r#"{"p":"wjk-20","op":"transfer","tick":"frog","amt":"30"}"#))], &[(9000, 0xa0)]);
    let half = txn(&[coin(8, [push(b"ord"), vec![0x52], push(b"image/png"), vec![0x51], push(&[7; 200])].concat())], &[(9000, 0xa3)]);
    ch.add(vec![p2, p3.clone(), t_note.clone(), half.clone()]);
    // 8: the note sent on input 1 (after a plain input of 4000: it lands in output 1 at 0); the unfinished chain's
    // coin spent by an ordinary transaction (the pending record stays).
    let t_send = txn(&[(t_plain.txid, 0, sig()), (t_note.txid, 0, sig())], &[(4000, 0xb5), (8000, 0xb6)]);
    let t_drop = txn(&[(half.txid, 0, sig())], &[(8000, 0xa3)]);
    ch.add(vec![t_send.clone(), t_drop]);
    // 9: a reinscription on the first inscription's coin; the name sent to the fee (input 1 at 5000 of 3000 out).
    let t_re = txn(&[(t_first.txid, 0, insc("text/plain", b"again"))], &[(8000, 0xa4)]);
    let t_fee = txn(&[(t_plain.txid, 1, sig()), (t_name.txid, 0, sig())], &[(3000, 0xb7)]);
    ch.add(vec![t_re.clone(), t_fee]);
    ch.empty(2);
    // 12: the coin carrying two moves on (both at offset 0); the finished three-piece one moves with a later input
    // that carries nothing; a body over 75 bytes; a countdown-looking scriptSig that continues nothing.
    let t_two = txn(&[(t_re.txid, 0, sig())], &[(3000, 0xa5), (4000, 0xa5)]);
    let t_three = txn(&[(p3.txid, 0, sig()), coin(9, sig())], &[(16_000, 0xa6)]);
    let t_big = txn(&[coin(10, insc("application/json", &[b' '; 180]))], &[(9000, 0xa7)]);
    let t_odd = txn(&[coin(11, [vec![0x51], push(b"zz")].concat())], &[(9000, 0xa8)]);
    ch.add(vec![t_two, t_three.clone(), t_big, t_odd]);
    ch.empty(2);
    // 15: inscribed and sent on twice in the same block by ordinary transactions (the live set learns of the new
    // coin only after the block); the plain output of an inscribing transaction spent in its block (it matters
    // to nothing); and a note inscribed and sent in one block.
    let t_new = txn(&[coin(14, insc("text/plain", b"same block"))], &[(6000, 0xc0), (3000, 0xc1)]);
    let t_hop1 = txn(&[(t_new.txid, 0, sig())], &[(5500, 0xc2)]);
    let t_hop2 = txn(&[(t_hop1.txid, 0, sig())], &[(5000, 0xc3)]);
    let t_side = txn(&[(t_new.txid, 1, sig())], &[(2500, 0xc4)]);
    let t_note2 = txn(&[coin(15, j(r#"{"p":"wjk-20","op":"transfer","tick":"frog","amt":"20"}"#))], &[(9000, 0xa0)]);
    let t_send2 = txn(&[(t_note2.txid, 0, sig())], &[(8500, 0xc5)]);
    ch.add(vec![t_new, t_hop1, t_hop2, t_side, t_note2, t_send2]);
    ch.empty(118);
    // Near the settled height and above it: more of the same for the walk that follows the build.
    let t_late = txn(&[coin(12, j(r#"{"p":"wjk-20","op":"mint","tick":"frog","amt":"50"}"#))], &[(9000, 0xa0)]);
    let t_move = txn(&[(t_three.txid, 0, sig())], &[(15_000, 0xa9)]);
    ch.add(vec![t_late, t_move.clone()]);
    ch.empty(500);
    let t_last = txn(&[coin(13, insc("text/plain", b"late")), (t_move.txid, 0, sig())], &[(20_000, 0xaa)]);
    ch.add(vec![t_last]);
    ch.empty(560);
    ch
}

/// The Litecoin test's blocks (ord_ltc.rs): Bitcoin-kind ord with LTC-20, then enough blocks to settle them.
fn ltc_chain() -> Chain {
    fn env(ct: &str, body: &[u8], pointer: Option<u64>) -> Vec<u8> {
        let mut s = vec![0x20];
        s.extend_from_slice(&[7; 32]);
        s.push(0xac);
        s.extend_from_slice(&[0x00, 0x63]);
        s.extend(push(b"ord"));
        s.extend(push(&[1]));
        s.extend(push(ct.as_bytes()));
        if let Some(p) = pointer {
            s.extend(push(&[2]));
            let b = p.to_le_bytes();
            let n = 8 - b.iter().rev().take_while(|x| **x == 0).count();
            s.extend(push(&b[..n.max(1)]));
        }
        s.extend(push(&[]));
        s.extend(push(body));
        s.push(0x68);
        s
    }
    fn spend_to(ins: &[(Hash256, u32, Option<Vec<u8>>)], outs: &[(u64, Vec<u8>)]) -> Tx {
        let mut o = 2i32.to_le_bytes().to_vec();
        o.extend_from_slice(&[0, 1]);
        write_varint(&mut o, ins.len() as u64);
        for (prev, vout, _) in ins {
            o.extend_from_slice(&prev.0);
            o.extend_from_slice(&vout.to_le_bytes());
            o.push(0);
            o.extend_from_slice(&u32::MAX.to_le_bytes());
        }
        write_varint(&mut o, outs.len() as u64);
        for (v, s) in outs {
            o.extend_from_slice(&v.to_le_bytes());
            write_varint(&mut o, s.len() as u64);
            o.extend_from_slice(s);
        }
        for (_, _, script) in ins {
            match script {
                Some(s) => {
                    write_varint(&mut o, 2);
                    write_varint(&mut o, s.len() as u64);
                    o.extend_from_slice(s);
                    write_varint(&mut o, 33);
                    o.extend_from_slice(&[0xc0; 33]);
                }
                None => {
                    write_varint(&mut o, 1);
                    write_varint(&mut o, 64);
                    o.extend_from_slice(&[1; 64]);
                }
            }
        }
        o.extend_from_slice(&0u32.to_le_bytes());
        Tx::parse(&o).unwrap()
    }
    let g = block(Hash256::ZERO, vec![coinbase(&[50], 0)], 1);
    let p = params(&LITECOIN_MAIN, "ltcreg", &g, false);
    let mut ch = Chain { p, blocks: vec![g], unchecked: true };
    let cb = coinbase(&[1000; 12], 1);
    let prev = ch.blocks[0].hash();
    ch.blocks.push(block(prev, vec![cb.clone()], 2));
    let (sa, sb, sc) = (p2pkh(0xa0), p2pkh(0xb0), p2pkh(0xc0));
    let j = |s: &str| env("text/plain;charset=utf-8", s.as_bytes(), None);
    let t0 = spend_to(&[(cb.txid, 0, Some(j(r#"{"p":"ltc-20","op":"deploy","tick":"zero","max":"9","lim":"9"}"#)))], &[(900, sa.clone())]);
    let td = spend_to(&[(cb.txid, 1, Some(j(r#"{"p":"ltc-20","op":"deploy","tick":"lite","max":"1000","lim":"100"}"#)))], &[(900, sa.clone())]);
    ch.add(vec![t0.clone(), td]);
    let tm = spend_to(&[(cb.txid, 2, Some(j(r#"{"p":"ltc-20","op":"mint","tick":"lite","amt":"100"}"#)))], &[(900, sa.clone())]);
    ch.add(vec![tm]);
    ch.empty(2);
    let tx1 = spend_to(&[(cb.txid, 3, Some(j(r#"{"p":"ltc-20","op":"transfer","tick":"lite","amt":"30"}"#)))], &[(900, sa.clone())]);
    ch.add(vec![tx1.clone()]);
    let send = spend_to(&[(tx1.txid, 0, None)], &[(800, sb.clone())]);
    let tx2 = spend_to(&[(cb.txid, 4, Some(j(r#"{"p":"ltc-20","op":"transfer","tick":"lite","amt":"10"}"#)))], &[(900, sa.clone())]);
    ch.add(vec![send, tx2.clone()]);
    // The note's coin is input 1, at 1000 of 500 out: the fee, so it lands in the coinbase.
    let fee = spend_to(&[(cb.txid, 5, None), (tx2.txid, 0, None)], &[(500, sc.clone())]);
    // A cursed one (not in the first input, on another's unit) and one moved by its pointer.
    let curse = spend_to(&[(cb.txid, 6, None), (t0.txid, 0, Some(env("text/plain", b"b", None)))], &[(1000, sc.clone()), (800, sc.clone())]);
    let ptr = spend_to(&[(cb.txid, 7, Some(env("text/plain", b"e", Some(600))))], &[(500, sb.clone()), (400, sb.clone())]);
    ch.add(vec![fee, curse.clone(), ptr]);
    ch.empty(100);
    // Past the jubilee (block 110): the same curse is vindicated; an ordinary spend of plain coins.
    let vind = spend_to(&[(cb.txid, 8, None), (curse.txid, 1, Some(env("text/plain", b"v", None)))], &[(1000, sc.clone()), (700, sc.clone())]);
    let plain = spend_to(&[(cb.txid, 9, None)], &[(900, sb.clone())]);
    ch.add(vec![vind.clone(), plain]);
    ch.empty(400);
    let late = spend_to(&[(vind.txid, 1, None), (cb.txid, 10, Some(env("text/plain", b"z", None)))], &[(1500, sa.clone())]);
    ch.add(vec![late]);
    ch.empty(700);
    ch
}

const RIDERS: &[&str] = &["names", "maps", "tokens"];

/// Everything the index owns: its tables, its riders', the journals, and its state rows.
fn index_rows(db: &ChainDb) -> Vec<(String, Vec<(Vec<u8>, Vec<u8>)>)> {
    let mut out = Vec::new();
    let mut tables = OrdIndexer::new(RIDERS).tables_named();
    tables.push("core.v1.journal".into());
    for t in tables {
        out.push((t.clone(), db.scan_all(&t).unwrap()));
    }
    let state: Vec<_> = db
        .scan_all("core.v1.state")
        .unwrap()
        .into_iter()
        .filter(|(k, _)| {
            let name = String::from_utf8_lossy(&k[2..]).into_owned();
            name.starts_with("ix:") || name.starts_with("journal_from:")
        })
        .collect();
    out.push(("state".into(), state));
    out
}

fn same(got: &[(String, Vec<(Vec<u8>, Vec<u8>)>)], want: &[(String, Vec<(Vec<u8>, Vec<u8>)>)], what: &str) {
    for ((t, g), (_, w)) in got.iter().zip(want) {
        assert_eq!(g.len(), w.len(), "{what}: {t} has {} rows, the walk's {}", g.len(), w.len());
        for (a, b) in g.iter().zip(w) {
            assert_eq!(a, b, "{what}: a row of {t} differs");
        }
    }
}

fn open(dir: &std::path::Path, ch: &Chain) -> ChainDb {
    let db = ChainDb::open(dir.join("chain.mdbx")).unwrap();
    db.add_indexer(ch.p.chain_no, Arc::new(OrdIndexer::new(RIDERS))).unwrap();
    db.set_index_init_dir(ch.p.chain_no, Some(dir.join("indexinit")));
    db.set_index_init_min(1);
    db
}

/// The walk's result: the index on from the first block.
fn walked(ch: &Chain) -> Vec<(String, Vec<(Vec<u8>, Vec<u8>)>)> {
    let dir = tempfile::tempdir().unwrap();
    let db = ChainDb::open(dir.path().join("chain.mdbx")).unwrap();
    db.add_indexer(ch.p.chain_no, Arc::new(OrdIndexer::new(RIDERS))).unwrap();
    ch.connect(&db, &ch.blocks);
    let rows = index_rows(&db);
    assert!(rows.iter().find(|(t, _)| t == arcade_ledger::ord::INSC).unwrap().1.len() >= 5, "the chain has inscriptions");
    rows
}

/// A chain stored without the index.
fn stored(ch: &Chain) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let db = ChainDb::open(dir.path().join("chain.mdbx")).unwrap();
    ch.connect(&db, &ch.blocks);
    dir
}

fn run(db: &ChainDb, ch: &Chain, budget: Duration) -> Ran {
    db.index_init_run(ch.p, "ord.v1", false, false, budget, &AtomicBool::new(false), &mut |_| {}).unwrap()
}

fn walk_rest(db: &ChainDb, ch: &Chain) {
    while db.backfill(ch.p, "ord.v1", 500).unwrap() > 0 {}
}

fn build_equals_walk(ch: &Chain, what: &str) {
    let want = walked(ch);
    let settled = ch.blocks.len() as u32 - 1 - 1000;

    // In one go: the read, the pass to the settled height, then the walk for the last blocks.
    let dir = stored(ch);
    let db = open(dir.path(), ch);
    let start = OrdIndexer::new(RIDERS).start_height(ch.p);
    assert_eq!(db.index_init_plan(ch.p, "ord.v1", false, false).unwrap(), Plan::Extract { from: start, to: settled });
    assert_eq!(run(&db, ch, Duration::from_secs(5)), Ran::Done { blocks: (settled - start + 1) as u64 });
    assert_eq!(db.indexed_to(ch.p.chain_no, "ord.v1").unwrap(), Some(settled), "{what}: built to the settled height");
    assert!(!dir.path().join("indexinit").exists(), "{what}: the stream is gone when the pass is done");
    assert!(db.index_init_progress(ch.p.chain_no).is_none());
    assert!(matches!(db.index_init_plan(ch.p, "ord.v1", false, false).unwrap(), Plan::Walk(_)));
    let (ran, values) = db.index_init_counts();
    let all: usize = ch.blocks.iter().map(|b| b.txs.len() - 1).sum();
    eprintln!("{what}: {ran} of {all} transactions through the index, {values} spent values looked up");
    walk_rest(&db, ch);
    same(&index_rows(&db), &want, what);
    drop(db);

    // Cut short in the read (nothing kept), then after every few writes of the pass, each time by a fresh start.
    for every in [1u32, 3, 40] {
        let dir = stored(ch);
        let db = open(dir.path(), ch);
        let stop = AtomicBool::new(true);
        assert_eq!(db.index_init_run(ch.p, "ord.v1", false, false, Duration::ZERO, &stop, &mut |_| {}).unwrap(), Ran::Stopped);
        assert!(!dir.path().join("indexinit").join("meta").exists(), "{what}: a read cut short leaves no stream");
        drop(db);
        let mut rounds = 0;
        loop {
            let db = open(dir.path(), ch);
            db.index_init_stop_after(every, false);
            // A budget of nothing: one block per stretch.
            let r = run(&db, ch, Duration::ZERO);
            rounds += 1;
            match r {
                Ran::Stopped => {
                    assert!(db.index_init_progress(ch.p.chain_no).is_some_and(|p| p.pass.state == 1 && p.pass.of > 0), "{what}: a stopped pass keeps its row");
                    continue;
                }
                Ran::Done { .. } => {
                    walk_rest(&db, ch);
                    same(&index_rows(&db), &want, &format!("{what}, stopped every {every} writes"));
                    break;
                }
                other => panic!("{what}: {other:?}"),
            }
        }
        assert!(rounds > 1, "{what}: the pass was cut short at least once");
    }

    // Cut short without writing what it held (a crash): nothing is half written, the next run starts over; and a
    // memory budget of nothing (every stretch of blocks written at once, later ones read back from the store).
    let dir = stored(ch);
    let db = open(dir.path(), ch);
    db.index_init_stop_after(9, true);
    assert_eq!(run(&db, ch, Duration::ZERO), Ran::Stopped);
    assert_eq!(db.indexed_to(ch.p.chain_no, "ord.v1").unwrap(), None, "{what}: a crash leaves the index where its last write left it");
    drop(db);
    let db = open(dir.path(), ch);
    db.set_index_init_mem_mb(0);
    assert!(matches!(run(&db, ch, Duration::ZERO), Ran::Done { .. }));
    walk_rest(&db, ch);
    same(&index_rows(&db), &want, &format!("{what}, after a crash, no memory"));
}

#[test]
fn scriptsig_ord_build_equals_the_walk() {
    build_equals_walk(&wonky_chain(), "scriptSig ord");
}

#[test]
fn bitcoin_kind_ord_build_equals_the_walk() {
    build_equals_walk(&ltc_chain(), "Bitcoin-kind ord");
}

/// A memory budget of nothing (the key filters at their smallest; a write after every block, so later blocks read
/// their rows back from the store) makes the same index as the normal budget, and the store is not read for rows it
/// does not have: before the filters, a budget too small for the hash of every stored key read the store for every
/// new row (as many reads that find nothing as rows, and more).
fn tiny_budget_equals_normal(ch: &Chain, what: &str) {
    let mut out = Vec::new();
    for mb in [None, Some(0u64)] {
        let dir = stored(ch);
        let db = open(dir.path(), ch);
        if let Some(mb) = mb {
            db.set_index_init_mem_mb(mb);
        }
        assert!(matches!(run(&db, ch, Duration::ZERO), Ran::Done { .. }), "{what}");
        let misses = db.index_init_store_misses();
        walk_rest(&db, ch);
        out.push((index_rows(&db), misses));
    }
    let rows: usize = out[0].0.iter().map(|(_, r)| r.len()).sum();
    eprintln!("{what}: {rows} rows; store reads that found nothing: {} (normal budget), {} (a budget of nothing)", out[0].1, out[1].1);
    same(&out[1].0, &out[0].0, &format!("{what}, a budget of nothing"));
    assert!(out[1].1 <= out[0].1 + rows as u64 / 10, "{what}: {} store reads found nothing ({rows} rows)", out[1].1);
}

#[test]
fn scriptsig_ord_tiny_budget_equals_normal() {
    tiny_budget_equals_normal(&wonky_chain(), "scriptSig ord");
}

#[test]
fn bitcoin_kind_ord_tiny_budget_equals_normal() {
    tiny_budget_equals_normal(&ltc_chain(), "Bitcoin-kind ord");
}

/// The build reads only what matters: ordinary transactions never reach the index's code, and a spent value is
/// looked up only where an inscription sits behind another input.
#[test]
fn the_pass_runs_only_what_matters() {
    let ch = wonky_chain();
    let dir = stored(&ch);
    let db = open(dir.path(), &ch);
    assert!(matches!(run(&db, &ch, Duration::from_secs(5)), Ran::Done { .. }));
    let (ran, values) = db.index_init_counts();
    // Settled: the 23 envelope or carrying transactions, the countdown-looking one and t_side (it spends a coin
    // made in its own block by an inscribing transaction, so it is looked at and changes nothing); t_plain,
    // t_drop (an ordinary spend of the unfinished chain's coin) and the coinbases never get there.
    assert_eq!(ran, 25, "transactions through the index");
    // t_send's input 0 and t_fee's input 0: the only values an inscription's place depended on.
    assert_eq!(values, 2, "spent values looked up");
}

/// With the address build waiting to read every stored block for its join, that one read also writes the ord
/// build's stream: the build waits for it, then runs its pass without a read of its own.
#[test]
fn one_read_feeds_the_addresses_and_ord() {
    let ch = wonky_chain();
    let want = walked(&ch);
    let c = ch.p.chain_no;
    let dir = tempfile::tempdir().unwrap();
    {
        let db = ChainDb::open(dir.path().join("chain.mdbx")).unwrap();
        db.set_addresses_off(c).unwrap();
        ch.connect(&db, &ch.blocks);
        db.set_addresses_on(c).unwrap();
    }
    let db = open(dir.path(), &ch);
    let settled = ch.blocks.len() as u32 - 1 - 1000;
    assert!(matches!(db.index_init_plan(ch.p, "ord.v1", false, false).unwrap(), Plan::Wait { tap: true, .. }), "waits for the address build's read");
    assert!(matches!(run(&db, &ch, Duration::from_secs(5)), Ran::Not(Plan::Wait { .. })));
    // Told not to wait, it would read the blocks itself.
    assert_eq!(db.index_init_plan(ch.p, "ord.v1", false, true).unwrap(), Plan::Extract { from: 1, to: settled });
    let stop = AtomicBool::new(false);
    let mut row = None;
    assert!(db.build_addresses(ch.p, &dir.path().join("tmp"), &stop, &mut |s| {
        if s.contains("step 1 of 4") && row.is_none() {
            row = db.index_init_progress(c);
        }
    }).unwrap());
    let row = row.expect("the ord build's rows show while the address build reads");
    assert!(row.extract.state == 1 && row.extract.of > 0 && row.pass.state == 0 && row.pass.of == settled as u64, "{row:?}");
    assert!(dir.path().join("indexinit").join("meta").exists(), "the address build's read wrote the stream");
    assert_eq!(db.index_init_plan(ch.p, "ord.v1", false, false).unwrap(), Plan::Pass { from: 1, to: settled });
    assert_eq!(run(&db, &ch, Duration::from_secs(5)), Ran::Done { blocks: settled as u64 });
    walk_rest(&db, &ch);
    same(&index_rows(&db), &want, "stream from the address build's read");
    // And the address rows are the ones a chain with addresses on from the start has.
    let live = tempfile::tempdir().unwrap();
    let ldb = ChainDb::open(live.path().join("chain.mdbx")).unwrap();
    ch.connect(&ldb, &ch.blocks);
    for t in ["core.v2.script_hist", "core.v2.by_script", "core.v2.spends"] {
        assert_eq!(db.scan_all(t).unwrap(), ldb.scan_all(t).unwrap(), "{t}");
    }
}

/// While a pass writes an index its walk stands still, and near the tip nothing is built in bulk.
#[test]
fn near_the_tip_the_index_is_walked() {
    let ch = wonky_chain();
    let dir = stored(&ch);
    let db = ChainDb::open(dir.path().join("chain.mdbx")).unwrap();
    db.add_indexer(ch.p.chain_no, Arc::new(OrdIndexer::new(RIDERS))).unwrap();
    assert!(matches!(db.index_init_plan(ch.p, "ord.v1", false, false).unwrap(), Plan::Walk(_)), "no scratch folder set: off");
    db.set_index_init_dir(ch.p.chain_no, Some(dir.path().join("indexinit")));
    // The default: only an index 100,000 blocks behind is built in bulk; by hand, any.
    assert!(matches!(db.index_init_plan(ch.p, "ord.v1", false, false).unwrap(), Plan::Walk(_)));
    assert!(matches!(db.index_init_plan(ch.p, "ord.v1", true, false).unwrap(), Plan::Extract { .. }));
    assert!(matches!(db.index_init_plan(ch.p, "none", true, false).unwrap(), Plan::Walk(_)));
}

/// The slim stream (the pass never reads a block twice) and the older path (what matters is read from its block
/// again, `ARCADE_INDEX_INIT_REREAD=1`) make the same index: tables, journals, state rows; in one go, with stops
/// and fresh starts, and with the path changed between a stop and the next start.
fn stream_equals_reread(ch: &Chain, what: &str, slim: bool) {
    let want = walked(ch);
    let mut results = Vec::new();
    // (the read's path, the pass's path after the first stop, stop every n stretches: 0 never)
    for (first, then, every) in [(false, false, 0u32), (true, true, 0), (false, false, 3), (true, true, 3), (false, true, 2), (true, false, 2)] {
        let dir = stored(ch);
        let mut reread = first;
        let (mut again, mut ran) = (0u64, 0u64);
        loop {
            let db = open(dir.path(), ch);
            db.set_index_init_reread(Some(reread));
            db.index_init_stop_after(every, false);
            let r = run(&db, ch, Duration::ZERO);
            again += db.index_init_reread_count();
            ran += db.index_init_counts().0;
            match r {
                Ran::Stopped => reread = then,
                Ran::Done { .. } => {
                    walk_rest(&db, ch);
                    let rows = index_rows(&db);
                    same(&rows, &want, &format!("{what}, reread {first} then {then}, stopped every {every}"));
                    results.push(rows);
                    break;
                }
                other => panic!("{what}: {other:?}"),
            }
        }
        assert!(ran > 0);
        match (slim, first, then) {
            // Nothing is read twice.
            (true, false, false) => assert_eq!(again, 0, "{what}: transactions read from their blocks again"),
            // Bitcoin-kind ord has no slim entries: what matters is read again, and then its whole block.
            (false, ..) => assert_eq!(again, ran, "{what}: no slim stream"),
            // Every transaction that mattered was read from its block.
            (true, true, true) => assert_eq!(again, ran, "{what}: the older path reads every transaction that matters"),
            // A stream without slim entries is read from the blocks whatever the pass would like; a slim one by
            // the older path only after the first stop.
            (true, true, false) => assert_eq!(again, ran),
            (true, false, true) => assert!(again > 0 && again < ran, "{what}: {again} of {ran}"),
        }
    }
    for r in &results[1..] {
        assert_eq!(r, &results[0], "{what}: both paths, the same rows");
    }
}

#[test]
fn scriptsig_ord_stream_equals_reread() {
    stream_equals_reread(&wonky_chain(), "scriptSig ord", true);
}

#[test]
fn bitcoin_kind_ord_stream_equals_reread() {
    stream_equals_reread(&ltc_chain(), "Bitcoin-kind ord", false);
}
