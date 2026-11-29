//! Index init in the background (docs/INDEXINIT.md §2): a chain's ord index (with its riders:
//! names, tokens, maps) far behind the stored chain, as after an init install, is built in bulk
//! from the stored blocks (arcade_chaindb::ixbulk) instead of walked block by block. The chain
//! and the wallet work meanwhile: the build runs on its own thread, its writes are short
//! (crate::watchdog::budget) and it yields the drive (crate::drivepace, through the chain
//! store's pace hook) and the cores (CPU share) like the init build.
//!
//! ARCADE_INDEX_INIT=0 turns it off: the index is walked as before. A build that fails gives way
//! to the walk too (until the next start), which goes on from the block the build reached.
//!
//! With the Addresses index waiting to be built from the stored blocks as well, both take their
//! rows from one read of the blocks: the address build's (its join), which writes the ord
//! build's stream on the way. The ord build waits for that read; if the address build does not
//! start within TAP_GRACE, it reads the blocks itself.
//!
//! By drive (crate::diskprobe, as crate::initauto reads it): the address build matches inputs
//! to coins by the sorted join on a slow or unmeasured drive and whenever the ord build shares
//! its read; on a quick drive with nothing to share it looks each input up (measured about 5%
//! quicker there). ARCADE_ADDR_JOIN=0/1 fixes the choice.

use crate::node::Node;
use arcade_chain::params::ChainParams;
use arcade_chaindb::ixbulk::{Plan, Ran};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The index built in bulk (its riders are part of it).
pub const NAME: &str = "ord.v1";
/// How long the ord build waits for the address build to start its read before reading alone.
const TAP_GRACE: Duration = Duration::from_secs(180);

#[derive(Default)]
struct Svc {
    /// Progress text per chain while building or waiting.
    notes: BTreeMap<u16, String>,
    /// Stop flags of builds running now.
    stops: BTreeMap<u16, Arc<AtomicBool>>,
    /// Chains whose build failed: walked until the next start (and why).
    failed: BTreeMap<u16, String>,
    /// Chains whose build was asked for by hand (built even when near the tip).
    forced: BTreeSet<u16>,
    /// Chains waiting for the address build's read, and since when.
    tap_wait: BTreeMap<u16, Instant>,
    /// Chains that read the blocks themselves (the address build did not start in time).
    alone: BTreeSet<u16>,
}

fn svc() -> std::sync::MutexGuard<'static, Svc> {
    static S: OnceLock<Mutex<Svc>> = OnceLock::new();
    S.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// ARCADE_INDEX_INIT (default on; 0, off, no or false: every index is walked).
pub fn on() -> bool {
    on_of(std::env::var("ARCADE_INDEX_INIT").ok().as_deref())
}

/// ARCADE_IX_DIRECT (default on; 0, off, no or false: off): new builds of the Addresses index
/// and of the ord index write their settled rows straight into index files
/// (arcade_chaindb::ixdirect, docs/INDEXFILES.md "Written during the install") instead of the
/// big tables. Off: the tables, as before.
pub fn direct_on() -> bool {
    on_of(std::env::var("ARCADE_IX_DIRECT").ok().as_deref())
}

/// At start: tell the chain store whether builds write index files directly.
pub fn set_direct(node: &Node) {
    node.chain.set_index_files_direct(direct_on().then(arcade_chaindb::ixconv::Options::default));
}

fn on_of(v: Option<&str>) -> bool {
    !matches!(v.map(|s| s.trim().to_ascii_lowercase()).as_deref(), Some("0" | "off" | "no" | "false"))
}

/// The build's scratch folder: beside the chain's own folder, on the chain's drive
/// (`<chain>.indexinit`, as the init build's `<chain>.initsync`). Removed with the chain.
pub fn scratch(node: &Node, c: u16) -> std::path::PathBuf {
    let own = node.chain.own_dir(c);
    let name = own.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| format!("chain-{c}"));
    own.with_file_name(format!("{name}.indexinit"))
}

