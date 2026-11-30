//! **Service lanes**: a connection of their own for service frames (`sv` requests and answers, svcmesh.rs) between two
//! arcades that already have a mesh link.
//!
//! Why (2026-11-29, voice turns between a Kiko and the GX10): service frames were queued in `crvia` and sent by the
//! mesh link's loop in its turn of chores, after a run of up to 64 frames read and handled on the same thread. One slow
//! frame or turn held everything behind it: the ThinkPad's link to the GX10 logged "turn took 2-4.5 s" over and over
//! and "frame ac took 10.5 s", and a spoken reply's audio arrived up to 5 s late and in bursts, while the machines
//! themselves answered in about a second. The frames of a voice turn have nothing to do with chain sync, blobs or
//! shares, so they get a lane: a second connection to the same arcade, with a thread that does nothing but pass
//! service frames, so nothing else on the link can hold them.
//!
//! How:
//! - An arcade says `{"t": "sv", "op": "lane"}` on each mesh link: it knows lanes. Arcades without this ignore the op,
//!   and a lane is never dialed to an arcade that didn't say it.
//! - The first service frame for such an arcade dials the lane: the ordinary mesh handshake to the address of the
//!   mesh link (so only where that link is a TCP link of its own and has an address: not through a relay, not a
//!   WebSocket), with `"lane": "sv"` in the auth frame. Either side may dial; whoever has an address does.
//! - The accepting arcade takes a lane only from an arcade it has a mesh link with (the link is where an arcade is
//!   known, counted and capped), at most `MAX_LANES` per arcade.
//! - While a lane is up, `crvia::send` hands service requests and answers to it; with none they go over the mesh link
//!   as before. A frame may so take either way during a change: both ends already put a request's and an answer's
//!   pieces back in order by `seq` (svcmesh.rs).
//! - A lane carries only `sv` `q` and `a` frames and pings. It ends with the mesh link (or when its own connection
//!   does); frames it had not sent go back to the mesh link.

use crate::node::Node;
use arcade_mesh::link::{Frame, Link, LinkError};
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// What a lane's auth frame says.
pub const KIND: &str = "sv";
/// Lanes up with one arcade at most (each side may have dialed one).
const MAX_LANES: usize = 2;
/// Most frames waiting for one arcade's lane: more means it isn't sending.
const MAX_OUT: usize = 4096;
/// Bytes a lane sends before it looks for frames to read again.
const TURN_BYTES: usize = 256 * 1024;
/// After a dial that failed, the next try.
const RETRY: Duration = Duration::from_secs(300);
/// Both ends ping this often; a lane that heard nothing for `SILENT` is dead.
const PING: Duration = Duration::from_secs(15);
const SILENT: Duration = Duration::from_secs(45);
/// How long the loop waits for a frame before it looks at its queue again: while frames are passing, and when idle.
const WAIT_BUSY: Duration = Duration::from_millis(2);
const WAIT_IDLE: Duration = Duration::from_millis(25);
const BUSY_FOR: Duration = Duration::from_secs(3);

#[derive(Default)]
struct Peer {
    /// Its mesh links up now.
    links: usize,
    /// Where its mesh link goes, when a lane can be dialed there.
    addr: Option<String>,
    /// It said it knows lanes.
    takes: bool,
    /// Lanes up, oldest first: the first one sends, all of them read.
    lanes: Vec<u64>,
    out: VecDeque<Frame>,
    dialing: bool,
    tried: Option<Instant>,
}

static PEERS: LazyLock<Mutex<HashMap<String, Peer>>> = LazyLock::new(Default::default);
static NODE: OnceLock<Arc<Node>> = OnceLock::new();
static NEXT: AtomicU64 = AtomicU64::new(1);

fn peers() -> std::sync::MutexGuard<'static, HashMap<String, Peer>> {
    PEERS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Off with ARCADE_SVC_LANE=0 (then nothing is said, dialed or taken).
fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("ARCADE_SVC_LANE").map(|v| v != "0").unwrap_or(true))
}

/// At start: lanes are dialed with this arcade's identity.
pub fn init(node: Arc<Node>) {
    let _ = NODE.set(node);
}

/// What a mesh link to `peer` says first about lanes: that this arcade knows them, and whether it has an address to
/// dial one at (`can`).
pub fn hello(peer: &str) -> Option<Frame> {
    on().then(|| Frame::new(json!({"t": "sv", "op": "lane", "can": peers().get(peer).is_some_and(|p| p.addr.is_some())})))
}

