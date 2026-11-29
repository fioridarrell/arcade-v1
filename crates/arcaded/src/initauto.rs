//! Init or plain, picked for a new install that doesn't say (docs/INITSYNC.md, "The default").
//!
//! Init's build is strongest on a drive with quick random reads and weakest on a slow spinning
//! disk with a big chain whose coin set doesn't fit in the memory it may use: then the coin
//! derivation does one random read per spent coin, on the disk. So the choice reads a quick
//! probe of the drive the chain will go on (crate::diskprobe), the chain's size for the mode
//! (as arcades report it, crate::sizes), and the coin memory (ARCADE_INIT_COINS_MB, at most
//! three quarters of MemTotal), and goes down RULES: the first that applies decides.
//!
//! **Provisional** (2026-11-25): init everywhere except where the evidence so far says init's
//! build would be mostly random reads on a slow disk. More A/B runs are coming; retune the
//! constants and the table here. An explicit `init: true/false` and ARCADE_INIT_DEFAULT=0 work
//! as before; ARCADE_INIT_AUTO=0 brings back the fixed default (init wherever `check` allows).

use crate::diskprobe::Probe;
use crate::node::Node;
use serde_json::{json, Value};
use std::path::PathBuf;

/// Random 4 KiB reads a second (one at a time, cache bypassed) under which a drive counts as
/// HDD-class. Measured by the probe (2026-11-25): a busy 8 TB 5,400 rpm-class HDD 17–27/s; a
/// SATA SSD under LVM ~10,200/s; an NVMe SSD ~19,000/s. An idle 7,200 rpm disk manages ~100–250
/// (half a turn is 4.2 ms); network storage on a VPS typically ~1,000 or more. 400 sits between.
pub const SLOW_READS_PER_S: f64 = 400.0;

/// From this size (headers + blocks + coins for the mode, as arcades report it) a chain counts
/// as large. Pepecoin (~16 GB) installs about as fast with init as plain even before the speed
/// fixes on a SATA SSD (0.79x, then 1.0–1.11x); Dogecoin (~180 GB) on a busy shared HDD spent
/// 17 h 46 m on init's tx-index pass alone (~4–5 h on an SSD).
pub const LARGE_CHAIN_BYTES: u64 = 64 << 30;

/// The coin set is taken as 1/COINS_SHARE of the chain's bytes: what the build itself uses to
/// decide whether the coin derivation fits in memory (crate::initsync::coins_in_memory).
pub const COINS_SHARE: u64 = crate::initsync::COINS_SHARE;

/// Whether the automatic choice is on (ARCADE_INIT_AUTO, default on; 0, off, no or false: the
/// fixed default, init wherever the chain allows it).
pub fn on() -> bool {
    on_of(std::env::var("ARCADE_INIT_AUTO").ok().as_deref())
}

fn on_of(v: Option<&str>) -> bool {
    !matches!(v.map(|s| s.trim().to_ascii_lowercase()).as_deref(), Some("0" | "off" | "no" | "false"))
}

/// What the choice is made from.
#[derive(Clone, Debug)]
pub struct Facts {
    /// `crate::initsync::check` for the chain and mode.
    pub allowed: Result<(), String>,
    /// The drive's probe; None while not measured.
    pub probe: Option<Probe>,
    /// The chain's reported size for the mode; None when no arcade reports it.
    pub chain_bytes: Option<u64>,
    /// The coin derivation's memory (crate::initsync::coins_budget).
    pub budget: u64,
    /// MemTotal.
    pub mem_total: Option<u64>,
    /// Whether the build matches spends to coins with the sorted join (crate::initjoin in
    /// arcade-chaindb) when the coin set is over its memory: sequential reads, so a slow drive
    /// no longer pays a random read per input (ARCADE_INIT_JOIN=0 turns it off).
    pub join: bool,
}

/// The choice: init or plain, which rule, why (one sentence), and what it was made from.
#[derive(Clone, Debug, PartialEq)]
pub struct Decision {
    pub init: bool,
    pub rule: &'static str,
    pub why: String,
    /// `init_auto` in chains.add's answer and chains.list: choice, rule, why, the probe, sizes.
    pub detail: Value,
}

