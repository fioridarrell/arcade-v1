//! Ord index files written during the bulk build (docs/INDEXFILES.md "Written during the
//! install"; arcade_chaindb::ixdirect) against the same build into the tables followed by a
//! conversion: the same file bytes, the same answers from every reader, with the settled rows
//! of the four tables in the files only.

// The chain, the readers' answers and the helpers of the conversion's test (its test runs here too).
#[path = "ord_ixfiles.rs"]
mod base;

use arcade_chain::params::ChainParams;
use arcade_chain::{Block, Hash256};
use arcade_chaindb::ixbulk::Ran;
use arcade_chaindb::ixfile::Kind;
use arcade_chaindb::{ixord, ChainDb};
use arcade_ledger::ord;
use base::{answers, arcade, block, chain, opts, p2pkh, same, tx, Arcade};
use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

fn params_of(g: &Block) -> &'static ChainParams {
    arcade(g).p
}

/// The chain stored without the ord index, as an init install leaves it.
fn stored(p: &'static ChainParams, g: &Block, blocks: &[Block]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let db = ChainDb::open(dir.path().join("chain.mdbx")).unwrap();
    db.connect_blocks(p, std::slice::from_ref(g)).unwrap();
    db.connect_blocks(p, blocks).unwrap();
    dir
}

fn open(dir: tempfile::TempDir, p: &'static ChainParams, direct: bool) -> Arcade {
    let db = ChainDb::open(dir.path().join("chain.mdbx")).unwrap();
    db.add_indexer(p.chain_no, Arc::new(ord::OrdIndexer::new(ord::RIDERS))).unwrap();
    db.set_index_init_dir(p.chain_no, Some(dir.path().join("indexinit")));
    db.set_index_init_min(1);
    db.set_index_files_direct(direct.then(opts));
    Arcade { _dir: dir, db, p }
}

fn bulk(a: &Arcade) -> Ran {
    a.db.index_init_run(a.p, "ord.v1", false, false, Duration::from_secs(5), &AtomicBool::new(false), &mut |_| {}).unwrap()
}

fn walk_rest(a: &Arcade) {
    while a.db.backfill(a.p, "ord.v1", 500).unwrap() > 0 {}
}

fn ord_files(a: &Arcade) -> BTreeMap<String, Vec<u8>> {
    std::fs::read_dir(a.db.index_dir(a.p.chain_no))
        .map(|rd| {
            rd.flatten()
                .map(|e| (e.file_name().to_string_lossy().to_string(), e.path()))
                .filter(|(n, _)| n.ends_with(".ixf") && Kind::ORD.iter().any(|k| n.starts_with(k.tag() as char)))
                .map(|(n, p)| (n, std::fs::read(p).unwrap()))
                .collect()
        })
        .unwrap_or_default()
}

/// Rows of the four tables born at or below `upto`.
fn settled_rows(a: &Arcade, upto: u32) -> [usize; 4] {
    let (db, c) = (&a.db, a.p.chain_no);
    let h_of = |iid: &[u8]| a.db.ord_read(c, |o| o.insc(iid)).unwrap().and_then(|v| ixord::rec_info(&v)).unwrap().height;
    [
        db.scan_all(ixord::BLOCK).unwrap().iter().filter(|(k, _)| u32::from_be_bytes(k[2..6].try_into().unwrap()) <= upto).count(),
        db.scan_all(ixord::IDS).unwrap().iter().filter(|(k, _)| h_of(&k[2..]) <= upto).count(),
        db.scan_all(ixord::NUM).unwrap().iter().filter(|(_, v)| h_of(v) <= upto).count(),
        db.scan_all(ixord::INSC).unwrap().iter().filter(|(_, v)| ixord::rec_info(v).unwrap().height <= upto).count(),
    ]
}

fn same_files(got: &BTreeMap<String, Vec<u8>>, want: &BTreeMap<String, Vec<u8>>, what: &str) {
    assert_eq!(got.keys().collect::<Vec<_>>(), want.keys().collect::<Vec<_>>(), "{what}");
    assert_eq!(want.len(), 8, "an era and a range per ord kind: {:?}", want.keys());
    for (name, bytes) in want {
        assert!(got[name] == *bytes, "{what}: {name} differs from the converted file");
    }
}

