//! Bulk install work yields the drive to chains following their tip (docs/INITSYNC.md, "Sharing
//! a drive"). An init install stores blocks and builds its indexes as fast as the drive allows;
//! on a spinning disk that starves a chain on the same drive that was at its tip: each new
//! block's reads wait behind the install, and the chain falls behind for hours.
//!
//! A monitor thread looks at every running chain every few seconds: a chain that was at its tip
//! in the last hours and is now more than LAG blocks behind marks its drive as starved. So does
//! one that knows a newer header but whose tip has not moved for STUCK: a chain starved badly
//! enough fetches no headers either (the same thread does both), so it never looks more than one
//! block behind (node 2, 2026-11-24: Bitcoin 1 behind by its own headers, 25 behind in fact, for
//! 4.5 h while Dogecoin's init build read the same disk). Bulk
//! work on a starved drive (arcade_chaindb::pace::wait, between units of work) waits, up to
//! MAX_WAIT at a time, so an install never stops for good (a chain may lag for other reasons:
//! no peers, a stuck source). ARCADE_DRIVE_PACE=0 turns it off.
//!
//! Those two rules only act once a chain has already fallen behind. The pressure rule acts
//! before: a drive that a chain following its tip lives on, and that is saturated (busy at least
//! BUSY_ON of the last look's interval, from /proc/diskstats) while tasks wait on I/O (Linux's
//! pressure figure, PSI, "some" at least SOME_ON or "full" at least FULL_ON over the last 10 s),
//! on LOOKS_ON looks in a row, is "under pressure" until both figures stay below the lower
//! (_OFF) marks for LOOKS_OFF looks in a row. Bulk work there waits too, but only up to
//! PRESS_WAIT per unit of work: the chain is not known to suffer yet, so the install slows down
//! rather than stops. With no figures (not Linux, an old kernel, a container that hides them, a
//! file system with no block device) the rule never fires. ARCADE_DRIVE_PACE_PSI=0 turns just
//! this rule off.

use crate::node::Node;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Blocks behind before a tip chain counts as starved.
const LAG: u32 = 2;
/// A chain that knows a block it hasn't connected, with its tip unchanged this long, counts as
/// starved however few blocks behind it looks. A block whose header is known normally connects
/// within a minute or two.
const STUCK: Duration = Duration::from_secs(10 * 60);
/// A chain counts only if it was at its tip this recently (a chain still catching up from far
/// behind is an install of its own, not one to yield to).
const AT_TIP_WITHIN: Duration = Duration::from_secs(6 * 3600);
/// The longest one wait lasts; then one unit of work goes ahead.
const MAX_WAIT: Duration = Duration::from_secs(30);
const EVERY: Duration = Duration::from_secs(5);

/// Pressure rule: a drive busy this share (%) of the last look's interval is saturated. A
/// spinning disk serving random reads sits near 100% while anything waits; 90 leaves room for
/// rounding in the kernel's busy-time counter.
const BUSY_ON: f64 = 90.0;
/// ... and it is calm again below this.
const BUSY_OFF: f64 = 70.0;
/// Pressure (%) of "some" task waiting on I/O over the last 10 s that counts as high. A busy but
/// healthy machine stays well under 20; node 2 sat at 50-60 while Bitcoin was starved.
const SOME_ON: f64 = 40.0;
const SOME_OFF: f64 = 20.0;
/// Pressure (%) of "full" (every non-idle task waiting on I/O at once) that counts as high.
/// Node 2 sat at 40-55 while starved.
const FULL_ON: f64 = 20.0;
const FULL_OFF: f64 = 10.0;
/// Looks in a row (EVERY apart) over the high marks before a drive counts as under pressure,
/// and under the low marks before it no longer does: a short burst never slows an install, and
/// the rule does not flap at the edge.
const LOOKS_ON: u8 = 2;
const LOOKS_OFF: u8 = 3;
/// The longest one wait lasts on a drive under pressure (no chain behind yet): the install slows
/// down, it does not stop.
const PRESS_WAIT: Duration = Duration::from_secs(5);
/// A drive coming under pressure is told in the event log at most this often (it may come and
/// go every minute while an install and a tip chain share a disk).
const SAY_EVERY: Duration = Duration::from_secs(30 * 60);