/// Whether a probe says HDD-class: a spinning disk (on a real machine), or measured random
/// reads under SLOW_READS_PER_S. None: neither could be told.
pub fn slow(p: &Probe) -> Option<bool> {
    match (p.rotational, p.reads_per_s) {
        (Some(true), _) => Some(true),
        (_, Some(r)) => Some(r < SLOW_READS_PER_S),
        (Some(false), None) => Some(false),
        (None, None) => None,
    }
}

/// The class a probe gives, for people: "hdd", "ssd" or "unknown".
pub fn class(p: &Probe) -> &'static str {
    match slow(p) {
        Some(true) => "hdd",
        Some(false) => "ssd",
        None => "unknown",
    }
}

/// What the rules look at, worked out once from the facts.
struct Seen<'a> {
    refused: Option<&'a str>,
    slow: Option<bool>,
    /// "27 random reads/s on sdb, a spinning disk".
    drive: String,
    chain: Option<u64>,
    coins: Option<u64>,
    budget: u64,
    /// The most ARCADE_INIT_COINS_MB can give here (three quarters of MemTotal).
    could: Option<u64>,
    join: bool,
}

/// One row of the policy: when it applies, the choice, and the reason given.
struct Rule {
    name: &'static str,
    when: fn(&Seen) -> bool,
    init: bool,
    why: fn(&Seen) -> String,
}

/// The policy, first match wins; the last always applies. Retune here.
const RULES: &[Rule] = &[
    Rule { name: "not_allowed", when: |s| s.refused.is_some(), init: false, why: |s| s.refused.unwrap_or_default().to_string() },
    Rule {
        name: "drive_unknown",
        when: |s| s.slow.is_none(),
        init: true,
        why: |s| format!("init: the drive isn't measured yet or couldn't be ({}), so the default stands", s.drive),
    },
    Rule { name: "fast_drive", when: |s| s.slow == Some(false), init: true, why: |s| format!("init: an SSD-class drive ({})", s.drive) },
    Rule {
        name: "size_unknown",
        when: |s| s.chain.is_none(),
        init: true,
        why: |s| format!("init: a slow drive ({}), but no arcade reports the chain's size yet", s.drive),
    },
    Rule {
        name: "small_chain",
        when: |s| s.chain.is_some_and(|c| c < LARGE_CHAIN_BYTES),
        init: true,
        why: |s| format!("init: a slow drive ({}), but a small chain ({}, under {})", s.drive, gb(s.chain.unwrap_or(0)), gb(LARGE_CHAIN_BYTES)),
    },
    Rule {
        name: "coins_in_memory",
        when: |s| s.chain.is_some_and(|c| crate::initsync::coins_in_memory(c, s.budget)),
        init: true,
        why: |s| {
            format!(
                "init: a slow drive ({}) and a large chain ({}), but its coin set (~{}) fits the coin memory ({}, ARCADE_INIT_COINS_MB), so it is worked out in memory",
                s.drive,
                gb(s.chain.unwrap_or(0)),
                gb(s.coins.unwrap_or(0)),
                gb(s.budget)
            )
        },
    },
    Rule {
        name: "sorted_join",
        when: |s| s.join,
        init: true,
        why: |s| {
            format!(
                "init: a slow drive ({}), a large chain ({}) and a coin set (~{}) over the coin memory ({}, ARCADE_INIT_COINS_MB), but the build matches spends to coins with sorted files (sequential reads, no random read per input)",
                s.drive,
                gb(s.chain.unwrap_or(0)),
                gb(s.coins.unwrap_or(0)),
                gb(s.budget)
            )
        },
    },
    Rule {
        name: "slow_drive_large_chain",
        when: |_| true,
        init: false,
        why: |s| {
            let coins = s.coins.unwrap_or(0);
            let more = match s.could {
                Some(c) if coins <= c => format!(", or ARCADE_INIT_COINS_MB={} (this machine's memory can hold it)", (coins >> 20) * 11 / 10 + 1),
                _ => String::new(),
            };
            format!(
                "plain (provisional): a slow drive ({}), a large chain ({}) and a coin set (~{}) over the coin memory ({}, ARCADE_INIT_COINS_MB): init's build would be mostly random reads there (the sorted join is off: ARCADE_INIT_JOIN=0). For init: put the chain on an SSD{more}, or add it with init",
                s.drive,
                gb(s.chain.unwrap_or(0)),
                gb(coins),
                gb(s.budget)
            )
        },
    },
];