#[test]
fn the_ord_build_writes_the_files_a_conversion_would() {
    let g = block(Hash256::ZERO, vec![tx(&[], &[(50, p2pkh(0))], 0)], 1);
    let blocks = chain(&g, 1420);
    let p = params_of(&g);
    let c = p.chain_no;

    // The oracle: the same bulk build into the tables, the last blocks walked, then converted.
    let conv = open(stored(p, &g, &blocks), p, false);
    assert!(matches!(bulk(&conv), Ran::Done { .. }));
    walk_rest(&conv);
    assert!(conv.db.convert_to_index_files(p, &opts(), &AtomicBool::new(false), &mut |_| {}).unwrap());
    assert_eq!(conv.db.index_files_upto(c, Kind::OrdRecs).unwrap(), Some(399));
    let want_files = ord_files(&conv);
    let want = answers(&conv, 1420);
    assert!(want.iter().any(|l| l.contains("burned")));

    // Direct: the pass's rows of the four tables never reach the store below the files.
    let d = open(stored(p, &g, &blocks), p, true);
    assert!(matches!(bulk(&d), Ran::Done { .. }));
    assert!(!d.db.ord_direct_pending(c, "ord.v1").unwrap());
    assert!(d.db.index_direct_progress(c).is_empty() && d.db.index_init_progress(c).is_none());
    assert!(!d.db.index_dir(c).join("direct-ord").exists(), "the run files are gone");
    for k in Kind::ORD {
        assert_eq!(d.db.index_files_upto(c, k).unwrap(), Some(399), "{k:?}");
    }
    same_files(&ord_files(&d), &want_files, "in one go");
    walk_rest(&d);
    let [lines, ids, nums, recs] = settled_rows(&d, 399);
    assert_eq!((lines, ids, nums), (0, 0, 0), "settled rows in the tables");
    // Only the records marked after their range ended are in the table too.
    let [_, cids, _, crecs] = settled_rows(&conv, 399);
    assert!(cids > 390 && crecs == cids && recs < 60, "{recs} of {crecs} settled records in the table");
    same(&answers(&d, 1420), &want, "files written by the build");
    assert_eq!(d.db.scan_all("core.v1.journal").unwrap(), conv.db.scan_all("core.v1.journal").unwrap(), "journals");
    for t in [ord::AT, ord::LOC, "tok.v1.bal", "names.v1.win"] {
        assert_eq!(d.db.scan_all(t).unwrap(), conv.db.scan_all(t).unwrap(), "{t}");
    }

    // The types table is built from the records wherever they are.
    for x in [&d, &conv] {
        arcade_ledger::ordtypes::build_tail(&x.db, c, 40, &|_| {}).unwrap();
    }
    assert_eq!(d.db.scan_all(arcade_ledger::ordtypes::TYPES).unwrap(), conv.db.scan_all(arcade_ledger::ordtypes::TYPES).unwrap());
    same(&answers(&d, 1420), &answers(&conv, 1420), "with the types table");

    // A block that burns an inscription only the files hold (born in block 100, never moved):
    // the index reads its record from the file and the marked record lands in the table.
    let old = blocks[99].txs[1].txid;
    let burn = block(blocks[1419].hash(), vec![tx(&[], &[(1000, p2pkh(1))], 77_000), tx(&[(old, 0, vec![0x52])], &[(0, vec![0x6a])], 77_001)], 90_000);
    let id = format!("{}i0", old.to_hex());
    for x in [&d, &conv] {
        assert!(!ord::inscription(&x.db, p, &id).unwrap().to_string().contains("burned"));
        x.db.connect_blocks(p, std::slice::from_ref(&burn)).unwrap();
        assert!(ord::inscription(&x.db, p, &id).unwrap().to_string().contains("\"burned\":1421"), "{:?}", ord::inscription(&x.db, p, &id));
    }
    same(&answers(&d, 1421), &answers(&conv, 1421), "an old inscription burned");
    // And a reorg takes it back, with ten more blocks.
    for x in [&d, &conv] {
        for _ in 0..11 {
            x.db.disconnect_tip(c).unwrap();
        }
        let mut prev = blocks[1409].hash();
        let mut alt = Vec::new();
        for h in 1411..=1430u32 {
            let b = block(prev, vec![tx(&[], &[(77, p2pkh(3))], h + 9_000_000)], 50_000 + h);
            prev = b.hash();
            alt.push(b);
        }
        x.db.connect_blocks(p, &alt).unwrap();
        assert!(!ord::inscription(&x.db, p, &id).unwrap().to_string().contains("burned"));
    }
    same(&answers(&d, 1430), &answers(&conv, 1430), "after a reorg");
    assert_eq!(d.db.scan_all("core.v1.journal").unwrap(), conv.db.scan_all("core.v1.journal").unwrap(), "journals after the reorg");

    // Cut short after every few stretches of blocks, each time a fresh start; then a crash
    // (what was in memory is lost) and no memory at all: the same files, the same answers.
    for (every, crash) in [(3u32, false), (40, false), (9, true)] {
        let mut dir = Some(stored(p, &g, &blocks));
        let mut rounds = 0;
        let a = loop {
            let a = open(dir.take().unwrap(), p, true);
            a.db.index_init_stop_after(if crash && rounds > 0 { 0 } else { every }, crash);
            if crash && rounds > 0 {
                a.db.set_index_init_mem_mb(0);
            }
            rounds += 1;
            match a.db.index_init_run(p, "ord.v1", false, false, Duration::ZERO, &AtomicBool::new(false), &mut |_| {}).unwrap() {
                Ran::Stopped => {
                    // Its rows wait in the run files: the readers have no files yet.
                    assert_eq!(a.db.index_files_upto(c, Kind::OrdIds).unwrap(), None);
                    let Arcade { _dir, db, .. } = a;
                    drop(db);
                    dir = Some(_dir);
                }
                Ran::Done { .. } => break a,
                other => panic!("{other:?}"),
            }
        };
        assert!(rounds > 1);
        same_files(&ord_files(&a), &want_files, &format!("stopped every {every} (crash: {crash})"));
        walk_rest(&a);
        same(&answers(&a, 1420), &want, &format!("stopped every {every} (crash: {crash})"));
    }

    // A pass cut short for good (bulk builds off afterwards): the walk first writes the files
    // of what the pass built, then goes on.
    let a = open(stored(p, &g, &blocks), p, true);
    a.db.index_init_stop_after(250, false);
    assert_eq!(a.db.index_init_run(p, "ord.v1", false, false, Duration::ZERO, &AtomicBool::new(false), &mut |_| {}).unwrap(), Ran::Stopped);
    assert!(a.db.ord_direct_pending(c, "ord.v1").unwrap());
    a.db.set_index_init_dir(c, None);
    walk_rest(&a);
    assert!(!a.db.ord_direct_pending(c, "ord.v1").unwrap());
    // Built to block 250 or so: the ranges 0..=99 and 100..=199 were whole below it (one era).
    assert_eq!(a.db.index_files_upto(c, Kind::OrdIds).unwrap(), Some(199));
    same(&answers(&a, 1420), &want, "the walk finished a pass cut short");

    // Direct files off: the tables, no files.
    let t = open(stored(p, &g, &blocks), p, false);
    assert!(matches!(bulk(&t), Ran::Done { .. }));
    assert!(ord_files(&t).is_empty() && t.db.index_files_upto(c, Kind::OrdIds).unwrap().is_none());
}