/// A lane can be dialed at a mesh link's address when it is plain `host:port` with a real port (an inbound link's
/// port is the one its arcade listens on, 0 when it doesn't).
fn dialable(addr: &str) -> bool {
    !addr.contains("://") && addr.rsplit_once(':').and_then(|(_, p)| p.parse::<u16>().ok()).is_some_and(|p| p > 0)
}

/// A mesh link to `peer` came up at `addr`; `own`: a TCP link of its own (not relayed, not UDP only).
pub fn link_up(peer: &str, addr: &str, own: bool) {
    let mut all = peers();
    let p = all.entry(peer.to_string()).or_default();
    p.links += 1;
    if own && dialable(addr) {
        p.addr = Some(addr.to_string());
    }
}

/// A mesh link to `peer` went down. With its last one its lanes end too (their loops see it).
pub fn link_down(peer: &str) {
    let mut all = peers();
    if let Some(p) = all.get_mut(peer) {
        p.links = p.links.saturating_sub(1);
        if p.links == 0 && p.lanes.is_empty() && !p.dialing {
            all.remove(peer);
        }
    }
}

/// `peer` said it knows lanes (`can`: it has an address to dial one at). Of the two arcades the one with the lower
/// node id dials the lane at once, so it is up before the first service frame (a voice turn's first request otherwise
/// went the slow way while the lane was dialed); the other one dials at once only when the first said it can't (an
/// arcade that takes no inbound links has no address to give), and otherwise when it has a frame to send and still no
/// lane.
pub fn peer_takes(peer: &str, can: bool) {
    if !on() {
        return;
    }
    let first = !can || NODE.get().is_some_and(|n| n.id_hex().as_str() < peer);
    let dial = {
        let mut all = peers();
        let Some(p) = all.get_mut(peer) else { return };
        p.takes = true;
        if first { may_dial(p) } else { None }
    };
    if let Some(addr) = dial {
        start_dial(peer, addr);
    }
}

/// Whether a lane to this arcade is to be dialed now (then it counts as being dialed): its address.
fn may_dial(p: &mut Peer) -> Option<String> {
    let may = p.takes && p.links > 0 && p.lanes.is_empty() && !p.dialing && p.addr.is_some() && p.tried.is_none_or(|t| t.elapsed() > RETRY);
    if may {
        p.dialing = true;
        p.tried = Some(Instant::now());
    }
    may.then(|| p.addr.clone().unwrap())
}

fn start_dial(peer: &str, addr: String) {
    let Some(node) = NODE.get().cloned() else { return done_dialing(peer) };
    let peer = peer.to_string();
    let name = format!("svc lane {}", &peer[..peer.len().min(6)]);
    if std::thread::Builder::new().name(name).spawn({
        let peer = peer.clone();
        move || dial_lane(&node, &peer, &addr)
    }).is_err() {
        done_dialing(&peer);
    }
}

/// Whether a frame belongs on a lane: a service request's or answer's piece.
fn rides(f: &Frame) -> bool {
    f.kind() == "sv" && matches!(f.head["op"].as_str(), Some("q") | Some("a"))
}

pub enum Sent {
    /// Queued for the lane.
    Lane,
    /// The lane's queue is full: it isn't sending.
    Full,
    /// No lane (or not a lane's frame): the mesh link carries it.
    No,
}

/// Hand `f` to `peer`'s lane when one is up. With none, a first service frame dials one (the frame itself goes over
/// the mesh link).
pub fn send(peer: &str, f: &Frame) -> Sent {
    if !on() || !rides(f) {
        return Sent::No;
    }
    let dial = {
        let mut all = peers();
        let Some(p) = all.get_mut(peer) else { return Sent::No };
        if !p.lanes.is_empty() {
            if p.out.len() >= MAX_OUT {
                return Sent::Full;
            }
            p.out.push_back(f.clone());
            return Sent::Lane;
        }
        may_dial(p)
    };
    if let Some(addr) = dial {
        start_dial(peer, addr);
    }
    Sent::No
}

fn short(id: &str) -> &str {
    &id[..id.len().min(16)]
}