/// Bytes as GB for people ("16 GB", "5.6 GB").
fn gb(b: u64) -> String {
    let g = b as f64 / (1u64 << 30) as f64;
    if g >= 10.0 { format!("{g:.0} GB") } else { format!("{g:.1} GB") }
}

/// The drive as the reasons name it.
fn drive_words(p: Option<&Probe>) -> String {
    let Some(p) = p else { return "not measured".into() };
    let mut w = vec![];
    if let Some(r) = p.reads_per_s {
        w.push(format!("{r:.0} random reads/s"));
    }
    match (p.rotational, p.disk.as_deref()) {
        (Some(true), Some(d)) => w.push(format!("{d} spins")),
        (Some(true), None) => w.push("a spinning disk".into()),
        (_, Some(d)) if w.is_empty() || p.rotational == Some(false) => w.push(format!("on {d}")),
        _ => {}
    }
    if w.is_empty() {
        p.note.clone().unwrap_or_else(|| "nothing measured".into())
    } else {
        w.join(", ")
    }
}

/// The policy: init or plain for `f`, with the rule and the reason. Pure.
pub fn decide(f: &Facts) -> Decision {
    let s = Seen {
        refused: f.allowed.as_ref().err().map(String::as_str),
        slow: f.probe.as_ref().and_then(slow),
        drive: drive_words(f.probe.as_ref()),
        chain: f.chain_bytes,
        coins: f.chain_bytes.map(|c| c / COINS_SHARE),
        budget: f.budget,
        could: f.mem_total.map(|m| (m / 4 * 3).min(crate::initsync::COINS_MB_MAX << 20)),
        join: f.join,
    };
    let r = RULES.iter().find(|r| (r.when)(&s)).unwrap_or(&RULES[RULES.len() - 1]);
    let why = (r.why)(&s);
    let detail = json!({
        "choice": if r.init { "init" } else { "plain" }, "rule": r.name, "why": why, "provisional": true,
        "probe": f.probe.as_ref().map(Probe::to_json), "drive_class": f.probe.as_ref().map(class).unwrap_or("unknown"),
        "chain_bytes": f.chain_bytes, "coins_bytes": s.coins, "coins_budget": f.budget, "mem_total": f.mem_total,
        "slow_reads_per_s": SLOW_READS_PER_S, "large_chain_bytes": LARGE_CHAIN_BYTES,
    });
    Decision { init: r.init, rule: r.name, why, detail }
}

/// The folder a chain on drive `id` goes in ("" or "home": this arcade's own; else a mount
/// point from chains.drives). Err for a drive chains.drives doesn't list: the probe writes a
/// test file there, so never in a folder picked freely.
pub fn dir_for(node: &Node, id: &str) -> Result<PathBuf, String> {
    // This arcade's own drive: the folder chains.drives names for it, without listing the drives
    // (chains.list asks this for every chain).
    if id.is_empty() || id == "home" {
        return Ok(node.home.join("chains"));
    }
    let list = crate::chaindrive::drives(node);
    let d = list.as_array().and_then(|a| a.iter().find(|d| d["id"] == id)).ok_or_else(|| format!("{id} is not a drive this arcade can use (see  arcade chain drives)"))?;
    Ok(PathBuf::from(d["path"].as_str().unwrap_or_default()))
}