/// Whether a build of chain `c` is running (a stopped one ends after its current write).
pub fn building(c: u16) -> bool {
    svc().stops.contains_key(&c)
}

/// Stop a build of chain `c` (index or chain removed, chain moving).
pub fn stop(c: u16) {
    if let Some(s) = svc().stops.get(&c) {
        s.store(true, Ordering::Relaxed);
    }
}

fn mode_of(node: &Node, p: &ChainParams) -> Option<String> {
    if p.key == node.params.key {
        return Some(node.home_mode.clone());
    }
    node.extra.lock().unwrap().get(p.key).filter(|r| !r.paused.load(Ordering::Relaxed) && !r.stop.load(Ordering::Relaxed)).map(|r| r.mode.clone())
}

/// Whether bulk builds apply to this chain here at all: on, the chain runs with full blocks
/// (Shared storage keeps some blocks elsewhere: walked), its build has not failed.
fn applies(node: &Node, p: &ChainParams) -> bool {
    on()
        && !arcade_chaindb::db::STOPPING.load(Ordering::Relaxed)
        && mode_of(node, p).is_some_and(|m| m != "shared" && m != "light")
        && node.chain.indexers_for(p.chain_no).contains(&NAME)
        && !crate::chaindrive::moving(p.key)
        && !svc().failed.contains_key(&p.chain_no)
}

fn plan(node: &Node, p: &ChainParams) -> Option<Plan> {
    let c = p.chain_no;
    if !applies(node, p) {
        return None;
    }
    node.chain.set_index_init_dir(c, Some(scratch(node, c)));
    let (force, alone) = {
        let s = svc();
        (s.forced.contains(&c), s.alone.contains(&c))
    };
    node.chain.index_init_plan(p, NAME, force, alone).ok()
}

/// Whether the walk of index `name` on this chain stands back: a bulk build of it runs, or
/// will (the chain thread asks before each walk).
pub fn holds(node: &Node, p: &ChainParams, name: &str) -> bool {
    if name != NAME {
        return false;
    }
    if node.chain.index_init_active(p.chain_no, name) {
        return true;
    }
    matches!(plan(node, p), Some(Plan::Wait { .. } | Plan::Extract { .. } | Plan::Pass { .. }))
}

/// Whether the address build of this chain matches inputs to coins by the sorted join (see the
/// module notes), and why. ARCADE_ADDR_JOIN decides when set.
pub fn pick_join(node: &Node, p: &ChainParams) -> (bool, &'static str) {
    if let Ok(v) = std::env::var("ARCADE_ADDR_JOIN") {
        return (v != "0", "ARCADE_ADDR_JOIN");
    }
    let c = p.chain_no;
    // The ord build shares the join's read: one read of the stored blocks for both.
    if applies(node, p) {
        node.chain.set_index_init_dir(c, Some(scratch(node, c)));
        let force = svc().forced.contains(&c);
        if matches!(node.chain.index_init_plan(p, NAME, force, true), Ok(Plan::Extract { .. })) {
            return (true, "one read of the stored blocks for the addresses and the ord index");
        }
    }
    let dir = node.chain.own_dir(c);
    match crate::diskprobe::cached(&dir).as_ref().and_then(crate::initauto::slow) {
        Some(false) => (false, "a quick drive: each input's coin looked up"),
        Some(true) => (true, "a slow drive: sorted joins, the blocks read in order"),
        None => {
            crate::diskprobe::probe_soon(&dir);
            (true, "drive not measured yet: sorted joins")
        }
    }
}

