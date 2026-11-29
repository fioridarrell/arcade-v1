//! On-chain collections read from a chain's ord index (collreg): read once in a block, waiting
//! for parts, first to publish, the same publisher replaces, other chains refused, and a reorg
//! that changes anything read (even one block, even a root slipped in behind) starts it again.
use arcade_chain::encode::write_varint;
use arcade_chain::hash::merkle_root;
use arcade_chain::params::{ChainParams, DIGIBYTE_MAIN};
use arcade_chain::{Block, Hash256, Header, Tx};
use arcade_chaindb::ChainDb;
use arcade_ledger::{collreg, ord, ordtypes};
use serde_json::{json, Value};
use std::sync::Arc;

/// A push as the Dogecoin dialect reads it: up to 255 bytes in one byte of length; a longer
/// body (JSON) is padded with spaces to 333 bytes, a 2-byte length the wonky-ord quirk reads as
/// 1 * 256 + 0x4d.
fn push(v: &[u8]) -> Vec<u8> {
    let mut s = if v.len() < 76 {
        vec![v.len() as u8]
    } else if v.len() <= 255 {
        vec![0x4c, v.len() as u8]
    } else {
        assert!(v.len() <= 333, "a test body of at most 333 bytes");
        vec![0x4d, 0x00, 0x01]
    };
    s.extend_from_slice(v);
    if v.len() > 255 {
        s.resize(s.len() + 333 - v.len(), b' ');
    }
    s
}

