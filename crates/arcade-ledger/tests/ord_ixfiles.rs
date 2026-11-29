//! The ord family's index files (docs/INDEXFILES.md §9) under the real ord index: every reader
//! the explorer and the API use for the converted tables gives the same answer from the files
//! as from the tables, also once the settled rows are only in the files, and a reorg near the
//! tip stays the tables' business.
use arcade_chain::encode::write_varint;
use arcade_chain::hash::merkle_root;
use arcade_chain::params::{ChainParams, DIGIBYTE_MAIN};
use arcade_chain::{Block, Hash256, Header, Tx};
use arcade_chaindb::ixconv::{Layout, Options};
use arcade_chaindb::ixfile::Kind;
use arcade_chaindb::ixord;
use arcade_chaindb::db::UNDO_DEPTH;
use arcade_chaindb::schema::{k_state, STATE};
use arcade_chaindb::ChainDb;
use arcade_ledger::{collreg, ord, sites};
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

pub fn push(o: &mut Vec<u8>, b: &[u8]) {
    if b.len() < 76 {
        o.push(b.len() as u8);
    } else {
        o.push(76);
        o.push(b.len() as u8);
    }
    o.extend_from_slice(b);
}

/// A transaction spending `inputs` (each with its scriptSig) to `outputs` (value, script).
pub fn tx(inputs: &[(Hash256, u32, Vec<u8>)], outputs: &[(u64, Vec<u8>)], nonce: u32) -> Tx {
    let mut o = 1i32.to_le_bytes().to_vec();
    if inputs.is_empty() {
        write_varint(&mut o, 1);
        o.extend_from_slice(&[0; 32]);
        o.extend_from_slice(&u32::MAX.to_le_bytes());
        write_varint(&mut o, 4);
        o.extend_from_slice(&nonce.to_le_bytes());
        o.extend_from_slice(&u32::MAX.to_le_bytes());
    } else {
        write_varint(&mut o, inputs.len() as u64);
        for (t, v, sig) in inputs {
            o.extend_from_slice(&t.0);
            o.extend_from_slice(&v.to_le_bytes());
            write_varint(&mut o, sig.len() as u64);
            o.extend_from_slice(sig);
            o.extend_from_slice(&u32::MAX.to_le_bytes());
        }
    }
    write_varint(&mut o, outputs.len() as u64);
    for (v, s) in outputs {
        o.extend_from_slice(&v.to_le_bytes());
        write_varint(&mut o, s.len() as u64);
        o.extend_from_slice(s);
    }
    o.extend_from_slice(&0u32.to_le_bytes());
    Tx::parse(&o).unwrap()
}

pub fn block(prev: Hash256, txs: Vec<Tx>, time: u32) -> Block {
    let ids: Vec<_> = txs.iter().map(|t| t.txid).collect();
    let header = Header { version: 1, prev, merkle_root: merkle_root(&ids), time, bits: 0x207fffff, nonce: 0 };
    let mut raw = header.encode().to_vec();
    write_varint(&mut raw, txs.len() as u64);
    for t in &txs {
        raw.extend_from_slice(&t.raw);
    }
    Block::parse(&raw).unwrap()
}

pub fn p2pkh(tag: u8) -> Vec<u8> {
    [vec![0x76, 0xa9, 0x14], vec![tag; 20], vec![0x88, 0xac]].concat()
}

/// A single-transaction Doginal: "ord", 1, its type, 0, its body, then a signature.
pub fn envelope(ct: &str, body: &[u8]) -> Vec<u8> {
    let mut s = Vec::new();
    push(&mut s, b"ord");
    s.push(0x51);
    push(&mut s, ct.as_bytes());
    s.push(0);
    push(&mut s, body);
    push(&mut s, &[0x30; 71]);
    s
}