/// `chains.index_init`: build an index of a chain in bulk now, however near the tip it is.
pub fn by_hand(node: &Node, p: &'static ChainParams, index: &str) -> Result<Value, String> {
    let c = p.chain_no;
    match index {
        "ord" | "names" | "maps" | "tokens" => {
            if !on() {
                return Err("bulk index builds are off (ARCADE_INDEX_INIT=0)".into());
            }
            if !node.chain.indexers_for(c).contains(&NAME) {
                return Err(format!("the ord index is not on {} (chain index add {} ord)", p.name, p.key));
            }
            if mode_of(node, p).is_none_or(|m| m == "shared" || m == "light") {
                return Err(format!("{} does not keep every block here (or is paused): its indexes are walked", p.name));
            }
            {
                let mut s = svc();
                s.failed.remove(&c);
                s.forced.insert(c);
            }
            node.chain.set_index_init_dir(c, Some(scratch(node, c)));
            let plan = node.chain.index_init_plan(p, NAME, true, false).map_err(|e| e.to_string())?;
            let what = match &plan {
                Plan::Walk(why) => format!("nothing to build in bulk: {why}"),
                Plan::Wait { why, .. } => format!("waiting: {why}"),
                Plan::Extract { from, to } => format!("reading stored blocks {from}..={to}, then the ord pass"),
                Plan::Pass { from, to } if from > to => "writing the index files of the ord build".to_string(),
                Plan::Pass { from, to } => format!("the ord pass over blocks {from}..={to}"),
            };
            Ok(json!({"chain": p.key, "index": "ord", "plan": what, "note": "chains.status shows the Index init rows"}))
        }
        "addresses" => Err("the Addresses index is already built in bulk from the stored blocks when it is added (chain index add <key> addresses); its rows show as Addresses · 1-6".into()),
        "txs" => Err("the transaction index is written by the init build (and by every block as it is stored); there is nothing to build apart".into()),
        _ => Err(format!("{index} is walked, not built in bulk (ord, with names, maps and tokens, is)")),
    }
}

/// One phase's status row. `state`: 0 waiting, 1 running, 2 done. A waiting phase is 0 % of its
/// real total (never 0 of 0, which reads as nothing left to do); a running one is under 100 %
/// until it is done.
fn row(name: &str, state: u8, at: u64, of: u64, running: &str, waiting: &str) -> Value {
    row_in(name, state, at, of, running, waiting, "blocks")
}

fn row_in(name: &str, state: u8, at: u64, of: u64, running: &str, waiting: &str, unit: &str) -> Value {
    let of = of.max(1);
    let (pct, at) = match state {
        2 => (100.0, of),
        1 => ((at.min(of) as f64 * 100.0 / of as f64).min(99.8), at.min(of)),
        _ => (0.0, 0),
    };
    let detail = match state {
        2 => "done".to_string(),
        1 => running.to_string(),
        _ => waiting.to_string(),
    };
    // A total of a block or two, not done: no at/of at all ("within two of the total" reads as done).
    if state != 2 && of <= 2 {
        return json!({"name": name, "detail": detail, "pct": pct, "overall_pct": pct, "at": null, "of": null, "unit": unit});
    }
    json!({"name": name, "detail": detail, "pct": pct, "overall_pct": pct, "at": at, "of": of, "unit": unit})
}

/// The status rows of index files being written during a build (arcade_chaindb::ixdirect): one
/// for the address build's files (H, P, T), one for the ord build's (I, N, R, L). Waiting: 0 % of
/// the heights the files will cover; running: rows merged of the rows sorted. A row goes when its
/// files are switched on.
pub fn direct_stages(node: &Node, p: &ChainParams) -> Vec<Value> {
    node.chain
        .index_direct_progress(p.chain_no)
        .into_iter()
        .map(|(what, pr)| {
            let (name, wait) = match what {
                "addresses" => ("Index files · addresses", "written when the address build has matched every spend to its coin"),
                _ => ("Index files · ord", "written when the ord pass reaches the settled height"),
            };
            row_in(name, pr.state, pr.at, pr.of, "sorted rows merged into the files of each range, then read back whole", wait, pr.unit)
        })
        .collect()
}