fn dial_lane(node: &Node, peer: &str, addr: &str) {
    let r = Link::dial_lane(addr, crate::meshsvc::NET, &node.identity, KIND);
    let mut link = match r {
        Ok(l) if l.peer_id == peer => l,
        Ok(l) => {
            eprintln!("svc lane: {addr} answered as {}, not {}: no lane", short(&l.peer_id), short(peer));
            done_dialing(peer);
            return;
        }
        Err(e) => {
            eprintln!("svc lane: dial {addr} ({}): {e}; service frames stay on the mesh link, next try in {} min", short(peer), RETRY.as_secs() / 60);
            done_dialing(peer);
            return;
        }
    };
    let Some(id) = add(peer, true) else { return };
    eprintln!("svc lane: up to {addr} ({})", short(peer));
    let r = run(node, &mut link, peer, id);
    remove(peer, id);
    eprintln!("svc lane: to {addr} ({}) ended{}", short(peer), r.err().map(|e| format!(": {e}")).unwrap_or_default());
}

fn done_dialing(peer: &str) {
    if let Some(p) = peers().get_mut(peer) {
        p.dialing = false;
    }
}

/// A connection whose auth frame said `lane: "sv"` (meshsvc's accept): served here, on the caller's thread, until it
/// ends. Taken only from an arcade we have a mesh link with.
pub fn accept(node: &Node, link: &mut Link, ip: &str) {
    let peer = link.peer_id.clone();
    if !on() {
        return;
    }
    let Some(id) = add(&peer, false) else {
        eprintln!("svc lane: from {ip} ({}) not taken (no mesh link with it, or it has {MAX_LANES} lanes already)", short(&peer));
        return;
    };
    eprintln!("svc lane: up from {ip} ({})", short(&peer));
    let r = run(node, link, &peer, id);
    remove(&peer, id);
    eprintln!("svc lane: from {ip} ({}) ended{}", short(&peer), r.err().map(|e| format!(": {e}")).unwrap_or_default());
}

/// A lane to `peer` is up: its id, or None when it can't be kept.
fn add(peer: &str, dialed: bool) -> Option<u64> {
    let mut all = peers();
    let p = all.get_mut(peer)?;
    if dialed {
        p.dialing = false;
    }
    if p.links == 0 || p.lanes.len() >= MAX_LANES {
        return None;
    }
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    p.lanes.push(id);
    Some(id)
}

/// A lane ended. With the last one, what was still queued goes over the mesh link.
fn remove(peer: &str, id: u64) {
    let left: Vec<Frame> = {
        let mut all = peers();
        let Some(p) = all.get_mut(peer) else { return };
        p.lanes.retain(|l| *l != id);
        let left = if p.lanes.is_empty() { p.out.drain(..).collect() } else { Vec::new() };
        if p.links == 0 && p.lanes.is_empty() && !p.dialing {
            all.remove(peer);
        }
        left
    };
    for f in left {
        let _ = crate::crvia::queue(peer, f);
    }
}

/// The frames lane `id` sends now: only the first lane of its arcade sends. `None`: the mesh link is gone.
fn take(peer: &str, id: u64) -> Option<Vec<Frame>> {
    let mut all = peers();
    let p = all.get_mut(peer)?;
    if p.links == 0 {
        return None;
    }
    let mut out = Vec::new();
    if p.lanes.first() == Some(&id) {
        let mut bytes = 0usize;
        while bytes < TURN_BYTES {
            let Some(f) = p.out.pop_front() else { break };
            bytes += f.blob.len() + 256;
            out.push(f);
        }
    }
    Some(out)
}

fn put_back(peer: &str, frames: &[Frame]) {
    if let Some(p) = peers().get_mut(peer) {
        for f in frames.iter().rev() {
            p.out.push_front(f.clone());
        }
    }
}

/// A lane's whole life: send what is queued, read what comes, ping.
fn run(node: &Node, link: &mut Link, peer: &str, id: u64) -> Result<(), LinkError> {
    link.set_read_timeout(Duration::from_secs(5))?;
    let mut heard = Instant::now();
    let mut pinged = Instant::now();
    let mut busy = Instant::now();
    loop {
        let Some(out) = take(peer, id) else { return Ok(()) };
        for (i, f) in out.iter().enumerate() {
            if let Err(e) = link.send(f) {
                put_back(peer, &out[i..]);
                return Err(e);
            }
        }
        if !out.is_empty() {
            busy = Instant::now();
        }
        if pinged.elapsed() > PING {
            link.send(&Frame::new(json!({"t": "ping"})))?;
            pinged = Instant::now();
        }
        let wait = if busy.elapsed() < BUSY_FOR { WAIT_BUSY } else { WAIT_IDLE };
        if !link.ready(wait)? {
            if heard.elapsed() > SILENT {
                return Err(LinkError::Io(std::io::Error::new(std::io::ErrorKind::TimedOut, format!("nothing heard for {} s", SILENT.as_secs()))));
            }
            continue;
        }
        let f = match link.recv() {
            Ok(f) => f,
            Err(LinkError::Io(e)) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
            Err(e) => return Err(e),
        };
        heard = Instant::now();
        match f.kind() {
            "ping" => link.send(&Frame::pong(&f))?,
            "sv" if rides(&f) => {
                busy = Instant::now();
                if !crate::crvia::on_answer(peer, &f) && f.head["op"] == "q" {
                    crate::svcmesh::on_frame(node, peer, &f);
                }
            }
            _ => {}
        }
    }
}

