//! Init installs in the chain thread (`arcade chain add <key> --init`, docs/INITSYNC.md): headers
//! agreed by several sources (with the blocks of the headers stored so far fetched meanwhile),
//! then every block stored only (psync::run_store, any order), the two repeated until every
//! block the build needs is stored, then the bulk build (ChainDb::init_build). The normal sync
//! takes over at the end (and fetches the newest blocks, above the build's height). Until then
//! the chain is held: no balances (its tip is genesis: it counts as far behind, so it is
//! borrowed), not lent, not served over bk, no copies made.

use crate::chains::ChainRun;
use crate::node::Node;
use arcade_chaindb::initsync::Phase;
use arcade_chaindb::sync::{BlockSource, Syncer};
use serde_json::Value;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// META: chains asked to install with --init, until their install starts (queued meanwhile).
const REQUESTS: &[u8] = b"init_requests";
/// Blocks the build leaves to the normal sync, which connects them with undo records (a reorg
/// at the tip needs them; under this depth the init chain can't reorg, as after a copy).
pub const TAIL: u32 = 288;
/// P2P peers asked in a headers round (besides the arcades offering the chain over bk).
const HEADER_PEERS: usize = 8;

static LOCK: Mutex<()> = Mutex::new(());
/// Chains whose build failed on something no retry fixes (a rule broken): left until a restart.
static FAILED: Mutex<Vec<u16>> = Mutex::new(Vec::new());
/// Chains whose init phases are running in their chain thread (they write the chain's store
/// directly: chains.remove waits for them to leave before it deletes the chain).
static RUNNING: Mutex<Vec<u16>> = Mutex::new(Vec::new());

/// Whether chain `c`'s init phases are still running (chains.remove waits on this).
pub fn running(c: u16) -> bool {
    RUNNING.lock().unwrap().contains(&c)
}

struct Running(u16);

impl Running {
    fn enter(c: u16) -> Running {
        RUNNING.lock().unwrap().push(c);
        Running(c)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut v = RUNNING.lock().unwrap();
        if let Some(i) = v.iter().position(|x| *x == self.0) {
            v.swap_remove(i);
        }
    }
}

fn requests(node: &Node) -> Vec<String> {
    node.app.store.read(|r| r.get(arcade_app::META, REQUESTS)).ok().flatten().and_then(|v| serde_json::from_slice(&v).ok()).unwrap_or_default()
}

fn save(node: &Node, v: &[String]) {
    let _ = node.app.store.write(|w| w.put(arcade_app::META, REQUESTS, &serde_json::to_vec(v).unwrap()));
}

/// chains.add with init: remember it until the install starts (now, or at its turn in the queue).
pub fn request(node: &Node, key: &str, on: bool) {
    let _g = LOCK.lock().unwrap();
    let mut v = requests(node);
    v.retain(|k| k != key);
    if on {
        v.push(key.to_string());
    }
    save(node, &v);
}

/// At the install: was it asked for with init? (Forgotten either way.)
pub fn take_request(node: &Node, key: &str) -> bool {
    let _g = LOCK.lock().unwrap();
    let mut v = requests(node);
    let had = v.iter().any(|k| k == key);
    v.retain(|k| k != key);
    if had {
        save(node, &v);
    }
    had
}

/// Can a chain be installed with init in `mode`? Every block is kept and built from (mode full
/// or chain). Not on a proof-of-stake chain: its stake proofs are checked only when a block is
/// connected, and an init install never connects the blocks it builds. Only on a chain with a
/// minimum chain work: the sources that agree on the headers can be few and could be one party,
/// so the headers must also carry real work no one can make up.
pub fn check(p: &arcade_chain::params::ChainParams, mode: &str) -> Result<(), String> {
    if !matches!(mode, "full" | "chain") {
        return Err("an init install keeps every block: mode full or chain".into());
    }
    if matches!(p.pow, arcade_chain::pow::PowRule::PowThenStake { .. }) || p.value_rules.is_some_and(|v| v.stake_reward.is_some()) {
        return Err(format!("{} has proof-of-stake blocks: an init install can't check stake (install it without --init)", p.name));
    }
    // Litecoin's MWEB: the extension block after a block's transactions is stored and served
    // as part of the block, but nothing here checks it. Its header could be checked against
    // the HogEx commitment, but not its body: the body's roots are MMR roots over every MWEB
    // output and kernel ever made, which takes the whole MWEB state. So no init install, which
    // takes blocks from sources it hasn't checked over, until it is checked.
    if p.format.mweb {
        return Err(format!(
            "{} carries MWEB extension blocks, which this release can't check yet (their roots need the whole MWEB state): install it without --init",
            p.name
        ));
    }
    // The trust floor: a release checkpoint taken from two independent sources. Where none could
    // be checked (no chain data of our own, or no second source), the chain stays refused.
    if p.init_floor().is_none() {
        return Err(format!(
            "{} has no init checkpoint in this release (a block hash checked against two independent sources): install it without --init",
            p.name
        ));
    }
    Ok(())
}

/// Whether installs use init when chains.add doesn't say (ARCADE_INIT_DEFAULT, default on;
/// 0, off, no or false turn it off).
pub fn default_on() -> bool {
    default_on_of(std::env::var("ARCADE_INIT_DEFAULT").ok().as_deref())
}

fn default_on_of(v: Option<&str>) -> bool {
    !matches!(v.map(|s| s.trim().to_ascii_lowercase()).as_deref(), Some("0" | "off" | "no" | "false"))
}

/// The init choice for an install. `asked`: chains.add's init (None: not said, so the default);
/// `fresh`: the chain isn't installed here yet; `allowed`: `check` for the chain and mode;
/// `default`: ARCADE_INIT_DEFAULT; `auto`: the automatic choice (crate::initauto) for a fresh
/// install that doesn't say, given `allowed`, or None when it is off (ARCADE_INIT_AUTO=0: init
/// wherever the chain allows it). Ok: init or plain, with the reason when the default is plain
/// (`why_not`) and the automatic choice when it was made. Err: init was asked for and can't be.
pub fn choose(
    asked: Option<bool>,
    fresh: bool,
    allowed: Result<(), String>,
    default: bool,
    auto: impl FnOnce(&Result<(), String>) -> Option<crate::initauto::Decision>,
) -> Result<Choice, String> {
    let plain = |why: Option<String>| Ok(Choice { init: false, why_not: why, auto: None });
    match asked {
        Some(true) => {
            allowed?;
            if !fresh {
                return Err("installed already; an init install starts from nothing".into());
            }
            Ok(Choice { init: true, why_not: None, auto: None })
        }
        Some(false) => plain(None),
        None if !fresh => plain(None),
        None if !default => plain(Some("init installs are off by default here (ARCADE_INIT_DEFAULT)".into())),
        None => match auto(&allowed) {
            Some(d) => Ok(Choice { init: d.init, why_not: (!d.init).then(|| d.why.clone()), auto: Some(d) }),
            None => match allowed {
                Ok(()) => Ok(Choice { init: true, why_not: None, auto: None }),
                Err(why) => plain(Some(why)),
            },
        },
    }
}

/// `choose`'s answer.
#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    pub init: bool,
    /// Why the default is plain here, when it is.
    pub why_not: Option<String>,
    /// The automatic choice, when it was made (a fresh install that didn't say, auto on).
    pub auto: Option<crate::initauto::Decision>,
}

/// The init phases, until done (true) or the chain stops (false). Pausing waits here.
pub fn run(node: &Arc<Node>, run: &ChainRun, syncer: &Syncer) -> bool {
    let _running = Running::enter(run.params.chain_no);
    run_with(&node.chain, run.params, &mut NodeEnv { node, run, syncer })
}

/// What the phase loop needs from the world: the arcade (P2P peers, the mesh, psync, the chain's
/// status line and journal) or, in the tests, a few made-up sources.
pub(crate) trait Env {
    fn stopped(&self) -> bool;
    fn paused(&self) -> bool {
        false
    }
    /// The chain's status line.
    fn status(&self, s: String);
    /// A line in the journal (events).
    fn event(&self, s: String);
    /// Wait up to `secs` (waking for a stop).
    fn rest(&self, secs: u64);
    /// ARCADE_INIT_UPTO (testing only): store blocks up to this height, then hold; no build.
    /// An error: the value doesn't parse (the install stops, never runs uncapped).
    fn upto(&self) -> Result<Option<u32>, String>;
    /// Room on the chain's drive for the next batches (an error: hold, and why).
    fn room(&self) -> Result<(), String> {
        Ok(())
    }
    /// One headers round over the sources reachable now, with blocks stored meanwhile as
    /// `early` says ([`with_early_blocks`]; None: headers only).
    fn headers_round(&mut self, round: u32, early: Option<Early>) -> (Result<arcade_chaindb::initsync::Agreement, String>, EarlyDone);
    /// Store `missing` (store only, any order) from every source.
    fn store(&mut self, round: u32, missing: &[arcade_chain::Hash256]) -> crate::psync::Round;
    /// The build; Ok(None): not started (waiting, e.g. for scratch space).
    fn build(&mut self) -> arcade_store::Result<Option<arcade_chaindb::initsync::Built>>;
    /// Blocks the build leaves to the normal sync (the build's `tail`).
    fn tail(&self) -> u32 {
        TAIL
    }
}