/// The status rows of a chain's bulk build: one per phase, each with at/of in blocks. A phase
/// that waits says so with its real `of` and 0 %, never as done.
pub fn stages(node: &Node, p: &ChainParams) -> Vec<Value> {
    let c = p.chain_no;
    let note = svc().notes.get(&c).cloned().unwrap_or_default();
    if let Some(pr) = node.chain.index_init_progress(c) {
        let x = if pr.extract.note.is_empty() { "the stored blocks read once, by several threads".to_string() } else { pr.extract.note.clone() };
        let o = if note.is_empty() { format!("the ord index's own code over only the transactions that matter · {}", pr.pass.note) } else { note.clone() };
        return vec![
            row("Index init · extract", pr.extract.state, pr.extract.at, pr.extract.of, &x, "waiting"),
            row("Index init · ord", pr.pass.state, pr.pass.at, pr.pass.of, &o, "waiting for the extract"),
        ];
    }
    // Planned, not started yet (the service looks every few seconds, or waits for the address build).
    match plan(node, p) {
        Some(Plan::Wait { why, from, to, .. }) => {
            let of = (to - from + 1) as u64;
            vec![row("Index init · extract", 0, 0, of, "", &format!("waiting: {why}")), row("Index init · ord", 0, 0, of, "", "waiting for the extract")]
        }
        Some(Plan::Extract { from, to }) => {
            let of = (to - from + 1) as u64;
            vec![row("Index init · extract", 0, 0, of, "", "about to start"), row("Index init · ord", 0, 0, of, "", "waiting for the extract")]
        }
        // Only the index files of a direct build are left to write (their own row says so).
        Some(Plan::Pass { from, to }) if from > to => Vec::new(),
        Some(Plan::Pass { from, to }) => {
            let of = (to - from + 1) as u64;
            vec![row("Index init · extract", 2, of, of, "", ""), row("Index init · ord", 0, 0, of, "", "about to go on")]
        }
        _ => Vec::new(),
    }
}

/// Background: build the ord index of chains far behind their stored blocks.
pub fn run(node: Arc<Node>) {
    loop {
        std::thread::sleep(Duration::from_secs(if cfg!(test) { 1 } else { 10 }));
        if arcade_chaindb::db::STOPPING.load(Ordering::Relaxed) {
            return;
        }
        let mut chains: Vec<&'static ChainParams> = vec![node.params];
        chains.extend(node.extra.lock().unwrap().values().filter(|r| !r.paused.load(Ordering::Relaxed)).map(|r| r.params));
        for p in chains {
            one(&node, p);
        }
    }
}

fn one(node: &Arc<Node>, p: &'static ChainParams) {
    let c = p.chain_no;
    // Far behind (an init install still running, a catch-up): the chain comes in first.
    if node.far_behind(p) || crate::coreboot::held(p.key) {
        return;
    }
    #[cfg(feature = "oldimport")]
    if crate::lxfetch::walk_waits(p.key, NAME) {
        return;
    }
    // The address build's join shares its read with this build: make sure it will be a join.
    if std::env::var("ARCADE_ADDR_JOIN").is_err() && pick_join(node, p).0 {
        node.chain.set_addr_join(true);
    }
    match plan(node, p) {
        None | Some(Plan::Walk(_)) => {
            let mut s = svc();
            s.notes.remove(&c);
            s.tap_wait.remove(&c);
            s.forced.remove(&c);
        }
        Some(Plan::Wait { why, tap, .. }) => {
            let mut s = svc();
            s.notes.insert(c, format!("waiting: {why}"));
            if tap && !crate::addrsvc::building(c) {
                let since = *s.tap_wait.entry(c).or_insert_with(Instant::now);
                if since.elapsed() >= TAP_GRACE {
                    s.alone.insert(c);
                }
            } else {
                s.tap_wait.remove(&c);
            }
        }
        Some(Plan::Extract { .. } | Plan::Pass { .. }) => build(node, p),
    }
}