/// A chain of `n` blocks: from block 2 on each inscribes one (spending the coinbase before it);
/// every 5th moves the inscription of 12 blocks back, every 9th burns the one of 20 back (sent
/// to the fee: its record gets `burned`).
pub fn chain(g: &Block, n: u32) -> Vec<Block> {
    let mut prev = (g.hash(), g.txs[0].txid);
    let mut at: HashMap<u32, Hash256> = HashMap::new();
    let mut out = Vec::new();
    for h in 1..=n {
        let cb = tx(&[], &[(1000, p2pkh((h % 7) as u8))], h);
        let mut txs = vec![cb.clone()];
        if h >= 2 {
            let (ct, body) = match h % 4 {
                0 => ("text/plain;charset=utf-8", format!("hello {h}").into_bytes()),
                1 => ("application/json", format!(r#"{{"p":"drc-20","op":"mint","tick":"abcd","amt":"{h}"}}"#).into_bytes()),
                2 => ("image/png", vec![0x89, b'P', b'N', b'G', h as u8]),
                _ => ("application/json", format!(r#"{{"p":"mesh","n":{h}}}"#).into_bytes()),
            };
            let t = tx(&[(prev.1, 0, envelope(ct, &body))], &[(1000, p2pkh(9))], 0);
            at.insert(h, t.txid);
            txs.push(t);
        }
        if h % 5 == 0 && h > 12 {
            if let Some(from) = at.get(&(h - 12)).copied() {
                let t = tx(&[(from, 0, vec![0x51])], &[(1000, p2pkh(11))], h);
                at.insert(h - 12, t.txid);
                txs.push(t);
            }
        }
        if h % 9 == 0 && h > 20 {
            if let Some(from) = at.remove(&(h - 20)) {
                txs.push(tx(&[(from, 0, vec![0x52])], &[(0, vec![0x6a])], h));
            }
        }
        let b = block(prev.0, txs, 10 + h);
        prev = (b.hash(), cb.txid);
        out.push(b);
    }
    out
}

pub struct Arcade {
    pub _dir: tempfile::TempDir,
    pub db: ChainDb,
    pub p: &'static ChainParams,
}

pub fn arcade(g: &Block) -> Arcade {
    let dir = tempfile::tempdir().unwrap();
    let db = ChainDb::open(dir.path().join("chain.mdbx")).unwrap();
    let mut p: ChainParams = DIGIBYTE_MAIN.clone();
    p.net = "dgbreg"; // the Dogecoin dialect, read from genesis
    p.genesis = Box::leak(g.hash().to_hex().into_boxed_str());
    p.genesis_header = "";
    p.value_rules = None;
    p.block_rules = None;
    p.format = arcade_chain::params::PEPECOIN_TEST.format;
    let p: &'static ChainParams = Box::leak(Box::new(p));
    db.add_indexer(p.chain_no, Arc::new(ord::OrdIndexer::new(ord::RIDERS))).unwrap();
    db.connect_blocks(p, std::slice::from_ref(g)).unwrap();
    Arcade { _dir: dir, db, p }
}

pub fn opts() -> Options {
    Options { layout: Layout { range: 100, era_ranges: 2, depth: UNDO_DEPTH }, level: 3, threads: 2, chunk_rows: 300, checkpoint_rows: 1000, free_bytes: None, floor_bytes: 0 }
}

/// What every reader of the converted tables says.
pub fn answers(a: &Arcade, tip: u32) -> Vec<String> {
    let (db, p, c) = (&a.db, a.p, a.p.chain_no);
    let count = ord::count(db, c);
    let mut out = vec![format!("count {count}")];
    let mut ids: Vec<String> = Vec::new();
    for n in 0..count + 3 {
        let iid = ord::resolve(db, c, &n.to_string());
        out.push(format!("#{n}: {:?} {:?}", iid.map(|b| ord::iid_str(&b)), collreg::iid_of_number(db, c, n).map(|b| ord::iid_str(&b))));
        if let Some(b) = iid {
            ids.push(ord::iid_str(&b));
        }
    }
    ids.push(format!("{}i0", Hash256([0xee; 32]).to_hex()));
    for id in &ids {
        let iid = ord::parse_iid(id).unwrap();
        let txid = &id[..64];
        out.push(format!(
            "{id}: {:?} by txid {:?} number {:?} at {:?} content {:?}",
            ord::inscription(db, p, id).map(|v| v.to_string()),
            ord::resolve(db, c, txid).map(|b| ord::iid_str(&b)),
            ord::number_of(db, c, &iid),
            ord::location(db, p, id),
            ord::content(db, p, id).map(|(ct, b)| format!("{ct} {}", hex::encode(b))),
        ));
    }
    for (lo, hi) in [(0, 3), (0, count + 10), (5, 50), (100, 400), (count.saturating_sub(5), count + 5), (7, 7)] {
        out.push(format!("types {lo}..{hi}: {:?}", ord::content_types(db, c, lo, hi)));
        out.push(format!("sites {lo}..{hi}: {:?}", sites::records(db, c, lo, hi)));
    }
    for n in 0..=tip / 100 + 1 {
        out.push(format!("chunk {n}: {:?}", ord::chunk(db, p, n)));
    }
    for h in 0..=tip + 1 {
        out.push(format!("line {h}: {:?}", ord::block_line(db, c, h).map(hex::encode)));
    }
    out
}

pub fn same(a: &[String], b: &[String], what: &str) {
    assert_eq!(a.len(), b.len(), "{what}");
    for (x, y) in a.iter().zip(b) {
        assert_eq!(x, y, "{what}");
    }
}

/// What removing converted ord rows will do: settled rows go from the four tables (but records
/// a later block marked after their range ended), and the tables are flagged trimmed.
pub fn remove_settled(a: &Arcade, upto: u32, range: u32) -> usize {
    let (db, c) = (&a.db, a.p.chain_no);
    let insc: HashMap<Vec<u8>, Vec<u8>> = db.scan_all(ixord::INSC).unwrap().into_iter().collect();
    let h_of = |iid: &[u8]| ixord::rec_info(&insc[&[&c.to_be_bytes()[..], iid].concat()]).unwrap().height;
    let mut gone: Vec<(&str, Vec<u8>)> = Vec::new();
    for (k, _) in db.scan_all(ixord::BLOCK).unwrap() {
        if u32::from_be_bytes(k[2..6].try_into().unwrap()) <= upto {
            gone.push((ixord::BLOCK, k));
        }
    }
    for (k, _) in db.scan_all(ixord::IDS).unwrap() {
        if h_of(&k[2..]) <= upto {
            gone.push((ixord::IDS, k));
        }
    }
    for (k, v) in db.scan_all(ixord::NUM).unwrap() {
        if h_of(&v) <= upto {
            gone.push((ixord::NUM, k));
        }
    }
    for (k, v) in &insc {
        let h = ixord::rec_info(v).unwrap().height;
        if h <= upto && *ixord::rec_at(v, arcade_chaindb::ixconv::range_end(range, h)).unwrap() == v[..] {
            gone.push((ixord::INSC, k.clone()));
        }
    }
    db.wstore(c)
        .unwrap()
        .write(|w| {
            for (t, k) in &gone {
                w.del(t, k)?;
            }
            for k in Kind::ORD {
                w.put(STATE, &k_state(c, &arcade_chaindb::ixset::trimmed_name(k)), b"1")?;
            }
            Ok(())
        })
        .unwrap();
    gone.len()
}

#[test]
pub fn ord_readers_answer_alike_from_files_and_tables() {
    let g = block(Hash256::ZERO, vec![tx(&[], &[(50, p2pkh(0))], 0)], 1);
    let blocks = chain(&g, 1420);
    let (f, classic) = (arcade(&g), arcade(&g));
    for x in [&f, &classic] {
        x.db.connect_blocks(x.p, &blocks).unwrap();
    }
    let c = f.p.chain_no;
    let want = answers(&classic, 1420);
    assert!(ord::count(&classic.db, c) > 1400, "{:?}", &want[..want.len().min(8)]);
    assert!(want.iter().any(|l| l.contains("burned")), "some inscriptions are burned");
    same(&answers(&f, 1420), &want, "before any files");

    // Tip 1420: heights up to 399 settle (an era of two ranges, two ranges more).
    let mut notes = Vec::new();
    assert!(f.db.convert_to_index_files(f.p, &opts(), &AtomicBool::new(false), &mut |s| notes.push(s)).unwrap());
    for k in Kind::ORD {
        assert_eq!(f.db.index_files_upto(c, k).unwrap(), Some(399), "{k:?} {notes:?}");
    }
    let info = f.db.index_files_info(c).unwrap();
    assert!(info.iter().filter(|i| Kind::ORD.contains(&i.0)).all(|i| i.2 == 2 && i.3 > 250), "{info:?}");
    same(&answers(&f, 1420), &want, "files there");
    let gone = remove_settled(&f, 399, 100);
    assert!(gone > 1200, "{gone} rows removed");
    same(&answers(&f, 1420), &want, "settled rows only in files");

    // A reorg near the tip, on both: the tables' business (the index reads no file).
    let alt: Vec<Block> = {
        let mut v = blocks[..1410].to_vec();
        let mut prev = blocks[1409].hash();
        for h in 1411..=1430u32 {
            let b = block(prev, vec![tx(&[], &[(77, p2pkh(3))], h + 9_000_000)], 50_000 + h);
            prev = b.hash();
            v.push(b);
        }
        v
    };
    for x in [&f, &classic] {
        for _ in 0..10 {
            x.db.disconnect_tip(c).unwrap();
        }
        x.db.connect_blocks(x.p, &alt[1410..]).unwrap();
    }
    same(&answers(&f, 1430), &answers(&classic, 1430), "after a reorg of the last ten blocks");
}