/// Blocks stored while a headers round runs: heights from `from` up to `upto` (ARCADE_INIT_UPTO)
/// at most, along the best header chain as it is at the time.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Early {
    pub from: u32,
    pub upto: Option<u32>,
}

/// What the blocks stored during a headers round came to.
#[derive(Debug, Default)]
pub(crate) struct EarlyDone {
    /// Store rounds run, blocks stored and their bytes.
    pub rounds: u32,
    pub stored: u64,
    pub bytes: u64,
    /// Why the last store round ended early (no source, the drive too full).
    pub error: Option<String>,
}

/// Blocks start this far under the best header the headers round has reached (a branch at the
/// top of what one source sent is the likeliest to be left again).
pub(crate) const EARLY_MARGIN: u32 = if cfg!(test) { 10 } else { 2_000 };
/// A store round during the headers starts once this many blocks are ready to fetch (each round
/// dials its sources afresh: not worth it for a few).
pub(crate) const EARLY_MIN: u32 = if cfg!(test) { 50 } else { 20_000 };
/// At most this many blocks per store round, so a store round running when the headers round ends
/// is not a long one (the blocks phase takes over from there).
const EARLY_MAX: u32 = if cfg!(test) { 1_000 } else { 250_000 };

/// Run `headers` (a headers round) on this thread while another stores, with `store`, the blocks
/// of the headers stored so far (docs/INITSYNC.md, "Blocks during the headers"). Store only,
/// as in the blocks phase: each block must be the one its header commits to; nothing is built
/// from them until a headers round has agreement, work and the checkpoint (the build is gated
/// on that as before). Blocks of headers that are later left (a branch one source sent, then
/// overtaken) are dropped when the chain's block of that height comes (init_slot), or never
/// used. When the headers round ends, the store round running finishes; no new one starts (the
/// blocks phase fetches the rest).
pub(crate) fn with_early_blocks<A>(
    db: &arcade_chaindb::ChainDb,
    p: &arcade_chain::params::ChainParams,
    early: Option<Early>,
    stop: &std::sync::atomic::AtomicBool,
    headers: impl FnOnce() -> A,
    store: &(dyn Fn(&[arcade_chain::Hash256]) -> crate::psync::Round + Sync),
) -> (A, EarlyDone) {
    let Some(early) = early else { return (headers(), EarlyDone::default()) };
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|sc| {
        let h = sc.spawn(|| early_loop(db, p.chain_no, early, stop, &done, store));
        let a = headers();
        done.store(true, Ordering::Relaxed);
        (a, h.join().unwrap_or_default())
    })
}

fn early_loop(
    db: &arcade_chaindb::ChainDb,
    c: u16,
    early: Early,
    stop: &std::sync::atomic::AtomicBool,
    done: &std::sync::atomic::AtomicBool,
    store: &(dyn Fn(&[arcade_chain::Hash256]) -> crate::psync::Round + Sync),
) -> EarlyDone {
    let mut out = EarlyDone::default();
    let mut from = early.from.max(1);
    let nap = Duration::from_millis(if cfg!(test) { 5 } else { 1000 });
    while !stop.load(Ordering::Relaxed) && !done.load(Ordering::Relaxed) {
        // Genesis first (the headers round connects it): block numbers are counted from it.
        let tip = db.tip(c).ok().flatten();
        let best = db.best_header(c).ok().flatten().and_then(|h| db.header(c, &h).ok().flatten()).map(|r| r.height).unwrap_or(0);
        let top = best.saturating_sub(EARLY_MARGIN).min(early.upto.unwrap_or(u32::MAX));
        if tip.is_none() || top < from || top - from + 1 < EARLY_MIN.min(early.upto.map_or(u32::MAX, |u| u.saturating_sub(from) + 1)) {
            std::thread::sleep(nap);
            continue;
        }
        // One walk down from the best header to `from` (after a restart with millions of headers
        // stored, once, not once a store round), then store rounds of EARLY_MAX at most.
        let hashes = match db.init_missing_range(c, from, top) {
            Ok(h) => h,
            Err(e) => {
                out.error = Some(e.to_string());
                break;
            }
        };
        for (i, chunk) in hashes.chunks(EARLY_MAX as usize).enumerate() {
            if i > 0 && (stop.load(Ordering::Relaxed) || done.load(Ordering::Relaxed)) {
                return out;
            }
            let r = store(chunk);
            out.rounds += 1;
            out.stored += r.stored;
            out.bytes += r.bytes;
            if let Some(e) = r.error {
                // No source for them, or the drive too full: the blocks phase sees to it.
                out.error = Some(e);
                return out;
            }
        }
        from = top + 1;
    }
    out
}

/// [`run`] over any [`Env`]: the phase loop itself (STATE "init" says where it is).
pub(crate) fn run_with(db: &arcade_chaindb::ChainDb, p: &'static arcade_chain::params::ChainParams, env: &mut dyn Env) -> bool {
    let c = p.chain_no;
    let upto = match env.upto() {
        Ok(u) => u,
        Err(e) => {
            env.event(format!("{}: init stopped: {e}", p.name));
            loop {
                env.status(format!("init · stopped: {e}"));
                if env.stopped() {
                    return false;
                }
                env.rest(30);
            }
        }
    };
    if let Some(u) = upto {
        env.event(format!("{}: init: storing up to {u} (ARCADE_INIT_UPTO, testing only: no build)", p.name));
        env.status(format!("init: storing up to {u} (ARCADE_INIT_UPTO, testing only)"));
    }
    loop {
        if env.stopped() {
            return false;
        }
        if env.paused() || FAILED.lock().unwrap().contains(&c) {
            env.rest(2);
            continue;
        }
        let phase = db.init_phase(c);
        // A smoke test's stopping height reached: every block up to it stored; nothing built.
        if let (Some(u), Ok(Some(Phase::Headers | Phase::Blocks))) = (upto, &phase) {
            if db.init_round(c) >= 1 && db.init_missing_upto(c, Some(u)).is_ok_and(|m| m.is_empty()) {
                env.status(format!("init · stopped at block {u} (ARCADE_INIT_UPTO, testing only): every block up to it stored; no build. Timing: {}",
                    db.init_timing(c).last().cloned().unwrap_or_default()));
                env.rest(60);
                continue;
            }
        }
        match phase {
            Ok(Some(Phase::Headers)) => headers_step(db, p, env, upto),
            Ok(Some(Phase::Blocks)) => blocks_step(db, p, env, upto),
            Ok(Some(Phase::Build)) => build_step(db, p, env),
            Ok(Some(Phase::Done)) | Ok(None) => return true,
            Err(e) => {
                env.status(format!("init: {e}"));
                env.rest(10);
            }
        }
    }
}

/// A timing line: kept with the chain (STATE, shown in its status) and in the journal.
fn timing(db: &arcade_chaindb::ChainDb, p: &arcade_chain::params::ChainParams, env: &dyn Env, line: String) {
    let _ = db.init_add_timing(p.chain_no, &line);
    env.event(format!("{}: init timing: {line}", p.name));
}

fn headers_step(db: &arcade_chaindb::ChainDb, p: &'static arcade_chain::params::ChainParams, env: &mut dyn Env, upto: Option<u32>) {
    use arcade_chaindb::initsync::{per_s, took, INIT_ROUND};
    let c = p.chain_no;
    let round = db.init_round(c) + 1;
    let t0 = std::time::Instant::now();
    // Blocks stored while the headers come in: in the first round from height 1 (every block
    // is wanted), later only those above where this round starts (the blocks phase already saw
    // to the ones under it). Only a round that brings many new headers starts any (EARLY_MIN).
    let from = if round == 1 {
        1
    } else {
        db.best_header(c).ok().flatten().and_then(|h| db.header(c, &h).ok().flatten()).map_or(1, |r| r.height.saturating_sub(EARLY_MARGIN) + 1)
    };
    let (res, early) = env.headers_round(round, Some(Early { from, upto }));
    if early.rounds > 0 {
        timing(db, p, env, format!("blocks during headers round {round}: {} blocks, {:.1} MB stored in {} store rounds while the headers came in{}", early.stored, early.bytes as f64 / 1e6,
            early.rounds, early.error.as_ref().map(|e| format!(" (the last ended: {e})")).unwrap_or_default()));
    }
    match res {
        Ok(a) if a.done() => {
            let lack = db.init_lacking(c);
            let missing = lack.as_ref().map(|l| l.upto(upto).len()).unwrap_or(1);
            let _ = db.set_state_text(c, INIT_ROUND, Some(&round.to_string()));
            timing(db, p, env, format!("headers round {round}: {} new headers to {} in {} · {} headers/s", a.new_headers, a.height, took(t0.elapsed()), per_s(a.new_headers as u64, t0.elapsed())));
            if upto.is_some() {
                if missing == 0 {
                    // ARCADE_INIT_UPTO: held at the top of the loop, never built.
                    return;
                }
                env.event(format!("{}: init headers round {round}: {} → blocks ({missing} blocks to fetch up to {})", p.name, a.text(), upto.unwrap_or(0)));
                let _ = db.set_init_phase(c, Phase::Blocks);
                return;
            }
            // Build as soon as every block it builds from is stored: the blocks above (new ones
            // that came while the last round ran) are the normal sync's, after the build. No
            // more rounds chasing the newest blocks (on Dogecoin each round found the 1 to 5
            // that came during the one before, 30 rounds in a row).
            let ready = lack.as_ref().is_ok_and(|l| l.ready(env.tail()));
            let next = if ready { Phase::Build } else { Phase::Blocks };
            let left = if ready && missing > 0 {
                format!(" (the newest {missing} blocks are left to the normal sync after the build)")
            } else if missing > 0 {
                format!(" ({missing} blocks to fetch)")
            } else {
                String::new()
            };
            env.event(format!("{}: init headers round {round}: {} → {}{left}", p.name, a.text(), next.as_str()));
            let _ = db.set_init_phase(c, next);
        }
        Ok(a) => {
            env.status(format!("init · headers (round {round}): waiting for agreement: {}", a.text()));
            env.rest(30);
        }
        Err(e) => {
            env.status(format!("init · headers (round {round}): {e}"));
            env.rest(10);
        }
    }
}