fn build(node: &Arc<Node>, p: &'static ChainParams) {
    let c = p.chain_no;
    let stop = Arc::new(AtomicBool::new(false));
    let (force, alone) = {
        let mut s = svc();
        s.stops.insert(c, stop.clone());
        s.tap_wait.remove(&c);
        (s.forced.contains(&c), s.alone.contains(&c))
    };
    let _ = node.app.event("chains", &format!("{}: building the ord index in bulk from the stored blocks", p.name));
    let started = Instant::now();
    let r = node.chain.index_init_run(p, NAME, force, alone, crate::watchdog::budget(p.key), &stop, &mut |s| {
        // The chain was stopped, paused, moved or lost its index meanwhile: end after this write.
        if !applies(node, p) {
            stop.store(true, Ordering::Relaxed);
        }
        svc().notes.insert(c, s);
    });
    {
        let mut s = svc();
        s.stops.remove(&c);
        s.notes.remove(&c);
        if matches!(r, Ok(Ran::Done { .. })) {
            s.forced.remove(&c);
            s.alone.remove(&c);
        }
    }
    match r {
        Ok(Ran::Done { blocks }) => {
            let _ = node.app.event("chains", &format!("{}: ord index built in bulk: {blocks} blocks in {} min; the last blocks are walked", p.name, started.elapsed().as_secs() / 60));
        }
        Ok(_) => {}
        Err(e) => {
            svc().failed.insert(c, e.to_string());
            let _ = node.app.event("chains", &format!("{}: the bulk build of the ord index stopped: {e}; the index is walked from where it got to", p.name));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a test runner reads: a chain is done only when every stage is at 99.9 % or more, or
    /// within two of its total with a total above zero. A phase that waits or runs is neither.
    #[test]
    fn a_phase_row_is_never_done_before_it_is() {
        let done = |r: &Value| r["pct"].as_f64().unwrap() >= 99.9 || (r["of"].as_u64().unwrap_or(0) > 0 && r["at"].as_u64().unwrap_or(0) + 2 >= r["of"].as_u64().unwrap_or(0));
        let waiting = row("Index init · ord", 0, 0, 1_116_120, "", "waiting for the extract");
        assert_eq!((waiting["pct"].as_f64(), waiting["at"].as_u64(), waiting["of"].as_u64()), (Some(0.0), Some(0), Some(1_116_120)));
        assert!(!done(&waiting));
        // A total not known yet (or of a block or two): no at/of, 0 %.
        let unknown = row("Index init · extract", 0, 0, 0, "", "waiting");
        assert!(unknown["of"].is_null() && unknown["at"].is_null() && unknown["pct"] == 0.0 && !done(&unknown));
        let running = row("Index init · ord", 1, 500_000, 1_116_120, "running", "");
        assert!(!done(&running) && running["detail"] == "running");
        let nearly = row("Index init · ord", 1, 1_116_000, 1_116_120, "running", "");
        assert!(nearly["pct"].as_f64().unwrap() < 99.9 && !done(&nearly));
        // The direct write's rows follow the same rule, in their own unit.
        let w = row_in("Index files · ord", 0, 0, 1_300_000, "", "waiting", "blocks");
        assert!(!done(&w) && w["of"] == 1_300_000 && w["unit"] == "blocks");
        let w = row_in("Index files · ord", 1, 54_000_000, 54_993_245, "merging", "", "rows");
        assert!(!done(&w) && w["unit"] == "rows");
        let finished = row("Index init · extract", 2, 7, 1_116_120, "", "");
        assert!(done(&finished) && finished["at"] == finished["of"] && finished["pct"] == 100.0);
    }

    #[test]
    fn the_switch() {
        assert!(on_of(None) && on_of(Some("1")) && on_of(Some("yes")));
        assert!(!on_of(Some("0")) && !on_of(Some("off")) && !on_of(Some(" No ")) && !on_of(Some("false")));
    }
}