#[derive(Default)]
struct State {
    /// Chain number -> the device its file is on.
    dev: HashMap<u16, u64>,
    /// Device -> why it is starved ("btc 7 blocks behind").
    starved: HashMap<u64, String>,
    /// Device -> why it is under pressure ("drive 97% busy, ...").
    pressed: HashMap<u64, String>,
    /// Chain number -> when it was last at its tip.
    at_tip: HashMap<u16, Instant>,
    /// Chain number -> its tip height and since when it has been that.
    moved: HashMap<u16, (u32, Instant)>,
    /// Device -> its disk's busy-time counter (ms) at the last look, and when.
    ticks: HashMap<u64, (u64, Instant)>,
    /// Device -> where it stands with the pressure rule.
    heat: HashMap<u64, Heat>,
    /// Device -> when its coming under pressure was last told in the event log.
    said: HashMap<u64, Instant>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

pub fn on() -> bool {
    on_of(std::env::var("ARCADE_DRIVE_PACE").ok().as_deref())
}

/// The pressure rule's own switch (ARCADE_DRIVE_PACE_PSI=0 turns it off).
fn psi_on() -> bool {
    on_of(std::env::var("ARCADE_DRIVE_PACE_PSI").ok().as_deref())
}

fn on_of(v: Option<&str>) -> bool {
    !matches!(v.map(|s| s.trim().to_ascii_lowercase()).as_deref(), Some("0" | "off" | "no" | "false"))
}

/// Starts the monitor and installs the wait as arcade_chaindb's pace hook.
pub fn start(node: Arc<Node>) {
    if !on() {
        return;
    }
    arcade_chaindb::pace::set_hook(wait);
    std::thread::Builder::new()
        .name("drive pace".into())
        .spawn(move || loop {
            look(&node);
            std::thread::sleep(EVERY);
        })
        .unwrap();
}

#[cfg(unix)]
fn dev_of(p: &std::path::Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(p).ok().map(|m| m.dev())
}

#[cfg(not(unix))]
fn dev_of(_: &std::path::Path) -> Option<u64> {
    None
}

/// How far a chain following its tip is behind: its best header less its tip. A peer's claimed
/// height is not used: a peer can claim any height.
pub fn lag_of(tip: u32, best_header: u32) -> u32 {
    best_header.saturating_sub(tip)
}

/// One running chain as the monitor sees it: number, key, device, in init, paused, blocks behind,
/// tip height.
type Seen<'a> = (u16, &'a str, Option<u64>, bool, bool, u32, u32);

fn mins(d: Duration) -> String {
    let m = d.as_secs() / 60;
    if m >= 60 { format!("{}h {}m", m / 60, m % 60) } else { format!("{m}m") }
}

/// The starved drives, from each chain's device, init state, pause, lag and tip. Pure, for tests.
/// `moved` keeps each chain's tip and since when (updated here).
pub fn starved_devs(chains: &[Seen<'_>], at_tip: &mut HashMap<u16, Instant>, moved: &mut HashMap<u16, (u32, Instant)>, now: Instant) -> HashMap<u64, String> {
    let mut out: HashMap<u64, String> = HashMap::new();
    for &(c, key, dev, init, paused, lag, tip) in chains {
        if init || paused {
            moved.remove(&c);
            continue;
        }
        let since = match moved.get(&c) {
            Some(&(h, t)) if h == tip => t,
            _ => {
                moved.insert(c, (tip, now));
                now
            }
        };
        let still = now.duration_since(since);
        let stuck = lag >= 1 && still >= STUCK;
        if lag <= 1 && !stuck {
            at_tip.insert(c, now);
            continue;
        }
        let recent = at_tip.get(&c).is_some_and(|t| now.duration_since(*t) < AT_TIP_WITHIN);
        let why = if lag > LAG {
            format!("{key} {lag} blocks behind")
        } else {
            format!("{key} {lag} block{} behind with no new block for {}", if lag == 1 { "" } else { "s" }, mins(still))
        };
        if let (true, true, Some(d)) = (lag > LAG || stuck, recent, dev) {
            out.entry(d).and_modify(|w| w.push_str(&format!(", {why}"))).or_insert(why);
        }
    }
    out
}

/// Linux's I/O pressure figures (PSI) over the last 10 s, in %: the share of time at least one
/// task ("some") / every non-idle task at once ("full") waited on I/O.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Psi {
    pub some: f64,
    pub full: f64,
}

/// Parses /proc/pressure/io or a cgroup's io.pressure ("some avg10=50.72 avg60=... total=...",
/// then a "full" line). No "some" line (or no avg10 in it): None. No "full" line (some old
/// kernels): full 0.
pub fn parse_psi(text: &str) -> Option<Psi> {
    let avg10 = |kind: &str| {
        text.lines().find_map(|l| {
            let mut w = l.split_whitespace();
            if w.next() != Some(kind) {
                return None;
            }
            w.find_map(|kv| kv.strip_prefix("avg10=")).and_then(|v| v.parse::<f64>().ok()).filter(|v| v.is_finite())
        })
    };
    Some(Psi { some: avg10("some")?, full: avg10("full").unwrap_or(0.0) })
}

/// This process's cgroup (v2) from /proc/self/cgroup: the path on the "0::" line.
pub fn cgroup_path(text: &str) -> Option<&str> {
    text.lines().find_map(|l| l.strip_prefix("0::")).map(str::trim).filter(|p| p.starts_with('/'))
}