/// The facts for a new install of `p` in `mode` on drive `drive`. `measure`: probe the drive
/// now if it isn't yet (chains.add, chains.plan: up to ~3 s once per drive); else only the kept
/// probe, with one started in the background (chains.list stays quick).
pub fn facts(node: &Node, p: &arcade_chain::params::ChainParams, mode: &str, drive: &str, measure: bool) -> Facts {
    let allowed = crate::initsync::check(p, mode);
    let probe = match (allowed.is_ok(), dir_for(node, drive)) {
        (true, Ok(dir)) if measure => Some(crate::diskprobe::probe(&dir, false)),
        (true, Ok(dir)) => {
            let kept = crate::diskprobe::cached(&dir);
            if kept.is_none() {
                crate::diskprobe::probe_soon(&dir);
            }
            kept
        }
        _ => None,
    };
    Facts {
        allowed,
        probe,
        chain_bytes: crate::sizes::for_chain(node, p.key)["modes"][mode].as_u64(),
        budget: crate::initsync::coins_budget() as u64,
        mem_total: crate::initsync::mem_total(),
        join: node.chain.init_join_on() && node.chain.init_one_pass_on(),
    }
}

/// chains.probe: the probe of drive `id` (kept, or measured now; `fresh`: again), and its class.
pub fn probe_answer(node: &Node, id: &str, fresh: bool) -> Result<Value, String> {
    let dir = dir_for(node, id)?;
    let p = crate::diskprobe::probe(&dir, fresh);
    Ok(json!({
        "drive": if id.is_empty() { "home" } else { id }, "dir": dir.display().to_string(), "class": class(&p), "probe": p.to_json(),
        "slow_reads_per_s": SLOW_READS_PER_S, "auto": on(),
    }))
}