/// For `mesh.overview` and tests: lanes up with `peer`.
pub fn lanes(peer: &str) -> usize {
    peers().get(peer).map_or(0, |p| p.lanes.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sv(op: &str, seq: u64) -> Frame {
        Frame::new(json!({"t": "sv", "op": op, "id": 7, "seq": seq}))
    }

    #[test]
    fn only_request_and_answer_pieces_ride() {
        assert!(rides(&sv("q", 0)) && rides(&sv("a", 3)));
        assert!(!rides(&sv("offer", 0)) && !rides(&sv("lane", 0)));
        assert!(!rides(&Frame::new(json!({"t": "cr", "op": "a", "id": 1}))));
    }

    #[test]
    fn an_address_to_dial() {
        assert!(dialable("192.168.1.30:8421") && dialable("node.example:8421"));
        assert!(!dialable("192.168.1.55:0"), "an arcade that doesn't listen");
        assert!(!dialable("wss://relay.example/mesh") && !dialable("relay:abcd"));
    }

    #[test]
    fn frames_go_to_the_lane_only_while_one_is_up() {
        let peer = "c1".repeat(32);
        assert!(matches!(send(&peer, &sv("a", 0)), Sent::No), "an arcade we have no link with");
        link_up(&peer, "10.0.0.9:0", true);
        assert!(matches!(send(&peer, &sv("a", 0)), Sent::No), "no lane yet (and nowhere to dial one)");
        assert!(add(&peer, false).is_some());
        let second = add(&peer, false).unwrap();
        assert!(add(&peer, false).is_none(), "no more than MAX_LANES");
        assert!(matches!(send(&peer, &sv("a", 0)), Sent::Lane));
        assert!(matches!(send(&peer, &sv("a", 1)), Sent::Lane));
        assert!(matches!(send(&peer, &sv("offer", 0)), Sent::No), "an offer stays on the mesh link");
        // only the first lane sends
        assert!(take(&peer, second).unwrap().is_empty());
        let first = peers().get(&peer).unwrap().lanes[0];
        let out = take(&peer, first).unwrap();
        assert_eq!(out.iter().map(|f| f.head["seq"].as_u64().unwrap()).collect::<Vec<_>>(), vec![0, 1]);
        // unsent frames go back in order
        put_back(&peer, &out[1..]);
        assert!(matches!(send(&peer, &sv("a", 2)), Sent::Lane));
        let out = take(&peer, first).unwrap();
        assert_eq!(out.iter().map(|f| f.head["seq"].as_u64().unwrap()).collect::<Vec<_>>(), vec![1, 2]);
        // the first lane gone: the second one sends
        remove(&peer, first);
        assert!(matches!(send(&peer, &sv("a", 3)), Sent::Lane));
        assert_eq!(take(&peer, second).unwrap().len(), 1);
        // the mesh link gone: the lane's loop is told to end, and nothing is kept
        link_down(&peer);
        assert!(take(&peer, second).is_none());
        remove(&peer, second);
        assert!(peers().get(&peer).is_none());
    }

    #[test]
    fn a_lane_is_not_taken_without_a_mesh_link() {
        let peer = "c2".repeat(32);
        assert!(add(&peer, false).is_none());
        link_up(&peer, "10.0.0.8:8421", true);
        link_down(&peer);
        assert!(add(&peer, false).is_none());
    }

    #[test]
    fn a_full_lane_says_so() {
        let peer = "c3".repeat(32);
        link_up(&peer, "10.0.0.7:8421", true);
        add(&peer, false).unwrap();
        for i in 0..MAX_OUT as u64 {
            assert!(matches!(send(&peer, &sv("a", i)), Sent::Lane));
        }
        assert!(matches!(send(&peer, &sv("a", 0)), Sent::Full));
    }
}