/// One /proc/diskstats line's figures the pressure rule uses.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DiskStat {
    /// Requests in flight right now.
    pub inflight: u32,
    /// Milliseconds the device has been busy (at least one request in flight), since boot.
    pub ticks: u64,
}

/// Parses /proc/diskstats: (major, minor) -> figures. Lines too short (very old kernels'
/// partition lines) or unreadable are left out.
pub fn parse_diskstats(text: &str) -> HashMap<(u32, u32), DiskStat> {
    let mut out = HashMap::new();
    for l in text.lines() {
        let w: Vec<&str> = l.split_whitespace().collect();
        if w.len() < 14 {
            continue;
        }
        // major minor name, then reads(4) writes(4) in-flight io_ticks weighted ...
        if let (Ok(ma), Ok(mi), Ok(inflight), Ok(ticks)) = (w[0].parse(), w[1].parse(), w[11].parse(), w[12].parse()) {
            out.insert((ma, mi), DiskStat { inflight, ticks });
        }
    }
    out
}

/// A dev_t (as std's MetadataExt::dev gives it) as (major, minor), the Linux encoding (glibc's
/// gnu_dev_major / gnu_dev_minor).
pub fn split_dev(dev: u64) -> (u32, u32) {
    let major = (((dev >> 8) as u32) & 0xfff) | (((dev >> 32) as u32) & !0xfff);
    let minor = ((dev as u32) & 0xff) | (((dev >> 12) as u32) & !0xff);
    (major, minor)
}