fn blocks_step(db: &arcade_chaindb::ChainDb, p: &'static arcade_chain::params::ChainParams, env: &mut dyn Env, upto: Option<u32>) {
    use arcade_chaindb::initsync::{per_s, took};
    let c = p.chain_no;
    let round = db.init_round(c).max(1);
    let missing = match db.init_lacking(c) {
        Ok(l) => {
            note_counts(c, &l);
            l.upto(upto)
        }
        Err(e) => {
            env.status(format!("init · blocks: {e}"));
            env.rest(10);
            return;
        }
    };
    if missing.is_empty() {
        let _ = db.set_init_phase(c, Phase::Headers);
        return;
    }
    // Room on the chain's drive first: held (and said so) below the floor.
    if let Err(e) = env.room() {
        env.status(e);
        env.rest(60);
        return;
    }
    let t0 = std::time::Instant::now();
    let r = env.store(round, &missing);
    let d = t0.elapsed();
    if r.stored > 0 {
        timing(db, p, env, format!("blocks round {round}: {} blocks, {:.1} MB stored in {} · {} blocks/s · {:.1} MB/s", r.stored, r.bytes as f64 / 1e6, took(d), per_s(r.stored, d),
            r.bytes as f64 / 1e6 / d.as_secs_f64().max(0.001)));
    }
    let lack = db.init_lacking(c);
    if let Ok(l) = &lack {
        note_counts(c, l);
    }
    let left = lack.as_ref().map(|l| l.upto(upto).len()).unwrap_or(missing.len());
    // Every block the build needs is stored (only the newest few are missing): a headers round
    // next, which goes on to the build (no round fetching those few again and again).
    let ready = upto.is_none() && lack.as_ref().is_ok_and(|l| l.ready(env.tail()));
    match r.error {
        None if left == 0 || ready => {
            env.event(format!("{}: init blocks round {round}: {} blocks stored; headers again", p.name, r.stored));
            let _ = db.set_init_phase(c, Phase::Headers);
        }
        None => env.rest(2),
        Some(e) => {
            env.event(format!("{}: init blocks round {round} stopped with {left} blocks left: {e}", p.name));
            env.status(format!("init · blocks (round {round}): {left} left · {e}; retrying"));
            env.rest(10);
        }
    }
}

fn build_step(db: &arcade_chaindb::ChainDb, p: &'static arcade_chain::params::ChainParams, env: &mut dyn Env) {
    use arcade_chaindb::initsync::took;
    let c = p.chain_no;
    // A block the build needs isn't stored (refused and dropped, or a restart before the
    // headers round's decision): back to blocks. Missing blocks above the build's height are
    // the normal sync's.
    match db.init_lacking(c) {
        Ok(l) if !l.ready(env.tail()) && db.init_built(c).is_empty() => {
            let _ = db.set_init_phase(c, Phase::Blocks);
            return;
        }
        Err(e) => {
            env.status(format!("init · build: {e}"));
            env.rest(10);
            return;
        }
        _ => {}
    }
    let t0 = std::time::Instant::now();
    match env.build() {
        Ok(None) => {}
        Ok(Some(b)) => {
            for line in &b.timing {
                env.event(format!("{}: init timing: {line}", p.name));
            }
            if b.refetch > 0 {
                env.event(format!("{}: init build: the rules refused {} blocks; dropped and fetched again (a source may have sent damaged copies)", p.name, b.refetch));
            } else {
                let line = format!("build: to block {} in {}: {} coins{}, {} transactions indexed, {} blocks' rules checked", b.height, took(t0.elapsed()), b.coins,
                    if b.on_disk { " (derived on disk)" } else { "" }, b.txs, b.rules_checked);
                timing(db, p, env, line.clone());
                env.event(format!("{}: init install built ({line}); the normal sync carries on", p.name));
            }
        }
        Err(e) if env.stopped() => env.status(format!("init · build stopped ({e}); it carries on at the next start")),
        // The chain breaks the rules (even fetched again) or spends coins it never made: no retry fixes that.
        Err(e @ arcade_store::StoreError::InvalidBlock { .. }) => {
            env.event(format!("{}: init build failed: {e}", p.name));
            let _ = db.set_state_text(c, arcade_chaindb::initsync::INIT_NOTE, Some(&format!("build failed: {e}")));
            env.status(format!("init · build failed: {e} (left as it is until the arcade restarts)"));
            FAILED.lock().unwrap().push(c);
        }
        // Anything else (the disk, a read) may pass on a later try.
        Err(e) => {
            env.event(format!("{}: init build stopped: {e}; trying again in 10 minutes", p.name));
            let _ = db.set_state_text(c, arcade_chaindb::initsync::INIT_NOTE, Some(&format!("build stopped: {e}; trying again")));
            env.status(format!("init · build stopped: {e}; trying again in 10 minutes"));
            env.rest(600);
        }
    }
}

/// ARCADE_INIT_UPTO's value: unset = no cap; anything but a block height over 0 is an error.
fn parse_upto(v: Option<&str>) -> Result<Option<u32>, String> {
    match v {
        None => Ok(None),
        Some(s) => match s.trim().parse::<u32>() {
            Ok(h) if h > 0 => Ok(Some(h)),
            _ => Err(format!("ARCADE_INIT_UPTO={s:?} is not a block height (a whole number over 0): the init install stops here; unset it or give a height")),
        },
    }
}

/// Free space kept on the chain's drive while blocks are stored (ARCADE_INIT_FREE_GB, default 50).
const FREE_GB: u64 = 50;
/// Room the next batches take on top: 24 P2P peers and the arcades, 250 blocks a job, ~2 MB a block.
const NEXT_BATCHES: u64 = 12 << 30;

fn parse_free_gb(v: Option<&str>) -> Result<u64, String> {
    match v {
        None => Ok(FREE_GB << 30),
        Some(s) => s.trim().parse::<u64>().map(|g| g << 30).map_err(|_| format!("init · blocks held: ARCADE_INIT_FREE_GB={s:?} is not a number of GB")),
    }
}

/// Whether the chain's drive (`free` bytes) still has the floor plus the next batches' room.
fn room_left(free: Option<u64>, floor: u64, dir: &std::path::Path) -> Result<(), String> {
    match free {
        Some(f) if f < floor + NEXT_BATCHES => Err(format!(
            "init · blocks held: {} GB free on the chain's drive ({}), under the floor of {} GB plus {} GB for the next batches (ARCADE_INIT_FREE_GB); free some space, it carries on by itself",
            f >> 30, dir.display(), floor >> 30, NEXT_BATCHES >> 30)),
        _ => Ok(()),
    }
}

/// The arcade's side of [`Env`].
struct NodeEnv<'a, 'b> {
    node: &'a Arc<Node>,
    run: &'a ChainRun,
    syncer: &'a Syncer<'b>,
}

impl Env for NodeEnv<'_, '_> {
    fn stopped(&self) -> bool {
        self.run.stop.load(Ordering::Relaxed)
    }
    fn paused(&self) -> bool {
        self.run.paused.load(Ordering::Relaxed)
    }
    fn status(&self, s: String) {
        set(self.run, s);
    }
    fn event(&self, s: String) {
        let _ = self.node.app.event("chains", &s);
    }
    fn rest(&self, secs: u64) {
        rest(self.run, secs);
    }
    fn upto(&self) -> Result<Option<u32>, String> {
        parse_upto(std::env::var("ARCADE_INIT_UPTO").ok().as_deref())
    }
    fn room(&self) -> Result<(), String> {
        node_room(self.node, self.run)
    }
    fn headers_round(&mut self, round: u32, early: Option<Early>) -> (Result<arcade_chaindb::initsync::Agreement, String>, EarlyDone) {
        let (node, run, syncer) = (self.node, self.run, self.syncer);
        let p = run.params;
        // The blocks of the headers stored so far, from the sources a blocks round uses (their
        // own connections, beside the headers round's).
        let store = |hashes: &[arcade_chain::Hash256]| {
            let min_h = hashes.last().and_then(|h| node.chain.header(p.chain_no, h).ok().flatten()).map_or(0, |r| r.height);
            let progress = |s: String| set(run, format!("init · headers (round {round}) · blocks stored meanwhile: {s}"));
            crate::psync::run_store(node, p, hashes, min_h, &progress, &|| node_room(node, run), &run.stop)
        };
        with_early_blocks(&node.chain, p, early, &run.stop, || headers_round(node, run, syncer, round), &store)
    }
    fn store(&mut self, round: u32, missing: &[arcade_chain::Hash256]) -> crate::psync::Round {
        let (node, run, p) = (self.node, self.run, self.run.params);
        let best = node.chain.best_header(p.chain_no).ok().flatten().and_then(|h| node.chain.header(p.chain_no, &h).ok().flatten()).map(|r| r.height).unwrap_or(0);
        // Sources near our best header (one far behind can't serve the newest blocks); with
        // ARCADE_INIT_UPTO, near that height.
        let min_h = self.upto().ok().flatten().unwrap_or(best).min(best).saturating_sub(10);
        let progress = |s: String| {
            *run.source.lock().unwrap() = format!("init, store only: {}", s.split(" · ").skip(2).collect::<Vec<_>>().join(" · "));
            set(run, format!("init · blocks (round {round}): {s}"));
        };
        crate::psync::run_store(node, p, missing, min_h, &progress, &|| self.room(), &run.stop)
    }
    fn build(&mut self) -> arcade_store::Result<Option<arcade_chaindb::initsync::Built>> {
        build_here(self.node, self.run)
    }
}