/// The automatic choice for chains.add, chains.plan and chains.list, or None when it is off
/// (ARCADE_INIT_AUTO=0).
pub fn auto(node: &Node, p: &arcade_chain::params::ChainParams, mode: &str, drive: &str, measure: bool) -> Option<Decision> {
    on().then(|| decide(&facts(node, p, mode, drive, measure)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1 << 30;

    fn probe(rot: Option<bool>, reads: Option<f64>) -> Probe {
        Probe { disk: Some("sdb".into()), rotational: rot, reads_per_s: reads, ..Default::default() }
    }

    fn facts(probe: Option<Probe>, chain_gb: Option<u64>, budget_mb: u64, mem_gb: u64) -> Facts {
        Facts { allowed: Ok(()), probe, chain_bytes: chain_gb.map(|g| g * GB), budget: budget_mb << 20, mem_total: Some(mem_gb * GB), join: false }
    }

    /// The table, row by row: the measured cases and the edges.
    #[test]
    fn the_policy_table() {
        let hdd = || Some(probe(Some(true), Some(27.0)));
        let ssd = || Some(probe(Some(false), Some(10_237.0)));
        // (case, facts, init?, rule)
        let cases: Vec<(&str, Facts, bool, &str)> = vec![
            ("refused chain", Facts { allowed: Err("Kotia has proof-of-stake blocks".into()), ..facts(ssd(), Some(10), 4096, 16) }, false, "not_allowed"),
            ("no probe yet", facts(None, Some(180), 4096, 8), true, "drive_unknown"),
            ("probe found nothing", facts(Some(Probe { note: Some("can't write".into()), ..Default::default() }), Some(180), 4096, 8), true, "drive_unknown"),
            ("SATA SSD, Dogecoin, 8 GB", facts(ssd(), Some(180), 4096, 8), true, "fast_drive"),
            ("NVMe, Bitcoin", facts(Some(probe(Some(false), Some(19_000.0))), Some(720), 4096, 8), true, "fast_drive"),
            ("VPS: flag unknown, reads quick", facts(Some(probe(None, Some(1_500.0))), Some(180), 4096, 24), true, "fast_drive"),
            ("VPS: flag unknown, reads slow", facts(Some(probe(None, Some(150.0))), Some(180), 4096, 24), false, "slow_drive_large_chain"),
            ("HDD, size unknown", facts(hdd(), None, 4096, 8), true, "size_unknown"),
            ("HDD, Pepecoin 16 GB", facts(hdd(), Some(16), 4096, 8), true, "small_chain"),
            ("HDD, just under large", facts(hdd(), Some(63), 0, 8), true, "small_chain"),
            ("HDD, Dogecoin, coins in memory", facts(hdd(), Some(180), 8000, 32), true, "coins_in_memory"),
            ("HDD, Dogecoin, default memory", facts(hdd(), Some(180), 4096, 46), false, "slow_drive_large_chain"),
            ("HDD that measures quick (its cache): the flag decides", facts(Some(probe(Some(true), Some(5_000.0))), Some(180), 4096, 8), false, "slow_drive_large_chain"),
            ("only the flag: spinning", facts(Some(probe(Some(true), None)), Some(720), 4096, 8), false, "slow_drive_large_chain"),
            ("only the flag: SSD", facts(Some(probe(Some(false), None)), Some(720), 4096, 8), true, "fast_drive"),
            ("HDD, Dogecoin, default memory, sorted join on", Facts { join: true, ..facts(hdd(), Some(180), 4096, 46) }, true, "sorted_join"),
            ("HDD, Bitcoin, sorted join on", Facts { join: true, ..facts(hdd(), Some(720), 4096, 8) }, true, "sorted_join"),
            ("sorted join on, small chain: still small_chain", Facts { join: true, ..facts(hdd(), Some(16), 4096, 8) }, true, "small_chain"),
        ];
        for (name, f, init, rule) in cases {
            let d = decide(&f);
            assert_eq!((d.init, d.rule), (init, rule), "{name}: {}", d.why);
            assert_eq!(d.detail["choice"], if init { "init" } else { "plain" });
            assert_eq!(d.detail["rule"], rule);
            assert!(!d.why.is_empty() && d.detail["why"] == d.why.as_str());
        }
    }

    #[test]
    fn the_reasons_say_what_to_change() {
        // Node-2-like: 46 GB, default budget: the coin set (~5.6 GB) could be held.
        let d = decide(&facts(Some(probe(Some(true), Some(27.0))), Some(180), 4096, 46));
        assert!(d.why.starts_with("plain (provisional)") && d.why.contains("27 random reads/s, sdb spins"), "{}", d.why);
        assert!(d.why.contains("ARCADE_INIT_COINS_MB=6337"), "{}", d.why);
        // A small machine can't: no such hint.
        let d = decide(&facts(Some(probe(Some(true), Some(27.0))), Some(720), 4096, 8));
        assert!(!d.why.contains("ARCADE_INIT_COINS_MB=") && d.why.contains("SSD"), "{}", d.why);
        let d = decide(&facts(Some(probe(Some(false), Some(10_237.0))), Some(180), 4096, 8));
        assert!(d.why.contains("SSD-class") && d.why.contains("10237 random reads/s"), "{}", d.why);
        assert_eq!(d.detail["drive_class"], "ssd");
        assert_eq!(d.detail["coins_bytes"], 180 * GB / 32);
        let d = decide(&facts(Some(probe(Some(true), Some(27.0))), Some(16), 4096, 8));
        assert!(d.why.contains("16 GB, under 64 GB"), "{}", d.why);
    }

    #[test]
    fn slow_and_class() {
        assert_eq!(slow(&probe(None, None)), None);
        assert_eq!(slow(&probe(None, Some(399.0))), Some(true));
        assert_eq!(slow(&probe(None, Some(400.0))), Some(false));
        assert_eq!(slow(&probe(Some(false), Some(100.0))), Some(true), "an SSD that measures slow right now counts as slow");
        assert_eq!(slow(&probe(Some(true), Some(9_000.0))), Some(true));
        assert_eq!(class(&probe(Some(false), None)), "ssd");
        assert_eq!(class(&probe(Some(true), None)), "hdd");
        assert_eq!(class(&probe(None, None)), "unknown");
    }

    #[test]
    fn the_switch() {
        assert!(on_of(None) && on_of(Some("1")) && on_of(Some("yes")));
        for v in ["0", "off", "No", " false "] {
            assert!(!on_of(Some(v)), "{v}");
        }
    }

    #[test]
    fn gb_reads_well() {
        assert_eq!(gb(16 * GB), "16 GB");
        assert_eq!(gb(5 * GB + GB / 2), "5.5 GB");
        assert_eq!(gb(0), "0.0 GB");
    }
}