/// "8:16\n" (a sysfs dev file) as (8, 16).
pub fn parse_majmin(s: &str) -> Option<(u32, u32)> {
    let (a, b) = s.trim().split_once(':')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

/// The diskstats line to read for a chain's device: a partition's whole disk (the disk's other
/// partitions share its head and its queue, and "busy" is a property of the disk), found via
/// sysfs (/sys/dev/block/M:m/partition, then ../dev). Anything else (a whole disk, a
/// device-mapper volume such as LVM or LUKS, or no sysfs) uses its own line. A file system with
/// no block device (btrfs subvolumes, overlay, network) has no line: no signal.
fn disk_of(dev: u64) -> (u32, u32) {
    let (ma, mi) = split_dev(dev);
    let base = format!("/sys/dev/block/{ma}:{mi}");
    if std::path::Path::new(&format!("{base}/partition")).exists() {
        if let Some(d) = std::fs::read_to_string(format!("{base}/../dev")).ok().as_deref().and_then(parse_majmin) {
            return d;
        }
    }
    (ma, mi)
}

/// The share (%) of `elapsed` a disk was busy, from its busy-time counter then and now. None if
/// the interval is too short to say, or the counter went back (a disk swapped).
pub fn busy_pct(then: u64, now: u64, elapsed: Duration) -> Option<f64> {
    let ms = elapsed.as_millis();
    if ms < 1000 || now < then {
        return None;
    }
    Some(((now - then) as f64 * 100.0 / ms as f64).min(100.0))
}

/// One look's reading of a drive.
#[derive(Clone, Copy, Debug)]
pub struct Load {
    /// % busy over the last interval.
    pub busy: f64,
    pub inflight: u32,
    pub psi: Psi,
}

/// Where a drive stands with the pressure rule: looks in a row over the high marks, looks in a
/// row under the low marks, and whether it is under pressure.
#[derive(Clone, Copy, Debug, Default)]
pub struct Heat {
    hot: u8,
    calm: u8,
    on: bool,
}

fn hot(l: &Load) -> bool {
    l.busy >= BUSY_ON && (l.psi.some >= SOME_ON || l.psi.full >= FULL_ON)
}

fn warm(l: &Load) -> bool {
    l.busy >= BUSY_OFF && (l.psi.some >= SOME_OFF || l.psi.full >= FULL_OFF)
}

/// One look for one drive: updates `h` and says whether the drive is under pressure. No reading
/// (no signal) clears it at once.
pub fn step(h: &mut Heat, load: Option<&Load>) -> bool {
    let Some(l) = load else {
        *h = Heat::default();
        return false;
    };
    h.hot = if hot(l) { h.hot.saturating_add(1) } else { 0 };
    h.calm = if warm(l) { 0 } else { h.calm.saturating_add(1) };
    if !h.on && h.hot >= LOOKS_ON {
        h.on = true;
    } else if h.on && h.calm >= LOOKS_OFF {
        h.on = false;
    }
    h.on
}

/// The drives under pressure: those a chain following its tip lives on (at its tip within
/// AT_TIP_WITHIN, not in init, not paused) whose readings stayed high (see `step`). `at_tip` is
/// as starved_devs left it. Pure, for tests.
pub fn pressed_devs(chains: &[Seen<'_>], at_tip: &HashMap<u16, Instant>, loads: &HashMap<u64, Load>, heat: &mut HashMap<u64, Heat>, now: Instant) -> HashMap<u64, String> {
    let mut tips: Vec<(u64, Vec<&str>)> = Vec::new();
    for &(c, key, dev, init, paused, _, _) in chains {
        let following = !init && !paused && at_tip.get(&c).is_some_and(|t| now.duration_since(*t) < AT_TIP_WITHIN);
        if let (true, Some(d)) = (following, dev) {
            match tips.iter_mut().find(|(e, _)| *e == d) {
                Some((_, keys)) => keys.push(key),
                None => tips.push((d, vec![key])),
            }
        }
    }
    // A drive with no chain following its tip starts afresh when one comes back.
    heat.retain(|d, _| tips.iter().any(|(e, _)| e == d));
    let mut out = HashMap::new();
    for (d, keys) in tips {
        let l = loads.get(&d);
        if let (true, Some(l)) = (step(heat.entry(d).or_default(), l), l) {
            let whose = if keys.len() == 1 { "its tip" } else { "their tips" };
            out.insert(d, format!("drive {:.0}% busy ({} in flight), I/O pressure {:.0}% ({} following {whose})", l.busy, l.inflight, l.psi.some.max(l.psi.full), keys.join(", ")));
        }
    }
    out
}

/// The pressure figures: arcaded's own cgroup's if it can be read (its own tasks waiting, not
/// other programs' on other disks), else the whole machine's. None when neither exists.
fn read_psi() -> Option<Psi> {
    let own = std::fs::read_to_string("/proc/self/cgroup")
        .ok()
        .and_then(|t| cgroup_path(&t).map(|p| format!("/sys/fs/cgroup{}/io.pressure", p.trim_end_matches('/'))))
        .and_then(|f| std::fs::read_to_string(f).ok())
        .and_then(|t| parse_psi(&t));
    own.or_else(|| std::fs::read_to_string("/proc/pressure/io").ok().and_then(|t| parse_psi(&t)))
}

/// Each device's reading this look (only devices with figures). `ticks` keeps each device's
/// busy counter for the next look.
fn read_loads(devs: &[u64], ticks: &mut HashMap<u64, (u64, Instant)>, now: Instant) -> HashMap<u64, Load> {
    let mut out = HashMap::new();
    let (Some(psi), Ok(text)) = (read_psi(), std::fs::read_to_string("/proc/diskstats")) else {
        ticks.clear();
        return out;
    };
    let stats = parse_diskstats(&text);
    ticks.retain(|d, _| devs.contains(d));
    for &d in devs {
        let Some(s) = stats.get(&disk_of(d)) else {
            ticks.remove(&d);
            continue;
        };
        if let Some(busy) = ticks.get(&d).and_then(|&(t, at)| busy_pct(t, s.ticks, now.duration_since(at))) {
            out.insert(d, Load { busy, inflight: s.inflight, psi });
        }
        ticks.insert(d, (s.ticks, now));
    }
    out
}

fn look(node: &Node) {
    let runs: Vec<_> = node.extra.lock().unwrap().values().cloned().collect();
    let mut rows = Vec::new();
    let mut devs = HashMap::new();
    for run in &runs {
        let p = run.params;
        let c = p.chain_no;
        let dev = dev_of(&node.chain.own_dir(c));
        if let Some(d) = dev {
            devs.insert(c, d);
        }
        let init = node.chain.init_active(c);
        let paused = run.paused.load(Ordering::Relaxed);
        let (lag, tip) = if init || paused {
            (0, 0)
        } else {
            let tip = node.chain.tip(c).ok().flatten().map_or(0, |t| t.height);
            let best = node.chain.best_header(c).ok().flatten().and_then(|h| node.chain.header(c, &h).ok().flatten()).map_or(0, |r| r.height);
            (lag_of(tip, best), tip)
        };
        rows.push((c, p.key, dev, init, paused, lag, tip));
    }
    let now = Instant::now();
    let mut g = STATE.lock().unwrap();
    let st = g.get_or_insert_with(State::default);
    let starved = starved_devs(&rows, &mut st.at_tip, &mut st.moved, now);
    let pressed = if psi_on() {
        let mut uniq: Vec<u64> = devs.values().copied().collect();
        uniq.sort_unstable();
        uniq.dedup();
        let loads = read_loads(&uniq, &mut st.ticks, now);
        pressed_devs(&rows, &st.at_tip, &loads, &mut st.heat, now)
    } else {
        HashMap::new()
    };
    for (d, why) in &starved {
        if !st.starved.contains_key(d) {
            let _ = node.app.event("chains", &format!("installs on the drive of {why} now yield to it (ARCADE_DRIVE_PACE)"));
        }
    }
    for d in st.starved.keys() {
        if !starved.contains_key(d) {
            let _ = node.app.event("chains", "installs on a drive go on at full speed: the chains following their tip there caught up");
        }
    }
    for (d, why) in &pressed {
        let quiet = st.said.get(d).is_some_and(|t| now.duration_since(*t) < SAY_EVERY);
        if !st.pressed.contains_key(d) && !starved.contains_key(d) && !quiet {
            st.said.insert(*d, now);
            let _ = node.app.event("chains", &format!("installs on a saturated drive slow down: {why} (ARCADE_DRIVE_PACE_PSI; said at most every 30 min)"));
        }
    }
    st.starved = starved;
    st.pressed = pressed;
    st.dev = devs;
}

/// How long the pace hook may hold chain `c`'s bulk work: MAX_WAIT on a starved drive,
/// PRESS_WAIT on one under pressure, else not at all.
fn limit_of(st: &State, c: u16) -> Option<Duration> {
    let d = st.dev.get(&c)?;
    if st.starved.contains_key(d) {
        Some(MAX_WAIT)
    } else if st.pressed.contains_key(d) {
        Some(PRESS_WAIT)
    } else {
        None
    }
}

/// The pace hook: while chain `c`'s drive is starved (or under pressure), wait (at most MAX_WAIT,
/// or PRESS_WAIT).
pub fn wait(c: u16) {
    let t = Instant::now();
    loop {
        let limit = STATE.lock().unwrap().as_ref().and_then(|st| limit_of(st, c));
        match limit {
            Some(l) if t.elapsed() < l => std::thread::sleep(Duration::from_millis(500)),
            _ => return,
        }
    }
}

fn note_of(st: &State, c: u16) -> Option<String> {
    let d = st.dev.get(&c)?;
    if let Some(w) = st.starved.get(d) {
        Some(format!("yielding the drive to {w}"))
    } else {
        st.pressed.get(d).map(|w| format!("slowing down for the drive: {w}"))
    }
}

/// For chain status: why installs on this chain's drive are waiting, if they are.
pub fn note(c: u16) -> Option<String> {
    let g = STATE.lock().unwrap();
    note_of(g.as_ref()?, c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tip_chain_that_falls_behind_starves_its_drive_only() {
        let mut at = HashMap::new();
        let mut mv = HashMap::new();
        let t0 = Instant::now();
        // btc at its tip, doge installing on the same drive (1), dgb on another drive (2).
        let rows = [(1u16, "btc", Some(1u64), false, false, 0u32, 100u32), (2, "doge", Some(1), true, false, 0, 0), (3, "dgb", Some(2), false, false, 0, 0)];
        assert!(starved_devs(&rows, &mut at, &mut mv, t0).is_empty());
        // btc falls 7 behind: drive 1 starved; dgb's drive is not.
        let rows = [(1u16, "btc", Some(1u64), false, false, 7u32, 100u32), (2, "doge", Some(1), true, false, 0, 0), (3, "dgb", Some(2), false, false, 0, 0)];
        let s = starved_devs(&rows, &mut at, &mut mv, t0 + Duration::from_secs(60));
        assert_eq!(s.len(), 1);
        assert!(s[&1].contains("btc 7 blocks behind"));
        // Two behind is within the slack.
        let rows = [(1u16, "btc", Some(1u64), false, false, 2u32, 100u32)];
        assert!(starved_devs(&rows, &mut at, &mut mv, t0 + Duration::from_secs(90)).is_empty());
        // A chain never at its tip (still catching up) or paused or in init never starves a drive.
        let mut fresh = HashMap::new();
        let rows = [(4u16, "ltc", Some(1u64), false, false, 500_000u32, 0u32), (5, "pep", Some(1), false, true, 50, 0), (6, "lky", Some(1), true, false, 50, 0)];
        assert!(starved_devs(&rows, &mut fresh, &mut HashMap::new(), t0).is_empty());
        // At its tip long ago: no longer counted.
        let rows = [(1u16, "btc", Some(1u64), false, false, 7u32, 100u32)];
        assert!(starved_devs(&rows, &mut at, &mut mv, t0 + AT_TIP_WITHIN + Duration::from_secs(61)).is_empty());
    }

    #[test]
    fn a_tip_chain_stuck_one_behind_starves_its_drive() {
        // node 2, 2026-11-24: btc's thread starved by doge's build on one disk fetched no headers
        // either, so it looked 1 behind (977,447 of 977,448) for hours while 25 behind in fact.
        let (mut at, mut mv, t0) = (HashMap::new(), HashMap::new(), Instant::now());
        let row = |tip: u32, lag: u32| [(1u16, "btc", Some(1u64), false, false, lag, tip), (2, "doge", Some(1), true, false, 0, 0)];
        assert!(starved_devs(&row(977_447, 0), &mut at, &mut mv, t0).is_empty());
        // A header arrives; its block is still coming: not starved within STUCK.
        assert!(starved_devs(&row(977_447, 1), &mut at, &mut mv, t0 + Duration::from_secs(60)).is_empty());
        assert!(starved_devs(&row(977_447, 1), &mut at, &mut mv, t0 + STUCK - Duration::from_secs(1)).is_empty());
        // Still the same tip at STUCK: starved, saying why.
        let s = starved_devs(&row(977_447, 1), &mut at, &mut mv, t0 + STUCK + Duration::from_secs(5));
        assert!(s[&1].contains("btc 1 block behind with no new block for 10m"), "{s:?}");
        // Hours later still counted (it was "at its tip" by its own headers until STUCK).
        let s = starved_devs(&row(977_447, 1), &mut at, &mut mv, t0 + Duration::from_secs(4 * 3600 + 28 * 60));
        assert!(s[&1].contains("no new block for 4h 28m"), "{s:?}");
        // The block connects: the drive is free again at once.
        assert!(starved_devs(&row(977_448, 0), &mut at, &mut mv, t0 + Duration::from_secs(5 * 3600)).is_empty());
        // A quiet chain (no newer header, tip unchanged for an hour) is not starved: no block was found.
        assert!(starved_devs(&row(977_448, 0), &mut at, &mut mv, t0 + Duration::from_secs(6 * 3600)).is_empty());
        // Every block that comes connects quickly: the tip moves, the clock restarts.
        assert!(starved_devs(&row(977_449, 1), &mut at, &mut mv, t0 + Duration::from_secs(6 * 3600 + 5)).is_empty());
        assert!(starved_devs(&row(977_450, 1), &mut at, &mut mv, t0 + Duration::from_secs(6 * 3600 + 5) + STUCK - Duration::from_secs(1)).is_empty());
    }

    #[test]
    fn lag_is_headers_over_tip() {
        assert_eq!(lag_of(977_313, 977_321), 8);
        assert_eq!(lag_of(977_313, 977_313), 0);
        assert_eq!(lag_of(10, 5), 0);
    }

    #[test]
    fn the_switch() {
        assert!(on_of(None) && on_of(Some("1")));
        assert!(!on_of(Some("0")) && !on_of(Some("off")) && !on_of(Some(" NO ")));
    }

    // Read on node 2 on 2026-11-25 during Dogecoin's init build on the 8 TB disk (sdb).
    const PSI_NODE2: &str = "some avg10=50.72 avg60=54.37 avg300=55.46 total=99674766231\nfull avg10=40.73 avg60=41.22 avg300=43.32 total=83981711604\n";
    const DISKSTATS_NODE2: &str = "   8       0 sda 1594177 378971 224340242 1449420 5408880 3204102 219883640 5406381 0 2591312 8080392 130258 0 215273640 607326 1084888 617263
   8       1 sda1 89 0 6776 29 0 0 0 0 0 26 29 0 0 0 0 0 0
   8       2 sda2 1593885 378971 224324418 1449346 5408880 3204102 219883640 5406381 0 2719872 7463054 130258 0 215273640 607326 0 0
   8      16 sdb 108753678 12768 918645514 2307409247 33297630 165620 966937600 610830555 9 196995697 2923916754 0 0 0 0 56773 5676951
   8      17 sdb1 108753578 12768 918641466 2307408827 33297630 165620 966937600 610830555 9 201912770 2918239383 0 0 0 0 0 0
 252       0 dm-0 1972626 0 224322386 1530060 8613000 0 219883640 9520552 0 2722676 11050612 130258 0 215273640 1068516 0 0
";

    #[test]
    fn parses_pressure() {
        assert_eq!(parse_psi(PSI_NODE2), Some(Psi { some: 50.72, full: 40.73 }));
        // Some old kernels have no "full" line.
        assert_eq!(parse_psi("some avg10=3.10 avg60=1.00 avg300=0.50 total=1\n"), Some(Psi { some: 3.1, full: 0.0 }));
        // Absent, empty, unsupported (a kernel booted with psi=0 reads as an error, never text), junk.
        assert_eq!(parse_psi(""), None);
        assert_eq!(parse_psi("full avg10=1.00\n"), None);
        assert_eq!(parse_psi("some avg10=NaN\n"), None);
        assert_eq!(parse_psi("some avg60=1.0 total=2\n"), None);
    }

    #[test]
    fn finds_own_cgroup() {
        assert_eq!(cgroup_path("0::/user.slice/user-1000.slice/user@1000.service/app.slice/arcaded.service\n"), Some("/user.slice/user-1000.slice/user@1000.service/app.slice/arcaded.service"));
        // cgroup v1 (hybrid) lists controllers first; the v2 line is "0::".
        assert_eq!(cgroup_path("12:blkio:/system.slice\n0::/system.slice/arcaded.service\n"), Some("/system.slice/arcaded.service"));
        assert_eq!(cgroup_path("12:blkio:/system.slice\n"), None);
        assert_eq!(cgroup_path(""), None);
    }

    #[test]
    fn parses_diskstats() {
        let s = parse_diskstats(DISKSTATS_NODE2);
        assert_eq!(s.len(), 6);
        assert_eq!(s[&(8, 16)], DiskStat { inflight: 9, ticks: 196_995_697 });
        assert_eq!(s[&(8, 17)].ticks, 201_912_770);
        assert_eq!(s[&(252, 0)], DiskStat { inflight: 0, ticks: 2_722_676 });
        // Very old kernels' short partition lines, and junk, are left out.
        assert!(parse_diskstats("   8    1 sda1 89 6776 0 0\nnot a line\n").is_empty());
        assert!(parse_diskstats("").is_empty());
    }

    /// glibc's gnu_dev_makedev, to build test numbers.
    fn makedev(major: u64, minor: u64) -> u64 {
        ((major & 0xfff) << 8) | ((major & !0xfff) << 32) | (minor & 0xff) | ((minor & !0xff) << 12)
    }

    #[test]
    fn maps_devices() {
        // MetadataExt::dev values: 8:17 (sdb1), 252:0 (LVM root on node 2), and a large NVMe
        // number (259:300) using the extended bits.
        assert_eq!(split_dev(2065), (8, 17));
        assert_eq!(split_dev(64512), (252, 0));
        assert_eq!(split_dev(makedev(259, 300)), (259, 300));
        assert_eq!(split_dev(makedev(4097, 5)), (4097, 5));
        assert_eq!(makedev(8, 17), 2065);
        assert_eq!(parse_majmin("8:16\n"), Some((8, 16)));
        assert_eq!(parse_majmin("8-16"), None);
        assert_eq!(parse_majmin(""), None);
    }

    #[test]
    fn busy_share() {
        // 4.85 s busy in 5 s: 97%.
        assert_eq!(busy_pct(1_000, 5_850, Duration::from_secs(5)), Some(97.0));
        // The counter can run a little ahead of the wall clock: capped.
        assert_eq!(busy_pct(0, 5_200, Duration::from_secs(5)), Some(100.0));
        assert_eq!(busy_pct(0, 0, Duration::from_secs(5)), Some(0.0));
        // Too short to say, or the counter went back.
        assert_eq!(busy_pct(0, 100, Duration::from_millis(200)), None);
        assert_eq!(busy_pct(5_000, 10, Duration::from_secs(5)), None);
    }

    fn load(busy: f64, some: f64, full: f64) -> Load {
        Load { busy, inflight: 9, psi: Psi { some, full } }
    }

    #[test]
    fn pressure_needs_two_looks_and_lets_go_after_three_calm() {
        let mut h = Heat::default();
        let high = load(97.0, 63.0, 41.0);
        // One hot look: not yet.
        assert!(!step(&mut h, Some(&high)));
        // A dip in between restarts the count.
        assert!(!step(&mut h, Some(&load(97.0, 10.0, 5.0))));
        assert!(!step(&mut h, Some(&high)));
        assert!(step(&mut h, Some(&high)));
        // Between the marks (busy 80, some 30): it stays on.
        for _ in 0..10 {
            assert!(step(&mut h, Some(&load(80.0, 30.0, 0.0))));
        }
        // Under the low marks: off only after LOOKS_OFF looks in a row.
        assert!(step(&mut h, Some(&load(50.0, 30.0, 0.0))));
        assert!(step(&mut h, Some(&load(95.0, 15.0, 5.0))));
        assert!(step(&mut h, Some(&load(80.0, 30.0, 0.0))), "a warm look restarts the calm count");
        assert!(step(&mut h, Some(&load(50.0, 50.0, 50.0))));
        assert!(step(&mut h, Some(&load(50.0, 50.0, 50.0))));
        assert!(!step(&mut h, Some(&load(50.0, 50.0, 50.0))));
        // Off again: between the marks does not turn it back on.
        assert!(!step(&mut h, Some(&load(85.0, 35.0, 15.0))));
        assert!(!step(&mut h, Some(&load(85.0, 35.0, 15.0))));
        // "full" alone can trigger it; busy alone or pressure alone cannot.
        let mut h = Heat::default();
        step(&mut h, Some(&load(92.0, 30.0, 25.0)));
        assert!(step(&mut h, Some(&load(92.0, 30.0, 25.0))));
        let mut h = Heat::default();
        for _ in 0..5 {
            assert!(!step(&mut h, Some(&load(100.0, 5.0, 1.0))));
            assert!(!step(&mut h, Some(&load(40.0, 90.0, 80.0))));
        }
        // No signal clears it at once.
        let mut h = Heat::default();
        step(&mut h, Some(&high));
        assert!(step(&mut h, Some(&high)));
        assert!(!step(&mut h, None));
        assert!(!step(&mut h, Some(&high)));
    }

    #[test]
    fn pressure_counts_only_drives_with_a_tip_chain() {
        let t0 = Instant::now();
        let mut at = HashMap::new();
        let mut mv = HashMap::new();
        let mut heat = HashMap::new();
        // btc at its tip on drive 1 with doge installing; ltc catching up (never at its tip) on
        // drive 2 with dgb installing; pep at its tip but paused on drive 3.
        let rows = [
            (1u16, "btc", Some(1u64), false, false, 0u32, 100u32),
            (2, "doge", Some(1), true, false, 0, 0),
            (3, "ltc", Some(2), false, false, 500_000, 10),
            (4, "dgb", Some(2), true, false, 0, 0),
            (5, "pep", Some(3), false, true, 0, 0),
        ];
        let loads: HashMap<u64, Load> = [(1, load(97.0, 63.0, 41.0)), (2, load(100.0, 63.0, 41.0)), (3, load(100.0, 63.0, 41.0))].into();
        let mut look = |t: Instant, loads: &HashMap<u64, Load>| {
            assert!(starved_devs(&rows, &mut at, &mut mv, t).is_empty());
            pressed_devs(&rows, &at, loads, &mut heat, t)
        };
        assert!(look(t0, &loads).is_empty());
        let p = look(t0 + EVERY, &loads);
        assert_eq!(p.len(), 1, "{p:?}");
        assert_eq!(p[&1], "drive 97% busy (9 in flight), I/O pressure 63% (btc following its tip)");
        // No figures at all (not Linux, hidden by a container): nothing, at once.
        assert!(look(t0 + EVERY * 2, &HashMap::new()).is_empty());
        assert!(look(t0 + EVERY * 3, &loads).is_empty());
        assert!(look(t0 + EVERY * 4, &loads).contains_key(&1));
        // Two tip chains on one drive are both named.
        let rows2 = [(1u16, "btc", Some(1u64), false, false, 0u32, 100u32), (6, "lky", Some(1), false, false, 1, 50)];
        let mut at2 = HashMap::new();
        let mut h2 = HashMap::new();
        starved_devs(&rows2, &mut at2, &mut HashMap::new(), t0);
        pressed_devs(&rows2, &at2, &loads, &mut h2, t0);
        assert_eq!(pressed_devs(&rows2, &at2, &loads, &mut h2, t0 + EVERY)[&1], "drive 97% busy (9 in flight), I/O pressure 63% (btc, lky following their tips)");
        // The tip chain goes into init: the drive's count starts afresh.
        let rows3 = [(1u16, "btc", Some(1u64), true, false, 0u32, 0u32)];
        assert!(pressed_devs(&rows3, &at2, &loads, &mut h2, t0 + EVERY * 2).is_empty());
        assert!(h2.is_empty());
    }

    #[test]
    fn a_pressed_drive_waits_less_than_a_starved_one() {
        let mut st = State::default();
        st.dev.insert(1, 10);
        st.dev.insert(2, 20);
        assert_eq!(limit_of(&st, 1), None);
        assert_eq!(note_of(&st, 1), None);
        st.pressed.insert(10, "drive 97% busy (9 in flight), I/O pressure 63% (btc following its tip)".into());
        assert_eq!(limit_of(&st, 1), Some(PRESS_WAIT));
        assert_eq!(note_of(&st, 1).unwrap(), "slowing down for the drive: drive 97% busy (9 in flight), I/O pressure 63% (btc following its tip)");
        assert_eq!(limit_of(&st, 2), None);
        // Starved too: the full wait, and the note says the stronger reason.
        st.starved.insert(10, "btc 7 blocks behind".into());
        assert_eq!(limit_of(&st, 1), Some(MAX_WAIT));
        assert_eq!(note_of(&st, 1).unwrap(), "yielding the drive to btc 7 blocks behind");
        // A chain whose device is unknown never waits.
        assert_eq!(limit_of(&st, 3), None);
        assert!(PRESS_WAIT < MAX_WAIT);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn reads_this_machine_without_failing() {
        // Whatever this machine has (or lacks), reading never panics; a device that does not
        // exist has no reading.
        let _ = read_psi();
        let mut ticks = HashMap::new();
        let now = Instant::now();
        assert!(read_loads(&[u64::MAX], &mut ticks, now).is_empty());
        assert!(read_loads(&[u64::MAX], &mut ticks, now + EVERY).is_empty());
    }
}