/// Room on the chain's drive for the next batches (ARCADE_INIT_FREE_GB).
fn node_room(node: &Node, run: &ChainRun) -> Result<(), String> {
    let dir = node.chain.own_dir(run.params.chain_no);
    let floor = parse_free_gb(std::env::var("ARCADE_INIT_FREE_GB").ok().as_deref())?;
    room_left(crate::chaindrive::free_bytes(&dir).map(|f| f.0), floor, &dir)
}

fn set(run: &ChainRun, s: String) {
    *run.state.lock().unwrap() = s;
}

/// Sleep up to `secs`, waking for a stop.
fn rest(run: &ChainRun, secs: u64) {
    for _ in 0..secs * 5 {
        if run.stop.load(Ordering::Relaxed) {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The independence key of a source: its network group (/16 for IPv4, /32 for IPv6), the same
/// for a P2P peer and an arcade, so a handful of addresses in one range, or one host offering
/// the chain both over P2P and as an arcade (under any number of arcade ids), count once.
pub fn group(addr: &std::net::SocketAddr) -> String {
    match addr.ip() {
        std::net::IpAddr::V4(a) => {
            let o = a.octets();
            format!("net {}.{}.0.0/16", o[0], o[1])
        }
        std::net::IpAddr::V6(a) => match a.to_ipv4_mapped() {
            Some(v4) => group(&std::net::SocketAddr::new(v4.into(), addr.port())),
            None => {
                let s = a.segments();
                format!("net {:x}:{:x}::/32", s[0], s[1])
            }
        },
    }
}

/// [`group`] of an arcade's dial address ("host:port", or a ws(s):// URL): its host resolved.
/// One that doesn't resolve is keyed by its name.
pub fn addr_group(addr: &str) -> String {
    let rest = addr.split_once("://").map(|x| x.1).unwrap_or(addr);
    let hostport = rest.split('/').next().unwrap_or(rest);
    if let Ok(sa) = hostport.parse::<std::net::SocketAddr>() {
        return group(&sa);
    }
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() => (h.trim_matches(|c| c == '[' || c == ']'), p.parse::<u16>().unwrap_or(443)),
        _ => (hostport, 443),
    };
    use std::net::ToSocketAddrs;
    match (host, port).to_socket_addrs().ok().and_then(|mut a| a.next()) {
        Some(sa) => group(&sa),
        None => format!("host {}", host.to_ascii_lowercase()),
    }
}

/// Up to `want` P2P peers, one per network group, dialed several at a time.
fn dial_peers(node: &Node, p: &'static arcade_chain::params::ChainParams, want: usize) -> Vec<arcade_chain::p2p::Peer> {
    let cands: Vec<String> = node.coin_candidates(p).into_iter().take(want * 4).collect();
    let (tx, rx) = std::sync::mpsc::channel();
    for a in cands {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(arcade_chain::p2p::Peer::connect(p, &a, Duration::from_secs(8)).ok());
        });
    }
    drop(tx);
    let mut out: Vec<arcade_chain::p2p::Peer> = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(12);
    while out.len() < want {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        match rx.recv_timeout(left) {
            Ok(Some(peer)) => {
                if !out.iter().any(|x| group(&x.addr) == group(&peer.addr)) {
                    node.note_coin_peer(p.net, &peer.addr.to_string());
                    out.push(peer);
                }
            }
            Ok(None) => {}
            Err(_) => break,
        }
    }
    out
}

/// One headers round from the P2P peers and arcades reachable now (headers_step decides).
fn headers_round(node: &Arc<Node>, run: &ChainRun, syncer: &Syncer, round: u32) -> Result<arcade_chaindb::initsync::Agreement, String> {
    let p = run.params;
    let c = p.chain_no;
    set(run, format!("init · headers (round {round}): dialing sources"));
    let mut peers = dial_peers(node, p, HEADER_PEERS);
    for pr in &peers {
        run.peer_tip.fetch_max(pr.version.start_height.max(0) as u32, Ordering::Relaxed);
    }
    if let Some(first) = peers.first_mut() {
        syncer.ensure_genesis(first).map_err(|e| format!("genesis: {e}"))?;
    }
    // Arcades offering the chain over bk answer headers from their own checked chain. (Those
    // answering through a Core node send headers only with their blocks: no use here.)
    let mut mesh: Vec<(String, crate::meshsource::MeshSource)> = node
        .offers_for(p.key)
        .into_iter()
        .filter(|o| o.2 == "bk")
        .take(HEADER_PEERS)
        .filter_map(|(_, addr, _, _)| crate::meshsource::MeshSource::dial_chain(node, &addr, p).ok().map(|s| (addr_group(&addr), s)))
        .collect();
    if peers.is_empty() && mesh.is_empty() {
        return Err(format!("no {} peer or arcade reachable; retrying", p.name));
    }
    if node.chain.tip(c).ok().flatten().is_none() {
        if let Some((_, m)) = mesh.first_mut() {
            syncer.ensure_genesis(m).map_err(|e| format!("genesis: {e}"))?;
        }
    }
    *run.source.lock().unwrap() = format!("init: headers from {} P2P peers and {} arcades", peers.len(), mesh.len());
    set(run, format!("init · headers (round {round}): from {} sources, then asking each for its tip", peers.len() + mesh.len()));
    let mut v: Vec<(String, &mut dyn BlockSource)> = Vec::new();
    for pr in peers.iter_mut() {
        v.push((group(&pr.addr), pr as &mut dyn BlockSource));
    }
    for (k, m) in mesh.iter_mut() {
        v.push((k.clone(), m as &mut dyn BlockSource));
    }
    node.chain.init_headers_round(syncer, &mut v, &run.stop).map_err(|e| e.to_string())
}

/// Bytes the coin derivation may hold in memory before it goes on on disk (ARCADE_INIT_COINS_MB,
/// default 4096). Bitcoin's coin set needs about 20 GB to stay in memory; on disk it needs
/// about 60 bytes per output and input of the whole history in the scratch folder instead.
pub(crate) fn coins_budget() -> usize {
    coins_budget_of(std::env::var("ARCADE_INIT_COINS_MB").ok().as_deref(), mem_total())
}

/// The coin budget for ARCADE_INIT_COINS_MB=`v` on a machine with `mem` bytes of memory (None:
/// not known): at most three quarters of the memory and never past COINS_MB_MAX, in bytes
/// without wrapping (a huge value used to wrap around in the shift, to a tiny or random budget).
fn coins_budget_of(v: Option<&str>, mem: Option<u64>) -> usize {
    let mb = v.and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(4096).min(COINS_MB_MAX);
    let mut bytes = mb.saturating_mul(1 << 20);
    if let Some(m) = mem {
        bytes = bytes.min(m / 4 * 3);
    }
    usize::try_from(bytes).unwrap_or(usize::MAX)
}

/// The most ARCADE_INIT_COINS_MB is taken as: 1 TB.
pub(crate) const COINS_MB_MAX: u64 = 1 << 20;

/// The machine's memory in bytes (/proc/meminfo MemTotal; None elsewhere).
pub(crate) fn mem_total() -> Option<u64> {
    let s = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kb: u64 = s.lines().find(|l| l.starts_with("MemTotal:"))?.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb.saturating_mul(1024))
}

/// The build's scratch folder: beside the chain's own folder, on the drive the chain was put on
/// (Bitcoin's coin set derived on disk takes ~350 GB there). Removed with the chain.
pub fn scratch(node: &Node, c: u16) -> std::path::PathBuf {
    let own = node.chain.own_dir(c);
    let name = own.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| format!("chain-{c}"));
    own.with_file_name(format!("{name}.initsync"))
}

/// The coin set in memory is taken as 1/COINS_SHARE of the chain file's bytes: the build
/// derives the coins on disk when the coin budget is under that (crate::initauto reads it too).
pub(crate) const COINS_SHARE: u64 = 32;

/// Whether the coin derivation of a chain file of `chain_bytes` fits in `budget` bytes.
pub(crate) fn coins_in_memory(chain_bytes: u64, budget: u64) -> bool {
    budget >= chain_bytes / COINS_SHARE
}