/// A memory budget of nothing (the key filters at their smallest, the runs cut after every block): the same files,
/// journals and answers as the normal budget.
#[test]
fn a_budget_of_nothing_writes_the_same_files() {
    let g = block(Hash256::ZERO, vec![tx(&[], &[(50, p2pkh(0))], 0)], 1);
    let blocks = chain(&g, 1420);
    let p = params_of(&g);
    let normal = open(stored(p, &g, &blocks), p, true);
    assert!(matches!(bulk(&normal), Ran::Done { .. }));
    let tiny = open(stored(p, &g, &blocks), p, true);
    tiny.db.set_index_init_mem_mb(0);
    assert!(matches!(bulk(&tiny), Ran::Done { .. }));
    eprintln!("store reads that found nothing: {} (normal budget), {} (a budget of nothing; settled rows are in the run files)", normal.db.index_init_store_misses(), tiny.db.index_init_store_misses());
    same_files(&ord_files(&tiny), &ord_files(&normal), "a budget of nothing");
    walk_rest(&normal);
    walk_rest(&tiny);
    assert_eq!(tiny.db.scan_all("core.v1.journal").unwrap(), normal.db.scan_all("core.v1.journal").unwrap(), "journals");
    for t in [ord::AT, ord::LOC, "tok.v1.bal", "names.v1.win"] {
        assert_eq!(tiny.db.scan_all(t).unwrap(), normal.db.scan_all(t).unwrap(), "{t}");
    }
    same(&answers(&tiny, 1420), &answers(&normal, 1420), "a budget of nothing");
}