/// A transaction spending `input` (coinbase when None) to a P2PKH of `owner`.
fn tx(input: Option<(Hash256, Vec<u8>)>, owner: u8, nonce: u32) -> Tx {
    let mut o = 1i32.to_le_bytes().to_vec();
    write_varint(&mut o, 1);
    match input {
        None => {
            o.extend_from_slice(&[0; 32]);
            o.extend_from_slice(&u32::MAX.to_le_bytes());
            write_varint(&mut o, 4);
            o.extend_from_slice(&nonce.to_le_bytes());
        }
        Some((prev, sig)) => {
            o.extend_from_slice(&prev.0);
            o.extend_from_slice(&0u32.to_le_bytes());
            write_varint(&mut o, sig.len() as u64);
            o.extend_from_slice(&sig);
        }
    }
    o.extend_from_slice(&u32::MAX.to_le_bytes());
    write_varint(&mut o, 1);
    o.extend_from_slice(&4000u64.to_le_bytes());
    let script = [vec![0x76, 0xa9, 0x14], vec![owner; 20], vec![0x88, 0xac]].concat();
    write_varint(&mut o, script.len() as u64);
    o.extend_from_slice(&script);
    o.extend_from_slice(&nonce.to_le_bytes()); // lock time: keeps every txid apart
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

struct Chain {
    db: ChainDb,
    p: &'static ChainParams,
    tip: Hash256,
    height: u32,
    nonce: u32,
    _dir: tempfile::TempDir,
}

impl Chain {
    fn new() -> Chain {
        let ch = Chain::bare();
        ordtypes::build(&ch.db, ch.p.chain_no, &|_| {}).unwrap();
        ch
    }
    /// A chain whose type rows aren't built yet.
    fn bare() -> Chain {
        let dir = tempfile::tempdir().unwrap();
        let db = ChainDb::open(dir.path().join("chain.mdbx")).unwrap();
        let g = block(Hash256::ZERO, vec![tx(None, 0, 0)], 1);
        let mut p: ChainParams = DIGIBYTE_MAIN.clone();
        // A DigiByte-shaped test chain whose ord index starts at its genesis (DigiByte itself starts at its first inscription).
        p.net = "dgbreg";
        p.genesis = Box::leak(g.hash().to_hex().into_boxed_str());
        p.genesis_header = "";
        p.format = arcade_chain::params::PEPECOIN_TEST.format.clone();
        let p: &'static ChainParams = Box::leak(Box::new(p));
        db.add_indexer(p.chain_no, Arc::new(ord::OrdIndexer::new(&[]))).unwrap();
        db.connect_blocks(p, &[g.clone()]).unwrap();
        let mut ch = Chain { db, p, tip: g.hash(), height: 0, nonce: 1, _dir: dir };
        ch.empty(1);
        ch
    }
    fn connect(&mut self, txs: Vec<Tx>) {
        self.nonce += 1;
        let mut all = vec![tx(None, 0, self.nonce)];
        all.extend(txs);
        let b = block(self.tip, all, self.nonce);
        // Made-up transactions (null inputs): connected without Block::check, which would refuse them.
        self.db.connect_blocks_checked(self.p, &[b.clone()], false).unwrap();
        self.tip = b.hash();
        self.height += 1;
    }
    fn empty(&mut self, n: u32) {
        for _ in 0..n {
            self.connect(vec![]);
        }
    }
    /// Inscribe each body (collection type) to `owner`: a block of coins, then a block of
    /// reveals. Their txids.
    fn inscribe(&mut self, owner: u8, bodies: &[Vec<u8>]) -> Vec<String> {
        self.inscribe_ct(owner, collreg::CONTENT_TYPE, bodies)
    }
    fn inscribe_ct(&mut self, owner: u8, ct: &str, bodies: &[Vec<u8>]) -> Vec<String> {
        let coins: Vec<Tx> = bodies.iter().map(|_| { self.nonce += 1; tx(None, 9, self.nonce) }).collect();
        self.connect(coins.clone());
        let mut reveals = Vec::new();
        for (cb, body) in coins.iter().zip(bodies) {
            self.nonce += 1;
            assert!(body.len() <= 520, "one push");
            let s = [push(b"ord"), vec![0x51], push(ct.as_bytes()), vec![0], push(body), push(&[0x30; 71])].concat();
            reveals.push(tx(Some((cb.txid, s)), owner, self.nonce));
        }
        let ids = reveals.iter().map(|t| t.txid.to_hex()).collect();
        self.connect(reveals);
        ids
    }
    fn undo(&mut self, blocks: u32) {
        for _ in 0..blocks {
            let t = self.db.disconnect_tip(self.p.chain_no).unwrap();
            self.tip = t.hash;
            self.height -= 1;
        }
    }
    fn scan(&self) -> collreg::Pass {
        collreg::scan(&self.db, self.p, self.height).unwrap()
    }
    fn scan_batch(&self, n: usize) -> collreg::Pass {
        collreg::scan_batch(&self.db, self.p, self.height, n).unwrap()
    }
    /// Stop and start again: the database closed and opened anew (nothing kept in memory).
    fn reopen(self) -> Chain {
        let Chain { db, p, tip, height, nonce, _dir } = self;
        drop(db);
        let db = ChainDb::open(_dir.path().join("chain.mdbx")).unwrap();
        db.add_indexer(p.chain_no, Arc::new(ord::OrdIndexer::new(&[]))).unwrap();
        Chain { db, p, tip, height, nonce, _dir }
    }
    fn status(&self, txid: &str) -> Value {
        collreg::root(&self.db, self.p.chain_no, txid).map(|x| x.1).unwrap_or(Value::Null)
    }
}

const A: &str = "1111111111111111111111111111111111111111111111111111111111111111i0";
const B: &str = "2222222222222222222222222222222222222222222222222222222222222222i0";
const C: &str = "3333333333333333333333333333333333333333333333333333333333333333i0";

fn part(items: Value) -> Vec<u8> {
    json!({"p": collreg::PART_P, "v": 1, "part": 1, "values": [["Blue", "Red"]], "items": items}).to_string().into_bytes()
}

fn root(name: &str, chain: &str, parts: &[(String, Vec<u8>)], replaces: Option<&str>) -> Vec<u8> {
    let traits = vec!["Hat".to_string()];
    let mut rows = Vec::new();
    for (_, b) in parts {
        rows.extend(collreg::part_rows(b, &traits).unwrap());
    }
    let mut r = json!({"p": collreg::ROOT_P, "v": 1, "name": name, "chain": chain, "supply": 3, "traits": traits,
                       "parts": parts.iter().map(|x| x.0.clone()).collect::<Vec<_>>(), "sha256": collreg::items_digest(&rows)});
    if let Some(x) = replaces {
        r["replaces"] = json!(x);
    }
    r.to_string().into_bytes()
}

#[test]
fn collections_settle_by_the_rules() {
    let mut ch = Chain::new();
    let c = ch.p.chain_no;
    let p1 = part(json!([[A, 1, [1]], [B, 2, [-1]]]));
    let p1id = ch.inscribe(5, &[p1.clone()]).remove(0);
    let dogs = ch.inscribe(5, &[root("Dogs", "dgb", &[(p1id.clone(), p1.clone())], None)]).remove(0);
    // Read as soon as it is in a block.
    assert_eq!(collreg::CONFIRMATIONS, 1);
    let pass = ch.scan();
    assert_eq!((pass.read, pass.settled), (2, 1), "{pass:?}");
    let v = ch.status(&dogs);
    assert_eq!((v["status"].as_str(), v["count"].as_u64(), v["missing"].as_u64(), v["name"].as_str()), (Some("active"), Some(2), Some(1), Some("Dogs")), "{v}");
    let (n, _) = collreg::root(&ch.db, c, &dogs).unwrap();
    let items = collreg::items(&ch.db, c, n, 0, collreg::PAGE);
    assert_eq!(items.iter().map(|x| (x.0, x.1[0].as_str().unwrap().to_string())).collect::<Vec<_>>(), vec![(1, A.to_string()), (2, B.to_string())]);
    assert_eq!(items[0].1[1], json!(["Red"]));
    assert_eq!(collreg::of(&ch.db, c, &ord::parse_iid(B).unwrap()), Some((n, 2)));
    assert_eq!(collreg::items(&ch.db, c, n, 1, 10).len(), 1, "paged from an offset");
    // A second pass changes nothing.
    let again = ch.scan();
    assert!(!again.changed() && !again.more, "{again:?}");

    // Someone else names B: claimed. Items on another chain: refused. Its part not here yet: waiting.
    let p2 = part(json!([[B, 1, [0]], [C, 2, [0]]]));
    let p2id = ch.inscribe(7, &[p2.clone()]).remove(0);
    let late = part(json!([[C, 3, [0]]]));
    let late_id = "ab".repeat(32);
    let ids = ch.inscribe(7, &[
        root("Copy", "dgb", &[(p2id.clone(), p2.clone())], None),
        root("Elsewhere", "doge", &[(p2id.clone(), p2.clone())], None),
        root("Later", "dgb", &[(late_id.clone(), late.clone())], None),
    ]);
    ch.scan();
    assert_eq!(ch.status(&ids[0])["status"], "claimed");
    assert!(ch.status(&ids[0])["reason"].as_str().unwrap().contains("Dogs"));
    assert_eq!(ch.status(&ids[1])["status"], "refused");
    assert_eq!(ch.status(&ids[2])["status"], "waiting");

    // Another address can't replace Dogs; its own publisher can, and B goes with it.
    let p3 = part(json!([[A, 1, [0]], [C, 3, [1]]]));
    let p3id = ch.inscribe(7, &[p3.clone()]).remove(0);
    let theirs = ch.inscribe(7, &[root("Dogs 2", "dgb", &[(p3id.clone(), p3.clone())], Some(&dogs[..64]))]).remove(0);
    let mine = ch.inscribe(5, &[root("Dogs 2", "dgb", &[(p3id.clone(), p3.clone())], Some(&dogs[..64]))]).remove(0);
    ch.scan();
    assert_eq!(ch.status(&theirs)["status"], "refused");
    assert_eq!(ch.status(&mine)["status"], "active", "{}", ch.status(&mine));
    assert_eq!(ch.status(&dogs)["status"], "replaced");
    assert!(collreg::of(&ch.db, c, &ord::parse_iid(B).unwrap()).is_none(), "the replaced root's items are let go");
    let (m, _) = collreg::root(&ch.db, c, &mine).unwrap();
    assert_eq!(collreg::of(&ch.db, c, &ord::parse_iid(A).unwrap()), Some((m, 1)));

    // The late part arrives (as the txid the root named it can't be: that root waits on).
    assert_eq!(ch.status(&ids[2])["status"], "waiting");

    // A reorg that moves a read collection inscription: everything is read again.
    ch.undo(4); // mine's blocks and theirs's go
    ch.inscribe(9, &[part(json!([[A, 1, [0]]]))]);
    assert!(ch.scan().restarted);
    ch.scan();
    assert!(ch.status(&mine).is_null(), "gone with its blocks");
    assert_eq!(ch.status(&dogs)["status"], "active", "read again: nothing replaced it any more");

    // A one-block reorg that puts a root behind the reading position: the last row read was a
    // plain JSON inscription (not a collection); in its place now sits a new root.
    ch.inscribe_ct(9, "application/json", &[b"{\"hello\":1}".to_vec()]);
    assert_eq!(ch.scan().read, 0, "read past it");
    ch.undo(2);
    let slipped = ch.inscribe(9, &[root("Slipped", "dgb", &[(p1id.clone(), p1.clone())], None)]).remove(0);
    assert!(ch.scan().restarted, "the last row read changed: read again");
    ch.scan();
    assert_eq!(ch.status(&slipped)["status"], "claimed", "seen, though it sat behind the reading position: {}", ch.status(&slipped));
}

/// `n` plain JSON inscriptions (PRC-20-like mints), not collections.
fn mints(ch: &mut Chain, n: usize) {
    let bodies: Vec<Vec<u8>> = (0..n).map(|i| format!("{{\"p\":\"prc-20\",\"op\":\"mint\",\"amt\":\"{i}\"}}").into_bytes()).collect();
    ch.inscribe_ct(9, "application/json", &bodies);
}

/// A big JSON index is read a batch at a time from the saved position, with real progress from
/// the first batch, and every collection in it is still found.
#[test]
fn a_big_index_is_read_in_batches() {
    let mut ch = Chain::new();
    mints(&mut ch, 25);
    let p1 = part(json!([[A, 1, [1]], [B, 2, [-1]]]));
    let p1id = ch.inscribe(5, &[p1.clone()]).remove(0);
    mints(&mut ch, 25);
    let dogs = ch.inscribe(5, &[root("Dogs", "dgb", &[(p1id, p1)], None)]).remove(0);
    let total = 25 + 1 + 25 + 1;
    let first = ch.scan_batch(10);
    assert!(first.more, "{first:?}");
    assert_eq!((first.seq, first.of), (10, total), "progress from the first batch: {first:?}");
    assert!(first.height > 0);
    let mut passes = 1;
    let mut last = first;
    while last.more {
        let p = ch.scan_batch(10);
        assert!(p.seq - last.seq <= 10, "never more than a batch: {p:?}");
        assert!(p.height >= last.height);
        last = p;
        passes += 1;
        assert!(passes < 20);
    }
    assert_eq!((last.seq, last.of, passes), (total, total, 6), "{last:?}");
    assert_eq!(ch.status(&dogs)["status"], "active", "{}", ch.status(&dogs));
    let again = ch.scan_batch(10);
    assert!(!again.more && !again.changed(), "{again:?}");
}

/// The ord index adds rows while collections reads: each pass stays one batch, the reader
/// doesn't chase the newest rows within a pass, and it catches up once they stop coming.
#[test]
fn the_ord_index_growing_during_a_round() {
    let mut ch = Chain::new();
    mints(&mut ch, 12);
    let a = ch.scan_batch(5);
    assert_eq!((a.seq, a.of, a.more), (5, 12, true), "{a:?}");
    mints(&mut ch, 12); // the ord index builds on
    let b = ch.scan_batch(5);
    assert_eq!((b.seq, b.of, b.more), (10, 24, true), "one batch, against what there is now: {b:?}");
    let p1 = part(json!([[A, 1, [1]], [B, 2, [-1]]]));
    let p1id = ch.inscribe(5, &[p1.clone()]).remove(0);
    let dogs = ch.inscribe(5, &[root("Dogs", "dgb", &[(p1id, p1)], None)]).remove(0);
    let mut p = ch.scan_batch(5);
    let mut n = 0;
    while p.more {
        p = ch.scan_batch(5);
        n += 1;
        assert!(n < 20);
    }
    assert_eq!((p.seq, p.of), (26, 26), "{p:?}");
    assert_eq!(ch.status(&dogs)["status"], "active");
}

/// A stop in the middle of a round: the next start goes on from the saved position, reads
/// nothing twice, and settles the same collections.
#[test]
fn a_restart_mid_round_resumes() {
    let mut ch = Chain::new();
    let p1 = part(json!([[A, 1, [1]], [B, 2, [-1]]]));
    let p1id = ch.inscribe(5, &[p1.clone()]).remove(0);
    mints(&mut ch, 20);
    let dogs = ch.inscribe(5, &[root("Dogs", "dgb", &[(p1id, p1)], None)]).remove(0);
    let a = ch.scan_batch(8);
    let b = ch.scan_batch(8);
    assert_eq!((a.read, b.seq, b.more), (1, 16, true), "the part, then mints: {a:?} {b:?}");
    let ch = ch.reopen();
    let c = ch.scan_batch(8);
    assert_eq!((c.seq, c.more, c.restarted), (22, false, false), "went on from row 16: {c:?}");
    assert_eq!(c.read, 1, "only the root is new; the part isn't read twice: {c:?}");
    assert_eq!(ch.status(&dogs)["status"], "active", "{}", ch.status(&dogs));
}

type Tables = Vec<(String, Vec<(Vec<u8>, Vec<u8>)>)>;

/// Every row of the collection tables on the test chain.
fn tables(ch: &Chain) -> Tables {
    let c = ch.p.chain_no;
    collreg::TABLES.iter().map(|t| (t.to_string(), ch.db.store(c).read(|r| r.scan_prefix(t, &c.to_be_bytes())).unwrap())).collect()
}

fn one_pass(ch: &Chain, tip: u32, batch: usize, rowwise: bool) -> collreg::Pass {
    if rowwise { collreg::scan_batch_rowwise(&ch.db, ch.p, tip, batch) } else { collreg::scan_batch(&ch.db, ch.p, tip, batch) }.unwrap()
}

/// Passes until one leaves nothing more to read (at `tip`).
fn catch_up(ch: &Chain, tip: u32, batch: usize, rowwise: bool) -> Vec<collreg::Pass> {
    let mut v = Vec::new();
    loop {
        let p = one_pass(ch, tip, batch, rowwise);
        let more = p.more;
        v.push(p);
        if !more {
            return v;
        }
        assert!(v.len() < 100);
    }
}

/// A catch-up of thousands of JSON rows with collections mixed in and the newest rows not yet
/// deep enough: the sorted pages give exactly the tables (and, batch for batch, the passes) the
/// row-by-row reading gave, and one big page gives the same tables.
#[test]
fn sorted_catch_up_reads_the_same_as_row_by_row() {
    let mut ch = Chain::new();
    let c = ch.p.chain_no;
    mints(&mut ch, 1500);
    let p1 = part(json!([[A, 1, [1]], [B, 2, [-1]]]));
    let p1id = ch.inscribe(5, std::slice::from_ref(&p1)).remove(0);
    mints(&mut ch, 700);
    let dogs = ch.inscribe(5, &[root("Dogs", "dgb", &[(p1id.clone(), p1.clone())], None)]).remove(0);
    let claimed = ch.inscribe(6, &[root("Copy", "dgb", &[(p1id.clone(), p1.clone())], None)]).remove(0);
    let refused = ch.inscribe(5, &[root("Elsewhere", "doge", &[(p1id.clone(), p1.clone())], None)]).remove(0);
    let waiting = ch.inscribe(5, &[root("Later", "dgb", &[("ab".repeat(32), p1.clone())], None)]).remove(0);
    mints(&mut ch, 800);
    let p3 = part(json!([[C, 1, [0]]]));
    let p3id = ch.inscribe(7, std::slice::from_ref(&p3)).remove(0);
    let top = ch.inscribe(7, &[root("Top", "dgb", &[(p3id, p3)], None)]).remove(0);
    mints(&mut ch, 300);
    // First with the last root and mints above the confirmation depth, then at the tip.
    let tips = [ch.height - 3, ch.height];

    let mut old = Vec::new();
    let mut old_t = Vec::new();
    for tip in tips {
        old.push(catch_up(&ch, tip, 700, true));
        old_t.push(tables(&ch));
    }
    assert!(old[0].len() > 3 && !old[0].last().unwrap().more, "{:?}", old[0].last());
    assert_eq!(old[1].last().unwrap().seq, old[1].last().unwrap().of);
    for (id, s) in [(&dogs, "active"), (&claimed, "claimed"), (&refused, "refused"), (&waiting, "waiting"), (&top, "active")] {
        assert_eq!(ch.status(id)["status"], s, "{id}: {}", ch.status(id));
    }

    collreg::wipe(&ch.db, c).unwrap();
    for (i, tip) in tips.into_iter().enumerate() {
        assert_eq!(catch_up(&ch, tip, 700, false), old[i], "the same passes, batch for batch");
        assert_eq!(tables(&ch), old_t[i], "the same tables after stage {i}");
    }

    collreg::wipe(&ch.db, c).unwrap();
    for (i, tip) in tips.into_iter().enumerate() {
        let p = catch_up(&ch, tip, collreg::BATCH, false);
        assert_eq!(p.len(), 1, "one page: {p:?}");
        assert_eq!((p[0].seq, p[0].of, p[0].height), (old[i].last().unwrap().seq, old[i].last().unwrap().of, old[i].last().unwrap().height));
        assert_eq!(tables(&ch), old_t[i], "one big page, the same tables after stage {i}");
    }
}

/// Reorgs in the middle of a catch-up: one only past the reading position (read on), one that
/// takes the last row read (read again). The sorted pages pass for pass as the row-by-row ones.
#[test]
fn a_reorg_during_catch_up_reads_the_same() {
    fn run(rowwise: bool) -> (Vec<collreg::Pass>, Tables) {
        let mut ch = Chain::new();
        mints(&mut ch, 1200);
        let p1 = part(json!([[A, 1, [1]], [B, 2, [-1]]]));
        let p1id = ch.inscribe(5, std::slice::from_ref(&p1)).remove(0);
        let dogs = ch.inscribe(5, &[root("Dogs", "dgb", &[(p1id.clone(), p1.clone())], None)]).remove(0);
        mints(&mut ch, 1200);
        let mut passes = vec![one_pass(&ch, ch.height, 1000, rowwise)];
        assert_eq!((passes[0].seq, passes[0].more), (1000, true), "{:?}", passes[0]);
        // Rows not read yet go: read on.
        ch.undo(2);
        let slipped = ch.inscribe(9, &[root("Slipped", "dgb", &[(p1id.clone(), p1.clone())], None)]).remove(0);
        mints(&mut ch, 900);
        passes.push(one_pass(&ch, ch.height, 1000, rowwise));
        assert_eq!((passes[1].seq, passes[1].restarted), (2000, false), "{:?}", passes[1]);
        // The last row read goes: read again, from the start.
        ch.undo(2);
        mints(&mut ch, 300);
        passes.extend(catch_up(&ch, ch.height, 1000, rowwise));
        assert!(passes[2].restarted, "{:?}", passes[2]);
        passes.extend(catch_up(&ch, ch.height, 1000, rowwise));
        let end = passes.last().unwrap();
        assert_eq!((end.seq, end.of), (1200 + 2 + 1 + 300, 1200 + 2 + 1 + 300), "{end:?}");
        assert_eq!(ch.status(&dogs)["status"], "active");
        assert_eq!(ch.status(&slipped)["status"], "claimed");
        (passes, tables(&ch))
    }
    let (old, old_t) = run(true);
    let (new, new_t) = run(false);
    assert_eq!(new, old);
    assert_eq!(new_t, old_t);
}

// ---------------- the collection list (ordtypes C|0xFE) ----------------

fn pass_json(ch: &Chain, tip: u32, batch: usize) -> collreg::Pass {
    collreg::scan_batch_json(&ch.db, ch.p, tip, batch).unwrap()
}

/// Passes until one leaves nothing more to read, from the list (`list`) or every json row.
fn catch_up_with(ch: &Chain, tip: u32, batch: usize, list: bool) -> Vec<collreg::Pass> {
    let mut v = Vec::new();
    loop {
        let p = if list { collreg::scan_batch(&ch.db, ch.p, tip, batch).unwrap() } else { pass_json(ch, tip, batch) };
        let more = p.more;
        v.push(p);
        if !more {
            return v;
        }
        assert!(v.len() < 100);
    }
}

fn list_prefix(c: u16) -> Vec<u8> {
    arcade_store::KeyBuf::new().u16(c).u8(0xFE).done()
}

/// The list holds exactly the json rows of the collection type from its `from`, and nothing else.
fn list_is_right(ch: &Chain) -> u64 {
    let c = ch.p.chain_no;
    let m = ordtypes::meta(&ch.db, c).unwrap();
    let from = m.coll_from.expect("the list is kept");
    let g = ordtypes::group_index("json").unwrap();
    let mut want = Vec::new();
    for s in from..m.next[g as usize] {
        let n = ordtypes::row(&ch.db, c, g, s).unwrap();
        let iid = collreg::iid_of_number(&ch.db, c, n).unwrap();
        let rec: Value = serde_json::from_slice(&ch.db.ord_read(c, |o| o.insc(&iid)).unwrap().unwrap()).unwrap();
        if ordtypes::is_coll(rec["ct"].as_str().unwrap()) {
            want.push((s, n));
        }
    }
    let have: Vec<(u64, u64)> = ch.db.store(c).read(|r| r.scan_prefix(ordtypes::TYPES, &list_prefix(c))).unwrap()
        .into_iter().map(|(k, v)| (u64::from_be_bytes(k[3..11].try_into().unwrap()), u64::from_be_bytes(v[..8].try_into().unwrap()))).collect();
    assert_eq!(have, want, "the collection list (from {from})");
    want.len() as u64
}

/// Thousands of JSON mints with roots and parts mixed in: some before the build (in its rows and
/// in its tail), some after (added with their blocks).
fn mixed_chain() -> (Chain, Vec<String>) {
    let mut ch = Chain::bare();
    mints(&mut ch, 1500);
    let p1 = part(json!([[A, 1, [1]], [B, 2, [-1]]]));
    let p1id = ch.inscribe(5, std::slice::from_ref(&p1)).remove(0);
    mints(&mut ch, 700);
    let dogs = ch.inscribe(5, &[root("Dogs", "dgb", &[(p1id.clone(), p1.clone())], None)]).remove(0);
    let claimed = ch.inscribe(6, &[root("Copy", "dgb", &[(p1id.clone(), p1.clone())], None)]).remove(0);
    mints(&mut ch, 400);
    let refused = ch.inscribe(5, &[root("Elsewhere", "doge", &[(p1id.clone(), p1.clone())], None)]).remove(0);
    // The newest 300 json rows and that root in the build's last write.
    mints(&mut ch, 300);
    assert!(ordtypes::build_tail(&ch.db, ch.p.chain_no, 301, &|_| {}).unwrap() > 0);
    assert_eq!(ordtypes::meta(&ch.db, ch.p.chain_no).unwrap().coll_from, Some(0), "a build keeps the list from the start");
    let waiting = ch.inscribe(5, &[root("Later", "dgb", &[("ab".repeat(32), p1.clone())], None)]).remove(0);
    mints(&mut ch, 800);
    let p3 = part(json!([[C, 1, [0]]]));
    let p3id = ch.inscribe(7, std::slice::from_ref(&p3)).remove(0);
    let top = ch.inscribe(7, &[root("Top", "dgb", &[(p3id, p3)], None)]).remove(0);
    mints(&mut ch, 300);
    mints(&mut ch, 200);
    assert_eq!(list_is_right(&ch), 7);
    (ch, vec![dogs, claimed, refused, waiting, top])
}

/// The list gives exactly the passes and tables reading every json row gives: page for page,
/// with the newest rows not deep enough (the stop found by halving) and at the tip, and in one
/// big page.
#[test]
fn the_collection_list_reads_the_same_as_the_json_rows() {
    let (ch, ids) = mixed_chain();
    let c = ch.p.chain_no;
    // The last root's two blocks of mints after it above the confirmation depth, then only the
    // last block of mints (the stop between json rows, found by halving), then at the tip.
    let tips = [ch.height - 4, ch.height - 1, ch.height];
    for batch in [700, 333, collreg::BATCH] {
        let mut old = Vec::new();
        let mut old_t = Vec::new();
        for tip in tips {
            old.push(catch_up_with(&ch, tip, batch, false));
            old_t.push(tables(&ch));
        }
        if batch == 700 {
            for (id, s) in ids.iter().zip(["active", "claimed", "refused", "waiting", "active"]) {
                assert_eq!(ch.status(id)["status"], s, "{id}: {}", ch.status(id));
            }
            let ends: Vec<u64> = old.iter().map(|p| p.last().unwrap().seq).collect();
            let top_seq = 1500 + 1 + 700 + 2 + 400 + 1 + 300 + 1 + 800 + 1 + 1;
            assert_eq!(ends, vec![top_seq, top_seq + 300, top_seq + 500], "stops between json rows");
        }
        collreg::wipe(&ch.db, c).unwrap();
        for (i, tip) in tips.into_iter().enumerate() {
            assert_eq!(catch_up_with(&ch, tip, batch, true), old[i], "the same passes, page for page (batch {batch}, stage {i})");
            assert_eq!(tables(&ch), old_t[i], "the same tables (batch {batch}, stage {i})");
        }
        collreg::wipe(&ch.db, c).unwrap();
    }
}

/// Reorgs with the list: of blocks from before the build (their rows have no undo records:
/// `trim` drops their list rows), past the reading position (read on), taking the last row
/// read (read again), and taking a root read already. The same passes and tables as reading
/// every json row.
#[test]
fn a_reorg_reads_the_same_from_the_list() {
    fn run(list: bool) -> (Vec<collreg::Pass>, Tables) {
        let mut ch = Chain::bare();
        let c = ch.p.chain_no;
        let one = |ch: &Chain| if list { collreg::scan_batch(&ch.db, ch.p, ch.height, 1000).unwrap() } else { pass_json(ch, ch.height, 1000) };
        mints(&mut ch, 1200);
        let p1 = part(json!([[A, 1, [1]], [B, 2, [-1]]]));
        let p1id = ch.inscribe(5, std::slice::from_ref(&p1)).remove(0);
        let dogs = ch.inscribe(5, &[root("Dogs", "dgb", &[(p1id.clone(), p1.clone())], None)]).remove(0);
        mints(&mut ch, 1200);
        ordtypes::build_tail(&ch.db, c, 100, &|_| {}).unwrap();
        let mut passes = vec![one(&ch)];
        assert_eq!((passes[0].seq, passes[0].more), (1000, true), "{:?}", passes[0]);
        // Blocks from before the build, not read yet, go: read on.
        ch.undo(2);
        let slipped = ch.inscribe(9, &[root("Slipped", "dgb", &[(p1id.clone(), p1.clone())], None)]).remove(0);
        mints(&mut ch, 900);
        list_is_right(&ch);
        passes.push(one(&ch));
        assert_eq!((passes[1].seq, passes[1].restarted), (2000, false), "{:?}", passes[1]);
        // The last row read goes (blocks after the build): read again, from the start.
        ch.undo(2);
        mints(&mut ch, 300);
        list_is_right(&ch);
        let at = passes.len();
        passes.extend(catch_up_with(&ch, ch.height, 1000, list));
        assert!(passes[at].restarted, "{:?}", passes[at]);
        passes.extend(catch_up_with(&ch, ch.height, 1000, list));
        let end = passes.last().unwrap();
        assert_eq!((end.seq, end.of), (1200 + 2 + 1 + 300, 1200 + 2 + 1 + 300), "{end:?}");
        assert_eq!(ch.status(&dogs)["status"], "active");
        assert_eq!(ch.status(&slipped)["status"], "claimed");
        // Back into the build's own blocks, taking a root read already: read again.
        ch.undo(6);
        let again = ch.inscribe(5, &[root("Dogs again", "dgb", &[(p1id.clone(), p1.clone())], None)]).remove(0);
        mints(&mut ch, 50);
        assert_eq!(list_is_right(&ch), 2, "the part and the new root");
        let at = passes.len();
        passes.extend(catch_up_with(&ch, ch.height, 1000, list));
        assert!(passes[at].restarted, "{:?}", passes[at]);
        passes.extend(catch_up_with(&ch, ch.height, 1000, list));
        assert!(ch.status(&dogs).is_null() && ch.status(&slipped).is_null());
        assert_eq!(ch.status(&again)["status"], "active", "{}", ch.status(&again));
        (passes, tables(&ch))
    }
    let (old, old_t) = run(false);
    let (new, new_t) = run(true);
    assert_eq!(new, old);
    assert_eq!(new_t, old_t);
}

/// Types built by a version without the list (counters without `from`, and list rows a
/// downgrade left): collections reads the json rows; the next block keeps the list from the
/// json count then (the old rows dropped), and the reading goes over to it there. The same
/// passes and tables as reading every json row.
#[test]
fn types_built_before_the_list_read_the_same() {
    fn run(list: bool) -> (Vec<collreg::Pass>, Tables) {
        let mut ch = Chain::bare();
        let c = ch.p.chain_no;
        let one = |ch: &Chain, batch: usize| if list { collreg::scan_batch(&ch.db, ch.p, ch.height, batch).unwrap() } else { pass_json(ch, ch.height, batch) };
        mints(&mut ch, 1500);
        let p1 = part(json!([[A, 1, [1]], [B, 2, [-1]]]));
        let p1id = ch.inscribe(5, std::slice::from_ref(&p1)).remove(0);
        let dogs = ch.inscribe(5, &[root("Dogs", "dgb", &[(p1id.clone(), p1.clone())], None)]).remove(0);
        mints(&mut ch, 1500);
        ordtypes::build_tail(&ch.db, c, 0, &|_| {}).unwrap();
        let mk = arcade_store::KeyBuf::new().u16(c).u8(0xFF).done();
        let v = ch.db.store(c).read(|r| r.get(ordtypes::TYPES, &mk)).unwrap().unwrap();
        ch.db.store(c).write(|w| w.put(ordtypes::TYPES, &mk, &v[..80])).unwrap();
        assert_eq!(ordtypes::meta(&ch.db, c).unwrap().coll_from, None);
        assert!(ordtypes::coll_page(&ch.db, c, 0, 10).unwrap().is_none(), "no list: the json rows");
        let mut passes = vec![one(&ch, 1000), one(&ch, 1000)];
        assert_eq!((passes[1].seq, passes[1].read), (2000, 2), "{:?}", passes[1]);
        // The first block after the upgrade.
        let copy = ch.inscribe(6, &[root("Copy", "dgb", &[(p1id.clone(), p1.clone())], None)]).remove(0);
        assert_eq!(ordtypes::meta(&ch.db, c).unwrap().coll_from, Some(1500 + 2 + 1500), "kept from the json count before that block");
        assert_eq!(list_is_right(&ch), 1, "only the new root; the old rows went");
        mints(&mut ch, 1000);
        let p3 = part(json!([[C, 1, [0]]]));
        let p3id = ch.inscribe(7, std::slice::from_ref(&p3)).remove(0);
        let top = ch.inscribe(7, &[root("Top", "dgb", &[(p3id, p3)], None)]).remove(0);
        mints(&mut ch, 400);
        assert_eq!(list_is_right(&ch), 3);
        passes.extend(catch_up_with(&ch, ch.height, 300, list));
        let end = passes.last().unwrap();
        assert_eq!(end.seq, end.of, "{end:?}");
        for (id, s) in [(&dogs, "active"), (&copy, "claimed"), (&top, "active")] {
            assert_eq!(ch.status(id)["status"], s, "{id}: {}", ch.status(id));
        }
        (passes, tables(&ch))
    }
    let (old, old_t) = run(false);
    let (new, new_t) = run(true);
    assert_eq!(new, old);
    assert_eq!(new_t, old_t);
}

#[test]
fn the_collection_type_is_in_the_json_group() {
    assert_eq!(ordtypes::GROUP_NAMES[ordtypes::group_of(collreg::CONTENT_TYPE) as usize], "json");
    assert!(ordtypes::is_coll("Application/Vnd.Arcade.Collection+JSON; charset=utf-8") && !ordtypes::is_coll("application/json"));
}