/// Scratch space the build's next steps may take, from the chain file's size (its blocks): the
/// tx index sort ~6% of it, the coin set derived on disk (when it won't fit in memory: about
/// 1/32 of the blocks' bytes, coins_in_memory) ~55% the older way, or with the sorted join
/// (`join`, the default: no lookup per input, but the runs carry each coin's script and a second
/// set for the rules check) ~90%, ~65% when the rules are checked already.
fn scratch_need(chain_bytes: u64, built: &[String], budget: usize, join: bool) -> u64 {
    let has = |step: &str| built.iter().any(|s| s == step);
    let mut need = 0u64;
    if !has("txs") {
        need += chain_bytes / 16;
    }
    if !has("coins") && !coins_in_memory(chain_bytes, budget as u64) {
        let pct = match (join, has("rules")) {
            (false, _) => 55,
            (true, false) => 90,
            (true, true) => 65,
        };
        need += chain_bytes / 100 * pct;
    }
    need + (2 << 30)
}

/// The build here: its scratch beside the chain, room for it first (Ok(None) while waiting).
fn build_here(node: &Arc<Node>, run: &ChainRun) -> arcade_store::Result<Option<arcade_chaindb::initsync::Built>> {
    let p = run.params;
    let c = p.chain_no;
    let tmp = scratch(node, c);
    let _ = std::fs::create_dir_all(&tmp);
    let budget = coins_budget();
    // Enough room for the scratch first: a full drive would stop the chain's own writes (and
    // every other file on it) half way.
    let chain_bytes = std::fs::metadata(node.chain.own_dir(c).join("chain.mdbx")).map(|m| m.len()).unwrap_or(0);
    let need = scratch_need(chain_bytes, &node.chain.init_built(c), budget, node.chain.init_join_on() && node.chain.init_one_pass_on());
    if let Some((free, _)) = crate::chaindrive::free_bytes(&tmp) {
        // The scratch of an earlier run is removed when the build starts: it counts as free.
        let old = dir_bytes(&tmp);
        if free + old < need {
            set(run, format!("init · build: needs about {} GB of scratch space in {}, {} GB free there; waiting (free some space, or set ARCADE_INIT_COINS_MB higher to derive the coins in memory)",
                need >> 30, tmp.display(), (free + old) >> 30));
            rest(run, 60);
            return Ok(None);
        }
    }
    let threads = arcade_chaindb::rules::script_threads();
    set(run, "init · build: starting".into());
    let r = node.chain.init_build(p, TAIL, threads, budget, &tmp, &run.stop, &mut |s| set(run, format!("init · {s}")));
    if r.is_err() && !run.stop.load(Ordering::Relaxed) {
        let _ = std::fs::remove_dir_all(&tmp);
    }
    r.map(Some)
}

/// Bytes in the files of a folder (and its folders).
fn dir_bytes(dir: &std::path::Path) -> u64 {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| match e.file_type() {
                    Ok(t) if t.is_dir() => dir_bytes(&e.path()),
                    _ => e.metadata().map(|m| m.len()).unwrap_or(0),
                })
                .sum()
        })
        .unwrap_or(0)
}

/// (stored, total) blocks above the tip as the phase loop last counted them (its own walks),
/// for a chain whose stored blocks can't be counted from its file (ChainDb::init_stored_count).
static COUNTS: Mutex<Vec<(u16, u64, u64)>> = Mutex::new(Vec::new());

fn note_counts(c: u16, l: &arcade_chaindb::initsync::Lacking) {
    let total = u64::from(l.best - l.tip);
    let mut g = COUNTS.lock().unwrap();
    g.retain(|x| x.0 != c);
    g.push((c, total - l.missing.len() as u64, total));
}

/// Blocks stored of those on the best header chain above the tip. Never a walk down the headers
/// here: status is asked often, and on Dogecoin (6.4 M headers, the drive busy storing) one walk
/// took longer than the callers waited, under a lock every later call queued on, so status
/// stopped answering for hours. Read from the file's block count (a table stat), else as the
/// phase loop last counted.
fn stored_of(node: &Node, c: u16, best: u64) -> (u64, u64) {
    node.chain.init_stored_count(c).or_else(|| COUNTS.lock().unwrap().iter().find(|x| x.0 == c).map(|x| (x.1, x.2))).unwrap_or((0, best))
}

/// The init phases as status rows (chain status, the API): one per phase.
pub fn stages(node: &Node, c: u16, best: u64, peer: u64) -> Option<Vec<Value>> {
    let phase = node.chain.init_phase(c).ok().flatten()?;
    let order = |ph: Phase| match ph {
        Phase::Headers => 0,
        Phase::Blocks => 1,
        Phase::Build => 2,
        Phase::Done => 3,
    };
    let now = order(phase);
    let note = node.chain.state_text(c, arcade_chaindb::initsync::INIT_NOTE).ok().flatten().unwrap_or_default();
    let round = node.chain.init_round(c);
    // (Blocks are stored during the headers too, as they come in.)
    let (stored, total) = if now <= 1 { stored_of(node, c, best) } else { (0, 0) };
    let built = node.chain.init_built(c);
    let pct = |i: usize, live: f64| if now > i { 100.0 } else if now == i { live } else { 0.0 };
    let detail = |i: usize, live: String, done: &str, wait: &str| if now > i { done.to_string() } else if now == i { live } else { wait.to_string() };
    let hpct = if peer > 0 { (best as f64 * 100.0 / peer as f64).min(99.0) } else { 0.0 };
    let bpct = if total > 0 { stored as f64 * 100.0 / total as f64 } else { 0.0 };
    let steps = ["main", "txs", "coins", "rules"];
    let upct = built.iter().filter(|s| steps.contains(&s.as_str())).count() as f64 * 100.0 / steps.len() as f64;
    // Each phase's timing lines (blocks/s, rows/s ...), the newest last.
    let lines = node.chain.init_timing(c);
    let timing = |w: &str| lines.iter().filter(|l| l.starts_with(w)).cloned().collect::<Vec<_>>();
    Some(vec![
        serde_json::json!({"name": "Init · headers", "detail": detail(0, format!("round {} · {}", round + 1, if note.is_empty() { "asking several sources".into() } else { note.clone() }), "agreed by at least 3 independent sources, enough work", "waiting"),
                           "pct": pct(0, hpct), "at": best, "of": peer, "timing": timing("headers")}),
        serde_json::json!({"name": "Init · blocks", "detail": detail(1, format!("round {round} · stored only, any order, checked against their headers{}", timing("blocks").last().map(|l| format!(" · last {l}")).unwrap_or_default()), "every block the build needs stored",
            &if stored > 0 { format!("{stored} stored meanwhile, as the headers come in (store only; nothing is built before the headers are agreed)") } else { "waiting for the headers".into() }),
                           "pct": pct(1, bpct), "at": stored, "of": total, "timing": timing("blocks")}),
        serde_json::json!({"name": "Init · build", "detail": detail(2, format!("{} · done: {}", note, if built.is_empty() { "nothing yet".into() } else { built.join(", ") }), "tx index, coin set and rules done; the normal sync carries on", "waiting for the blocks"),
                           "pct": pct(2, upct), "at": null, "timing": timing("build")}),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::psync::tests::{test_chain, Src};
    use arcade_chain::{Block, Hash256};
    use arcade_chaindb::ChainDb;
    use std::cell::RefCell;
    use std::sync::atomic::AtomicBool;

    /// A source that sets `stop` once it was asked `after` times (None: never).
    struct Stopper {
        inner: Src,
        after: Option<usize>,
        asked: usize,
        stop: Arc<AtomicBool>,
        /// At most this many headers an answer (None: every one), as a P2P peer's 2,000.
        per_answer: Option<usize>,
    }

    impl Stopper {
        fn new(blocks: &[Block], after: Option<usize>, stop: &Arc<AtomicBool>) -> Stopper {
            Stopper { inner: Src { blocks: blocks.to_vec(), kind: 0, asked: Default::default() }, after, asked: 0, stop: stop.clone(), per_answer: None }
        }
        /// Counts a question; true when this one stops the run.
        fn tick(&mut self) -> bool {
            self.asked += 1;
            let now = self.after.is_some_and(|a| self.asked > a);
            if now {
                self.stop.store(true, Ordering::Relaxed);
            }
            now
        }
    }

    impl BlockSource for Stopper {
        fn get_headers(&mut self, locator: &[Hash256]) -> Result<Vec<arcade_chain::p2p::HeaderEntry>, String> {
            let _ = self.tick();
            let mut v = self.inner.get_headers(locator)?;
            v.truncate(self.per_answer.unwrap_or(usize::MAX));
            Ok(v)
        }
        fn get_blocks(&mut self, hashes: &[Hash256]) -> Result<Vec<Vec<u8>>, String> {
            if self.tick() {
                return Err("stopped".into());
            }
            self.inner.get_blocks(hashes)
        }
        fn describe(&self) -> String {
            "test".into()
        }
    }

    /// The smallest world the phase loop runs in: three sources (three networks), store_round
    /// over one of them, the build in a temp folder. `stop_in` stops it part way through that
    /// phase, as an arcade stopped (or restarted) there.
    struct FakeEnv<'a> {
        db: &'a ChainDb,
        p: &'static arcade_chain::params::ChainParams,
        blocks: Vec<Block>,
        stop: Arc<AtomicBool>,
        stop_in: Option<&'static str>,
        upto: Option<u32>,
        upto_err: Option<String>,
        full: bool,
        tmp: std::path::PathBuf,
        events: RefCell<Vec<String>>,
        statuses: RefCell<Vec<String>>,
        /// Blocks stored while the headers come in (off: the headers round alone, as the
        /// restart test counts on).
        early: bool,
        /// The chain as the sources know it grows: (blocks known in the first headers round,
        /// more in each round after), as a chain with one-minute blocks does during long rounds.
        grow: Option<(usize, usize)>,
        /// Headers rounds run so far.
        rounds: usize,
        /// The first source waits (up to 10 s) at its third headers answer until a block is
        /// stored: set when one was, while the headers round still ran.
        overlap: Option<Arc<AtomicBool>>,
    }

    impl<'a> FakeEnv<'a> {
        fn new(db: &'a ChainDb, p: &'static arcade_chain::params::ChainParams, blocks: &[Block], tmp: &std::path::Path, stop_in: Option<&'static str>) -> FakeEnv<'a> {
            FakeEnv { db, p, blocks: blocks.to_vec(), stop: Default::default(), stop_in, upto: None, upto_err: None, full: false, tmp: tmp.to_path_buf(), events: Default::default(),
                      statuses: Default::default(), early: false, grow: None, rounds: 0, overlap: None }
        }
    }

    /// A source that, at its third headers answer, waits until block 1 is stored (it can only
    /// be, then, by blocks stored while the headers round runs).
    struct Gate<'x> {
        inner: &'x mut Stopper,
        db: &'x ChainDb,
        c: u16,
        first: Hash256,
        answers: usize,
        saw: Arc<AtomicBool>,
    }

    impl BlockSource for Gate<'_> {
        fn get_headers(&mut self, locator: &[Hash256]) -> Result<Vec<arcade_chain::p2p::HeaderEntry>, String> {
            self.answers += 1;
            if self.answers == 3 {
                let t0 = std::time::Instant::now();
                while t0.elapsed() < Duration::from_secs(10) {
                    if self.db.header(self.c, &self.first).ok().flatten().is_some_and(|r| r.b != 0) {
                        self.saw.store(true, Ordering::Relaxed);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            self.inner.get_headers(locator)
        }
        fn get_blocks(&mut self, hashes: &[Hash256]) -> Result<Vec<Vec<u8>>, String> {
            self.inner.get_blocks(hashes)
        }
        fn describe(&self) -> String {
            "gate".into()
        }
    }

    impl Env for FakeEnv<'_> {
        fn stopped(&self) -> bool {
            self.stop.load(Ordering::Relaxed)
        }
        fn status(&self, s: String) {
            // A smoke test held at its height: that's where this test ends.
            if s.contains("stopped at block") {
                self.stop.store(true, Ordering::Relaxed);
            }
            self.statuses.borrow_mut().push(s);
        }
        fn event(&self, s: String) {
            self.events.borrow_mut().push(s);
        }
        fn rest(&self, _secs: u64) {}
        fn upto(&self) -> Result<Option<u32>, String> {
            self.upto_err.clone().map_or(Ok(self.upto), Err)
        }
        fn room(&self) -> Result<(), String> {
            if self.full {
                self.stop.store(true, Ordering::Relaxed);
                return Err("init · blocks held: drive full".into());
            }
            Ok(())
        }
        fn headers_round(&mut self, _round: u32, early: Option<Early>) -> (Result<arcade_chaindb::initsync::Agreement, String>, EarlyDone) {
            let known = self.grow.map_or(self.blocks.len(), |(first, more)| (first + more * self.rounds).min(self.blocks.len()));
            self.rounds += 1;
            let (db, p, stop, blocks) = (self.db, self.p, &self.stop, &self.blocks);
            let stop_at = |i: usize| (self.stop_in == Some("headers") && i == 1).then_some(0);
            let mut srcs: Vec<Stopper> = (0..3).map(|i| Stopper::new(&blocks[..known], stop_at(i), stop)).collect();
            if self.overlap.is_some() {
                srcs[0].per_answer = Some(40);
            }
            let overlap = self.overlap.clone();
            let headers = move || {
                let syncer = Syncer::new(db, p);
                if db.tip(p.chain_no).map_err(|e| e.to_string())?.is_none() {
                    syncer.ensure_genesis(&mut srcs[0]).map_err(|e| e.to_string())?;
                }
                let (first, rest) = srcs.split_at_mut(1);
                let mut gate: Option<Gate> = None;
                let src0: &mut dyn BlockSource = match overlap {
                    Some(saw) => gate.insert(Gate { inner: &mut first[0], db, c: p.chain_no, first: blocks[1].hash(), answers: 0, saw }),
                    None => &mut first[0],
                };
                let mut v: Vec<(String, &mut dyn BlockSource)> = vec![("net 10.0.0.0/16".into(), src0)];
                for (i, s) in rest.iter_mut().enumerate() {
                    v.push((format!("net 10.{}.0.0/16", i + 1), s as &mut dyn BlockSource));
                }
                db.init_headers_round(&syncer, &mut v, stop).map_err(|e| e.to_string())
            };
            let store = |hashes: &[Hash256]| {
                let src = Stopper::new(blocks, None, stop);
                crate::psync::store_round(db, p, hashes, vec![("net 10.0.0.0/16".into(), Box::new(src) as Box<dyn BlockSource + Send>)], None, Duration::from_secs(2), &|_| {}, &|| Ok(()), stop)
            };
            with_early_blocks(db, p, early.filter(|_| self.early), stop, headers, &store)
        }
        fn tail(&self) -> u32 {
            5
        }
        fn store(&mut self, _round: u32, missing: &[Hash256]) -> crate::psync::Round {
            let after = (self.stop_in == Some("blocks")).then_some(1);
            let src = Stopper::new(&self.blocks, after, &self.stop);
            crate::psync::store_round(self.db, self.p, missing, vec![("net 10.0.0.0/16".into(), Box::new(src) as Box<dyn BlockSource + Send>)], None, Duration::from_secs(2), &|_| {}, &|| self.room(), &self.stop)
        }
        fn build(&mut self) -> arcade_store::Result<Option<arcade_chaindb::initsync::Built>> {
            let (stop, stop_here) = (self.stop.clone(), self.stop_in == Some("build"));
            self.db
                .init_build(self.p, 5, 2, usize::MAX, &self.tmp, &self.stop, &mut |s| {
                    if stop_here && s.contains("coin set") {
                        stop.store(true, Ordering::Relaxed);
                    }
                })
                .map(Some)
        }
    }

    #[test]
    fn the_phase_loop_goes_through_every_phase_and_carries_on_after_a_restart_in_each() {
        let (p, blocks) = test_chain(600);
        let c = p.chain_no;
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("chain.mdbx");
        let tmp = d.path().join("scratch");
        {
            let db = ChainDb::open(&path).unwrap();
            db.init_start(c).unwrap();
        }
        // Stopped in each phase in turn, the chain's file closed and opened again ("restart").
        for (stop_in, phase_after) in [("headers", Phase::Headers), ("blocks", Phase::Blocks), ("build", Phase::Build)] {
            let db = ChainDb::open(&path).unwrap();
            let mut env = FakeEnv::new(&db, p, &blocks, &tmp, Some(stop_in));
            assert!(!run_with(&db, p, &mut env), "stopped in {stop_in}");
            assert_eq!(db.init_phase(c).unwrap(), Some(phase_after), "stopped in {stop_in}: {:?}", env.statuses.borrow());
            assert_eq!(db.tip(c).unwrap().unwrap().height, 0, "nothing usable before the build is done");
            if stop_in == "blocks" {
                let left = db.init_missing(c).unwrap().len();
                assert!(left > 0 && left < 600, "part of the blocks stored: {left} left");
            }
        }
        // The last start runs to the end.
        let db = ChainDb::open(&path).unwrap();
        let mut env = FakeEnv::new(&db, p, &blocks, &tmp, None);
        assert!(run_with(&db, p, &mut env));
        assert_eq!(db.init_phase(c).unwrap(), Some(Phase::Done));
        assert_eq!(db.tip(c).unwrap().unwrap().height, 600 - TAIL.min(5), "built to best - tail");
        assert!(db.init_missing(c).unwrap().is_empty());
        // Comparable timing lines for every phase, kept with the chain and in the journal.
        let t = db.init_timing(c);
        for w in ["headers round", "blocks round", "build main", "build txs", "build coins:", "build coins written", "build: to block"] {
            assert!(t.iter().any(|l| l.starts_with(w)), "no {w:?} line in {t:?}");
        }
        assert!(t.iter().any(|l| l.starts_with("blocks round") && l.contains("blocks/s") && l.contains("MB/s")), "{t:?}");
        assert!(t.iter().any(|l| l.starts_with("build txs") && l.contains("rows/s")), "{t:?}");
        assert!(env.events.borrow().iter().any(|e| e.contains("init timing: build coins written") && e.contains("coins/s")), "{:?}", env.events.borrow());
    }

    #[test]
    fn the_build_starts_without_chasing_the_newest_blocks() {
        // The chain grows by 3 blocks during each round (one-minute blocks, rounds of minutes):
        // once every block the build needs is stored, the next headers round goes to the build,
        // leaving the newest to the normal sync (it used to chase them round after round).
        let (p, blocks) = test_chain(400);
        let c = p.chain_no;
        let d = tempfile::tempdir().unwrap();
        let db = ChainDb::open(d.path().join("chain.mdbx")).unwrap();
        db.init_start(c).unwrap();
        let mut env = FakeEnv::new(&db, p, &blocks, &d.path().join("scratch"), None);
        env.grow = Some((300, 3));
        assert!(run_with(&db, p, &mut env));
        assert_eq!(env.rounds, 2, "headers, blocks, headers, build: {:?}", env.events.borrow());
        assert_eq!(db.init_phase(c).unwrap(), Some(Phase::Done));
        // blocks[..303] known in round 2: the best header is at 302.
        assert_eq!(db.tip(c).unwrap().unwrap().height, 302 - 5, "built to the best header less the tail");
        // The three newest are the normal sync's (above the tip, after the build).
        assert_eq!(db.init_missing(c).unwrap(), blocks[300..=302].iter().map(|b| b.hash()).collect::<Vec<_>>());
        assert!(env.events.borrow().iter().any(|e| e.contains("→ build (the newest 3 blocks are left to the normal sync")), "{:?}", env.events.borrow());
    }

    #[test]
    fn blocks_are_stored_while_the_headers_come_in() {
        let (p, blocks) = test_chain(600);
        let c = p.chain_no;
        let d = tempfile::tempdir().unwrap();
        let db = ChainDb::open(d.path().join("chain.mdbx")).unwrap();
        db.init_start(c).unwrap();
        let saw = Arc::new(AtomicBool::new(false));
        let mut env = FakeEnv::new(&db, p, &blocks, &d.path().join("scratch"), None);
        env.early = true;
        env.overlap = Some(saw.clone());
        assert!(run_with(&db, p, &mut env));
        // The first source's third answer waited for block 1, stored meanwhile: the headers
        // round couldn't have ended first.
        assert!(saw.load(Ordering::Relaxed), "no block stored while the headers came in");
        let t = db.init_timing(c);
        assert!(t.iter().any(|l| l.starts_with("blocks during headers round 1:")), "{t:?}");
        // Nothing built before agreement, and the whole install ends as before.
        assert_eq!(db.init_phase(c).unwrap(), Some(Phase::Done));
        assert_eq!(db.tip(c).unwrap().unwrap().height, 595);
        assert!(db.init_missing(c).unwrap().is_empty());
    }

    #[test]
    fn early_blocks_wait_for_enough_headers_and_respect_the_cap() {
        let (p, blocks) = test_chain(300);
        let c = p.chain_no;
        let d = tempfile::tempdir().unwrap();
        let db = ChainDb::open(d.path().join("chain.mdbx")).unwrap();
        db.init_start(c).unwrap();
        let stop = AtomicBool::new(false);
        let asked: Mutex<Vec<usize>> = Mutex::new(Vec::new());
        let store = |h: &[Hash256]| {
            asked.lock().unwrap().push(h.len());
            let src = Stopper::new(&blocks, None, &Arc::new(AtomicBool::new(false)));
            crate::psync::store_round(&db, p, h, vec![("net 10.0.0.0/16".into(), Box::new(src) as Box<dyn BlockSource + Send>)], None, Duration::from_secs(2), &|_| {}, &|| Ok(()), &stop)
        };
        // Headers stored by the round, a little at a time; ARCADE_INIT_UPTO caps the early blocks too.
        let headers = || {
            let syncer = Syncer::new(&db, p);
            let mut s = Stopper::new(&blocks, None, &Arc::new(AtomicBool::new(false)));
            s.per_answer = Some(30);
            syncer.ensure_genesis(&mut s).unwrap();
            while syncer.sync_headers_once(&mut s).unwrap() > 0 {
                std::thread::sleep(Duration::from_millis(20));
            }
            // Time for a store round on the last headers.
            std::thread::sleep(Duration::from_millis(300));
        };
        let ((), done) = with_early_blocks(&db, p, Some(Early { from: 1, upto: Some(120) }), &stop, headers, &store);
        assert!(done.rounds >= 1 && done.error.is_none(), "{done:?}");
        assert_eq!(done.stored, 120, "blocks 1..=120 only: {:?}", asked.lock().unwrap());
        // Rounds of at least EARLY_MIN heights, but the last one up to the cap.
        let v = asked.lock().unwrap().clone();
        assert!(v[..v.len() - 1].iter().all(|n| *n >= EARLY_MIN as usize), "{v:?}");
        assert_eq!(db.init_missing(c).unwrap().len(), 180);
        assert_eq!(db.init_phase(c).unwrap(), Some(Phase::Headers), "the phase is the loop's to move");
        // None: the headers alone.
        let ((), none) = with_early_blocks(&db, p, None, &stop, || (), &store);
        assert_eq!(none.rounds, 0);
    }

    #[test]
    fn a_bad_cap_stops_the_install_and_a_full_drive_holds_the_blocks() {
        assert_eq!(parse_upto(None), Ok(None));
        assert_eq!(parse_upto(Some(" 700000 ")), Ok(Some(700_000)));
        for bad in ["", "0", "-5", "70k", "1e6"] {
            assert!(parse_upto(Some(bad)).unwrap_err().contains("not a block height"), "{bad}");
        }
        assert_eq!(parse_free_gb(None), Ok(50 << 30));
        assert!(parse_free_gb(Some("lots")).is_err());
        let dir = std::path::Path::new("/x");
        assert!(room_left(Some(61 << 30), 50 << 30, dir).is_err());
        assert!(room_left(Some(63 << 30), 50 << 30, dir).is_ok());
        assert!(room_left(None, 50 << 30, dir).is_ok());
        let (p, blocks) = test_chain(100);
        let c = p.chain_no;
        let d = tempfile::tempdir().unwrap();
        let db = ChainDb::open(d.path().join("chain.mdbx")).unwrap();
        db.init_start(c).unwrap();
        // A cap that doesn't parse: nothing runs, and the status says why.
        let mut env = FakeEnv::new(&db, p, &blocks, &d.path().join("scratch"), None);
        env.upto_err = parse_upto(Some("12x")).err();
        env.stop.store(true, Ordering::Relaxed);
        assert!(!run_with(&db, p, &mut env));
        assert!(env.statuses.borrow()[0].contains("ARCADE_INIT_UPTO=\"12x\""), "{:?}", env.statuses.borrow());
        assert_eq!(db.tip(c).unwrap(), None, "not even the headers round ran");
        // The drive under its floor: the blocks phase holds, nothing stored.
        let mut env = FakeEnv::new(&db, p, &blocks, &d.path().join("scratch"), None);
        env.full = true;
        assert!(!run_with(&db, p, &mut env));
        assert_eq!(db.init_phase(c).unwrap(), Some(Phase::Blocks));
        assert_eq!(db.init_missing(c).unwrap().len(), 100);
        assert!(env.statuses.borrow().last().unwrap().contains("drive full"));
    }

    #[test]
    fn a_smoke_test_stops_storing_at_its_height_and_builds_nothing() {
        let (p, blocks) = test_chain(300);
        let c = p.chain_no;
        let d = tempfile::tempdir().unwrap();
        let db = ChainDb::open(d.path().join("chain.mdbx")).unwrap();
        db.init_start(c).unwrap();
        let mut env = FakeEnv::new(&db, p, &blocks, &d.path().join("scratch"), None);
        env.upto = Some(120);
        assert!(!run_with(&db, p, &mut env));
        assert!(env.events.borrow().iter().any(|e| e.contains("init: storing up to 120")), "{:?}", env.events.borrow());
        assert!(env.statuses.borrow().last().unwrap().contains("stopped at block 120"), "{:?}", env.statuses.borrow());
        assert_eq!(db.init_missing(c).unwrap().len(), 180, "blocks 1..=120 stored, none above");
        assert!(db.init_missing_upto(c, Some(120)).unwrap().is_empty());
        assert!(matches!(db.init_phase(c).unwrap(), Some(Phase::Headers | Phase::Blocks)));
        assert!(db.init_built(c).is_empty());
        assert!(db.init_timing(c).iter().any(|l| l.starts_with("blocks round 1: 120 blocks")), "{:?}", db.init_timing(c));
        // Its coins aren't answered meanwhile.
        let op = arcade_chain::OutPoint { txid: blocks[3].txs[0].txid, vout: 0 };
        assert!(db.coin(p, &op).is_err());
        assert!(db.balance_for_script(c, &[0x51]).is_err());
    }

    #[test]
    fn peers_count_once_per_network_group() {
        let a: std::net::SocketAddr = "203.0.113.7:8333".parse().unwrap();
        let b: std::net::SocketAddr = "203.0.9.9:8333".parse().unwrap();
        let x: std::net::SocketAddr = "198.51.100.7:8333".parse().unwrap();
        let v6: std::net::SocketAddr = "[2001:db8:1:2::5]:8333".parse().unwrap();
        assert_eq!(group(&a), group(&b));
        assert_ne!(group(&a), group(&x));
        assert_eq!(group(&v6), "net 2001:db8::/32");
        // A P2P peer and an arcade on the same host (or range) count once.
        assert_eq!(addr_group("203.0.113.7:7530"), group(&a));
        assert_eq!(addr_group("wss://203.0.9.1:443/mesh"), group(&a));
        assert_eq!(group(&"[::ffff:203.0.1.1]:8333".parse().unwrap()), group(&a));
        assert_ne!(addr_group("198.51.100.9:7530"), group(&a));
    }

    #[test]
    fn init_only_where_it_can_be_checked() {
        use arcade_chain::params::{ALL_CHAINS, BITCOIN_MAIN, DIGIBYTE_MAIN, DIGIBYTE_TEST, KOTIA_MAIN};
        assert!(check(&BITCOIN_MAIN, "full").is_ok() && check(&BITCOIN_MAIN, "chain").is_ok());
        assert!(check(&BITCOIN_MAIN, "light").is_err() && check(&BITCOIN_MAIN, "shared").is_err());
        // Bitcoin's floor is set and parses (a typo would turn it off).
        assert!(!BITCOIN_MAIN.min_chain_work().is_zero());
        // Proof of stake: refused, whatever else.
        assert!(check(&KOTIA_MAIN, "full").unwrap_err().contains("proof-of-stake"));
        // MWEB: refused, whatever else.
        use arcade_chain::params::{JUNKCOIN_MAIN, LITECOIN_MAIN, LITECOIN_TEST};
        for m in [&LITECOIN_MAIN, &LITECOIN_TEST, &JUNKCOIN_MAIN] {
            assert!(check(m, "full").unwrap_err().contains("MWEB"), "{}", m.key);
        }
        // No checkpoint checked against two sources: refused.
        assert!(check(&DIGIBYTE_MAIN, "full").unwrap_err().contains("no init checkpoint"));
        assert!(check(&DIGIBYTE_TEST, "full").unwrap_err().contains("no init checkpoint"));
        // Every chain init allows has a checkpoint, and a minimum chain work that parses where set.
        for p in ALL_CHAINS.iter().filter(|p| check(p, "full").is_ok()) {
            assert!(p.init_floor().is_some(), "{}", p.key);
            assert!(p.min_chain_work.is_empty() || !p.min_chain_work().is_zero(), "{}", p.key);
        }
    }

    /// `choose` with the automatic choice off (ARCADE_INIT_AUTO=0): today's fixed default.
    fn choose_fixed(asked: Option<bool>, fresh: bool, allowed: Result<(), String>, default: bool) -> Result<(bool, Option<String>), String> {
        choose(asked, fresh, allowed, default, |_| None).map(|c| {
            assert!(c.auto.is_none());
            (c.init, c.why_not)
        })
    }

    #[test]
    fn init_is_the_default_where_the_chain_allows_it() {
        use arcade_chain::params::{BITCOIN_MAIN, DIGIBYTE_MAIN, DOGECOIN_MAIN, KOTIA_MAIN, LITECOIN_MAIN};
        let ok = || Ok::<(), String>(());
        let choose = choose_fixed;
        // Not said: init on a new chain that allows it, plain (with the reason) on one that doesn't.
        assert_eq!(choose(None, true, check(&BITCOIN_MAIN, "full"), true), Ok((true, None)));
        assert_eq!(choose(None, true, check(&DOGECOIN_MAIN, "full"), true), Ok((true, None)));
        for p in [&DIGIBYTE_MAIN, &KOTIA_MAIN, &LITECOIN_MAIN] {
            let (init, why) = choose(None, true, check(p, "full"), true).unwrap();
            assert!(!init && why.is_some(), "{}", p.key);
        }
        // A mode that doesn't keep every block: plain, not refused.
        assert!(!choose(None, true, check(&BITCOIN_MAIN, "light"), true).unwrap().0);
        // Installed already, or the default turned off: plain.
        assert_eq!(choose(None, false, ok(), true), Ok((false, None)));
        assert!(matches!(choose(None, true, ok(), false), Ok((false, Some(_)))));
        // Said: false is plain; true is init or a refusal.
        assert_eq!(choose(Some(false), true, ok(), true), Ok((false, None)));
        assert_eq!(choose(Some(true), true, ok(), false), Ok((true, None)));
        assert!(choose(Some(true), true, check(&KOTIA_MAIN, "full"), true).unwrap_err().contains("proof-of-stake"));
        assert!(choose(Some(true), false, ok(), true).unwrap_err().contains("installed already"));
        // ARCADE_INIT_DEFAULT
        assert!(default_on_of(None) && default_on_of(Some("1")) && default_on_of(Some("on")));
        for v in ["0", "off", "OFF", "no", "false", " 0 "] {
            assert!(!default_on_of(Some(v)), "{v}");
        }
    }

    /// The automatic choice (crate::initauto) decides only a fresh install that doesn't say,
    /// with the default on; asked init or plain, an installed chain and ARCADE_INIT_DEFAULT=0
    /// never ask it.
    #[test]
    fn the_automatic_choice_decides_only_the_default() {
        use arcade_chain::params::{DOGECOIN_MAIN, KOTIA_MAIN};
        use crate::initauto::{decide, Facts};
        let hdd = crate::diskprobe::Probe { disk: Some("sdb".into()), rotational: Some(true), reads_per_s: Some(27.0), ..Default::default() };
        let facts = |allowed: &Result<(), String>, probe: Option<crate::diskprobe::Probe>, budget_mb: u64| Facts {
            allowed: allowed.clone(),
            probe,
            chain_bytes: Some(180 << 30),
            budget: budget_mb << 20,
            mem_total: Some(8 << 30),
            join: false,
        };
        let never = |_: &Result<(), String>| -> Option<crate::initauto::Decision> { panic!("the automatic choice was asked") };
        // A slow disk, a large chain, coins over the memory: plain, the reason as init_why_not.
        let c = choose(None, true, check(&DOGECOIN_MAIN, "full"), true, |a| Some(decide(&facts(a, Some(hdd.clone()), 4096)))).unwrap();
        assert!(!c.init && c.why_not.as_deref().unwrap().starts_with("plain (provisional)"), "{c:?}");
        assert_eq!(c.auto.as_ref().unwrap().rule, "slow_drive_large_chain");
        // The coins fit: init, no why_not, the choice kept for init_auto.
        let c = choose(None, true, check(&DOGECOIN_MAIN, "full"), true, |a| Some(decide(&facts(a, Some(hdd.clone()), 8000)))).unwrap();
        assert!(c.init && c.why_not.is_none() && c.auto.unwrap().rule == "coins_in_memory");
        // Not measured yet: init, as today.
        let c = choose(None, true, check(&DOGECOIN_MAIN, "full"), true, |a| Some(decide(&facts(a, None, 4096)))).unwrap();
        assert!(c.init && c.auto.unwrap().rule == "drive_unknown");
        // A chain init can't do: plain with check's reason, as today.
        let c = choose(None, true, check(&KOTIA_MAIN, "full"), true, |a| Some(decide(&facts(a, None, 4096)))).unwrap();
        assert!(!c.init && c.why_not.unwrap().contains("proof-of-stake"));
        // Said, installed already, or the default off: the automatic choice isn't asked.
        assert!(choose(Some(true), true, Ok(()), true, never).unwrap().init);
        assert!(!choose(Some(false), true, Ok(()), true, never).unwrap().init);
        assert_eq!(choose(None, false, Ok(()), true, never).unwrap(), Choice { init: false, why_not: None, auto: None });
        assert!(choose(None, true, Ok(()), false, never).unwrap().why_not.unwrap().contains("ARCADE_INIT_DEFAULT"));
    }

    #[test]
    fn the_coin_budget_is_capped_and_never_wraps() {
        let gb = 1u64 << 30;
        assert_eq!(coins_budget_of(None, None), 4096 << 20);
        assert_eq!(coins_budget_of(Some("24000"), Some(128 * gb)), 24_000 << 20);
        // Three quarters of the memory at most.
        assert_eq!(coins_budget_of(Some("24000"), Some(16 * gb)), (12 * gb) as usize);
        // Values that used to wrap in `<< 20`: capped at 1 TB (or the memory), never small.
        assert_eq!(coins_budget_of(Some("18446744073709551615"), None), (1u64 << 40) as usize);
        assert_eq!(coins_budget_of(Some("17592186044416"), Some(64 * gb)), (48 * gb) as usize);
        assert_eq!(coins_budget_of(Some("junk"), None), 4096 << 20);
    }

    #[test]
    fn scratch_need_follows_the_steps_left() {
        let gb = 1u64 << 30;
        let all = scratch_need(720 * gb, &[], 4096 << 20, false);
        assert!(all > 400 * gb, "{}", all >> 30);
        // The sorted join takes more room than the lookups did, less once the rules are checked.
        let join = scratch_need(720 * gb, &[], 4096 << 20, true);
        assert!(join > 650 * gb && join > all, "{}", join >> 30);
        assert!(scratch_need(720 * gb, &["rules".into()], 4096 << 20, true) < join);
        // Coins in memory (a budget over 1/32 of the blocks): the tx sort only.
        assert!(scratch_need(720 * gb, &[], 24_000 << 20, true) < 50 * gb);
        assert!(scratch_need(720 * gb, &["txs".into(), "coins".into()], 0, true) < 3 * gb);
    }
}
