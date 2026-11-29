//! Undo logging: every index change a block makes is recorded so the block can be
//! disconnected exactly, in one transaction, on a reorg. Tables are recorded by name, so
//! add-on indexes (tags, profiles, ord, ...) are undone the same way as core tables.

use arcade_store::{ReadTxn, Result, StoreError, WriteTxn};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UndoOp {
    /// Plain table key: restore `old` (None = the key did not exist).
    Restore { table: String, key: Vec<u8>, old: Option<Vec<u8>> },
    /// Dup table: this value was added; undo removes it.
    DupAdded { table: String, key: Vec<u8>, val: Vec<u8> },
}

/// Rows held in memory over the store: what a bulk build (crate::ixbulk) has changed since it
/// last wrote, per table in key order (None: the row is gone). A [`Logged`] over an overlay
/// reads through it to the store and writes only to it; [`Overlay::flush`] then writes
/// everything in key order in one write transaction. Writing an index's rows this way, many
/// blocks at a time, dirties each database page once instead of once per block.
#[derive(Default)]
pub struct Overlay {
    tables: RefCell<HashMap<String, BTreeMap<Vec<u8>, Option<Vec<u8>>>>>,
    /// Per tracked table, a filter of every key the store has (or had since tracking began): a
    /// key the filter has not is not in the store, so it is never read there and deleting it
    /// needs no mark. Keys are only ever added, so a false hit costs a read, never a wrong answer.
    present: RefCell<HashMap<String, KeyFilter>>,
    /// The same for scans by a prefix of a fixed length: table -> (length, filter of the
    /// stored keys' prefixes).
    prefixes: RefCell<HashMap<String, (usize, KeyFilter)>>,
    /// Memory the filters may still take (bytes).
    room: Cell<usize>,
    /// Store reads through the overlay that found nothing (filter false hits, rows deleted since).
    misses: Cell<u64>,
    bytes: Cell<usize>,
}

/// The keys a table holds, as split-block bloom filters (8 bits in one 32-byte block per key, 16
/// bits of filter a key: about 0.13 % false hits when full). Never a false "absent"; a false
/// "present" costs one store read. When the newest filter is full a new one twice its size is
/// added while the memory allows (or the largest that fits); past that the largest takes every
/// further key and its false hits grow with them, about 3 % at twice its size, 33 % at four
/// times (no cliff to a store read for every row).
pub struct KeyFilter {
    parts: Vec<FilterPart>,
    /// The memory ran out: every further key goes to the largest filter (`parts[big]`).
    full: bool,
    big: usize,
}

struct FilterPart {
    blocks: Vec<[u32; 8]>,
    cap: u64,
    n: u64,
}

/// The smallest filter: 65,536 keys, 128 KB.
const PART_MIN: u64 = 1 << 16;
const SALT: [u32; 8] = [0x47b6137b, 0x44974d91, 0x8824ad5b, 0xa2b7289d, 0x705495c7, 0x2df1424b, 0x9efc4947, 0x5c6bfb31];

impl FilterPart {
    /// Memory for `cap` keys at 16 bits a key.
    fn bytes(cap: u64) -> usize {
        cap.div_ceil(16).max(1) as usize * 32
    }
    fn new(cap: u64) -> FilterPart {
        FilterPart { blocks: vec![[0u32; 8]; Self::bytes(cap) / 32], cap, n: 0 }
    }
    /// The block (from the hash's high half) and the bit of each of its words (low half).
    fn at(&self, h: u64) -> (usize, [u32; 8]) {
        let b = (((h >> 32) * self.blocks.len() as u64) >> 32) as usize;
        let k = h as u32;
        (b, SALT.map(|s| 1u32 << (k.wrapping_mul(s) >> 27)))
    }
    fn contains(&self, h: u64) -> bool {
        let (b, m) = self.at(h);
        self.blocks[b].iter().zip(m).all(|(w, m)| w & m != 0)
    }
    fn insert(&mut self, h: u64) {
        let (b, m) = self.at(h);
        for (w, m) in self.blocks[b].iter_mut().zip(m) {
            *w |= m;
        }
        self.n += 1;
    }
}

impl KeyFilter {
    /// A filter for about `expect` keys (and half as many more), 3 bytes a key, its memory
    /// taken from `room` (the smallest filter whatever the room).
    pub fn new(expect: u64, room: &Cell<usize>) -> KeyFilter {
        let mut cap = expect.saturating_add(expect / 2).max(PART_MIN);
        while cap > PART_MIN && FilterPart::bytes(cap) > room.get() {
            cap /= 2;
        }
        let cap = cap.max(PART_MIN);
        room.set(room.get().saturating_sub(FilterPart::bytes(cap)));
        KeyFilter { parts: vec![FilterPart::new(cap)], full: false, big: 0 }
    }

    pub fn contains(&self, h: u64) -> bool {
        self.parts.iter().rev().any(|p| p.contains(h))
    }

    /// Whether no key was ever added.
    pub fn is_empty(&self) -> bool {
        self.parts.iter().all(|p| p.n == 0)
    }

    /// Whether the memory ran out (the largest filter takes keys past its size).
    pub fn is_full(&self) -> bool {
        self.full
    }

    /// Memory held (bytes).
    pub fn bytes(&self) -> usize {
        self.parts.iter().map(|p| p.blocks.len() * 32).sum()
    }

    pub fn insert(&mut self, h: u64, room: &Cell<usize>) {
        if self.contains(h) {
            return;
        }
        let last = self.parts.last().unwrap();
        if last.n >= last.cap && !self.full {
            let mut cap = last.cap * 2;
            while cap > PART_MIN && FilterPart::bytes(cap) > room.get() {
                cap /= 2;
            }
            if FilterPart::bytes(cap) <= room.get() {
                room.set(room.get() - FilterPart::bytes(cap));
                self.parts.push(FilterPart::new(cap));
            } else {
                self.full = true;
                self.big = (0..self.parts.len()).max_by_key(|&i| (self.parts[i].cap, usize::MAX - i)).unwrap();
            }
        }
        let i = if self.full { self.big } else { self.parts.len() - 1 };
        self.parts[i].insert(h);
    }
}

/// What a row costs in memory beside its key and value (map node, two allocations).
const ROW_OVERHEAD: usize = 112;

impl Overlay {
    pub fn new() -> Overlay {
        Overlay::default()
    }

    /// The hash the tracking filters hold for a key (or a key's prefix).
    pub fn key_hash(key: &[u8]) -> u64 {
        use std::hash::Hasher;
        let mut h = std::collections::hash_map::DefaultHasher::new();
        h.write(key);
        h.finish()
    }

    /// The memory the tracking filters may take, all tables together (bytes; set before
    /// tracking). Each filter takes its smallest size whatever is left.
    pub fn set_track_room(&self, bytes: usize) {
        self.room.set(bytes);
    }

    /// Track `table`, which holds about `expect` keys this overlay's user could read; the
    /// store's keys are then added with [`Overlay::add_stored`] (none: the store has none).
    pub fn track(&self, table: &str, expect: u64) {
        self.present.borrow_mut().insert(table.to_string(), KeyFilter::new(expect, &self.room));
    }

    /// Track scans of `table` by prefixes of `len` bytes (about `expect` of them).
    pub fn track_prefix(&self, table: &str, len: usize, expect: u64) {
        self.prefixes.borrow_mut().insert(table.to_string(), (len, KeyFilter::new(expect, &self.room)));
    }

    /// The store holds `key` in `table`: its tracking filters (if any) learn it.
    pub fn add_stored(&self, table: &str, key: &[u8]) {
        if let Some(s) = self.present.borrow_mut().get_mut(table) {
            s.insert(Self::key_hash(key), &self.room);
        }
        if let Some((len, s)) = self.prefixes.borrow_mut().get_mut(table) {
            if key.len() >= *len {
                s.insert(Self::key_hash(&key[..*len]), &self.room);
            }
        }
    }

    /// Whether a tracking filter ran out of memory (its false hits grow from here).
    pub fn tracking_full(&self) -> bool {
        self.present.borrow().values().any(|s| s.is_full()) || self.prefixes.borrow().values().any(|s| s.1.is_full())
    }

    /// Memory the tracking filters hold (bytes).
    pub fn tracking_bytes(&self) -> usize {
        self.present.borrow().values().map(|s| s.bytes()).sum::<usize>() + self.prefixes.borrow().values().map(|s| s.1.bytes()).sum::<usize>()
    }

    /// Store reads through the overlay that found nothing, since the last call.
    pub fn take_misses(&self) -> u64 {
        self.misses.replace(0)
    }

    fn missed(&self) {
        self.misses.set(self.misses.get() + 1);
    }

    /// Whether the store may have `key` (false: it certainly has not).
    fn in_store(&self, table: &str, key: &[u8]) -> bool {
        self.present.borrow().get(table).is_none_or(|s| s.contains(Self::key_hash(key)))
    }

    /// Whether the store may have keys under `prefix`.
    fn scan_store(&self, table: &str, prefix: &[u8]) -> bool {
        if self.present.borrow().get(table).is_some_and(|s| s.is_empty()) {
            return false;
        }
        match self.prefixes.borrow().get(table) {
            Some((len, set)) if prefix.len() == *len => set.contains(Self::key_hash(prefix)),
            _ => true,
        }
    }

    /// Memory held, roughly.
    pub fn bytes(&self) -> usize {
        self.bytes.get()
    }

    pub fn is_empty(&self) -> bool {
        self.tables.borrow().values().all(|t| t.is_empty())
    }

    /// The row as the overlay has it: Some(None) when it is gone, None when the store decides.
    fn get(&self, table: &str, key: &[u8]) -> Option<Option<Vec<u8>>> {
        self.tables.borrow().get(table).and_then(|t| t.get(key).cloned())
    }

    fn set(&self, table: &str, key: &[u8], val: Option<&[u8]>) {
        let mut all = self.tables.borrow_mut();
        if !all.contains_key(table) {
            all.insert(table.to_string(), BTreeMap::new());
        }
        let t = all.get_mut(table).unwrap();
        let cost = |v: &Option<Vec<u8>>| key.len() + v.as_ref().map_or(0, |v| v.len()) + ROW_OVERHEAD;
        let mut bytes = self.bytes.get();
        if val.is_none() && !self.in_store(table, key) {
            if let Some(old) = t.remove(key) {
                bytes = bytes.saturating_sub(cost(&old));
            }
        } else {
            let new = val.map(|v| v.to_vec());
            bytes += cost(&new);
            if let Some(old) = t.insert(key.to_vec(), new) {
                bytes = bytes.saturating_sub(cost(&old));
            }
        }
        self.bytes.set(bytes);
    }

    /// The overlay's rows under `prefix`, in key order.
    fn range(&self, table: &str, prefix: &[u8]) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
        match self.tables.borrow().get(table) {
            Some(t) => t.range(prefix.to_vec()..).take_while(|(k, _)| k.starts_with(prefix)).map(|(k, v)| (k.clone(), v.clone())).collect(),
            None => Vec::new(),
        }
    }

    /// Take `table`'s rows out, in key order (a direct build writes them to its own files
    /// instead of the store: crate::ixdirect). Their keys count as stored from here on.
    pub fn take_table(&self, table: &str) -> BTreeMap<Vec<u8>, Option<Vec<u8>>> {
        let rows = self.tables.borrow_mut().remove(table).unwrap_or_default();
        if let Some(s) = self.present.borrow_mut().get_mut(table) {
            for (k, _) in rows.iter().filter(|(_, v)| v.is_some()) {
                s.insert(Self::key_hash(k), &self.room);
            }
        }
        let cost: usize = rows.iter().map(|(k, v)| k.len() + v.as_ref().map_or(0, |v| v.len()) + ROW_OVERHEAD).sum();
        self.bytes.set(self.bytes.get().saturating_sub(cost));
        rows
    }

    /// Write every row to the store, each table in key order, and forget them. Returns rows written.
    pub fn flush(&self, w: &WriteTxn) -> Result<u64> {
        let mut all = self.tables.borrow_mut();
        let mut names: Vec<String> = all.keys().cloned().collect();
        names.sort_unstable();
        let mut n = 0u64;
        let (mut present, mut prefixes) = (self.present.borrow_mut(), self.prefixes.borrow_mut());
        for name in names {
            let (mut keys, mut pre) = (present.get_mut(&name), prefixes.get_mut(&name));
            for (k, v) in std::mem::take(all.get_mut(&name).unwrap()) {
                match v {
                    Some(v) => {
                        w.put(&name, &k, &v)?;
                        if let Some(s) = keys.as_mut() {
                            s.insert(Self::key_hash(&k), &self.room);
                        }
                        if let Some((len, s)) = pre.as_mut() {
                            if k.len() >= *len {
                                s.insert(Self::key_hash(&k[..*len]), &self.room);
                            }
                        }
                    }
                    None => {
                        w.del(&name, &k)?;
                    }
                }
                n += 1;
            }
        }
        all.clear();
        self.bytes.set(0);
        Ok(n)
    }
}

/// Rows an index's settled history holds outside its tables: in index files (crate::ixset, the
/// tables trimmed of them), or in a direct build's run files (crate::ixdirect). A [`Logged`]
/// with one asks it when the table (and the overlay) has no row, so an indexer reads a settled
/// row wherever it lives. It answers None for a table it holds nothing of.
pub trait Below {
    fn get(&self, table: &str, key: &[u8]) -> Result<Option<Vec<u8>>>;
}

enum Under<'a, 'db> {
    Store(&'a WriteTxn<'db>),
    Over(&'a ReadTxn<'db>, &'a Overlay),
}

/// A write transaction view that records the inverse of every change. Over an [`Overlay`]
/// (a bulk build) the changes go to the overlay instead and the store is only read.
pub struct Logged<'a, 'db> {
    under: Under<'a, 'db>,
    ops: RefCell<Vec<UndoOp>>,
    below: Option<&'a dyn Below>,
}

impl<'a, 'db> Logged<'a, 'db> {
    pub fn new(w: &'a WriteTxn<'db>) -> Self {
        Logged { under: Under::Store(w), ops: RefCell::new(Vec::new()), below: None }
    }

    /// A view that reads `r` through `over` and writes to `over` only.
    pub fn over(r: &'a ReadTxn<'db>, over: &'a Overlay) -> Self {
        Logged { under: Under::Over(r, over), ops: RefCell::new(Vec::new()), below: None }
    }

    /// Rows the tables no longer (or do not yet) hold are read from `below`.
    pub fn with_below(mut self, below: Option<&'a dyn Below>) -> Self {
        self.below = below;
        self
    }

    /// The write transaction itself. Only for code that never runs in a bulk build (over an
    /// overlay there is none).
    pub fn w(&self) -> &'a WriteTxn<'db> {
        match self.under {
            Under::Store(w) => w,
            Under::Over(..) => panic!("no write transaction under a bulk build's overlay"),
        }
    }

    pub fn get(&self, table: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let v = match self.under {
            Under::Store(w) => w.get(table, key)?,
            Under::Over(r, o) => match o.get(table, key) {
                Some(v) => return Ok(v),
                None if !o.in_store(table, key) => None,
                None => {
                    let v = r.get(table, key)?;
                    if v.is_none() {
                        o.missed();
                    }
                    v
                }
            },
        };
        match (v, self.below) {
            (None, Some(b)) => b.get(table, key),
            (v, _) => Ok(v),
        }
    }

    pub fn scan(&self, table: &str, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        match self.under {
            Under::Store(w) => w.scan_prefix(table, prefix),
            Under::Over(r, o) => {
                let over = o.range(table, prefix);
                let look = o.scan_store(table, prefix);
                let stored = if look { r.scan_prefix(table, prefix)? } else { Vec::new() };
                if look && stored.is_empty() {
                    o.missed();
                }
                if stored.is_empty() {
                    return Ok(over.into_iter().filter_map(|(k, v)| v.map(|v| (k, v))).collect());
                }
                let mut m: BTreeMap<Vec<u8>, Vec<u8>> = stored.into_iter().collect();
                for (k, v) in over {
                    match v {
                        Some(v) => m.insert(k, v),
                        None => m.remove(&k),
                    };
                }
                Ok(m.into_iter().collect())
            }
        }
    }

    pub fn put(&self, table: &str, key: &[u8], val: &[u8]) -> Result<()> {
        let old = self.get(table, key)?;
        if old.as_deref() == Some(val) {
            return Ok(());
        }
        match self.under {
            Under::Store(w) => w.put(table, key, val)?,
            Under::Over(_, o) => o.set(table, key, Some(val)),
        }
        self.ops.borrow_mut().push(UndoOp::Restore { table: table.into(), key: key.to_vec(), old });
        Ok(())
    }

    pub fn del(&self, table: &str, key: &[u8]) -> Result<()> {
        if let Some(old) = self.get(table, key)? {
            match self.under {
                Under::Store(w) => {
                    w.del(table, key)?;
                }
                Under::Over(_, o) => o.set(table, key, None),
            }
            self.ops.borrow_mut().push(UndoOp::Restore { table: table.into(), key: key.to_vec(), old: Some(old) });
        }
        Ok(())
    }

    /// Add a value to a dup table. The caller guarantees it was not already present.
    pub fn dup_add(&self, table: &str, key: &[u8], val: &[u8]) -> Result<()> {
        self.w().put(table, key, val)?;
        self.ops.borrow_mut().push(UndoOp::DupAdded { table: table.into(), key: key.to_vec(), val: val.to_vec() });
        Ok(())
    }

    /// Changes recorded so far.
    pub fn len(&self) -> usize {
        self.ops.borrow().len()
    }

    /// The (table, key) pairs of the changes recorded since `from` (a [`Logged::len`]).
    pub fn touched_since(&self, from: usize) -> Vec<(String, Vec<u8>)> {
        self.ops
            .borrow()
            .get(from..)
            .unwrap_or(&[])
            .iter()
            .map(|op| match op {
                UndoOp::Restore { table, key, .. } | UndoOp::DupAdded { table, key, .. } => (table.clone(), key.clone()),
            })
            .collect()
    }

    /// Each change recorded since `from` (a [`Logged::len`]), in order: its table, its key and
    /// whether the row was there before the change.
    pub fn each_since(&self, from: usize, mut f: impl FnMut(&str, &[u8], bool)) {
        for op in self.ops.borrow().get(from..).unwrap_or(&[]) {
            match op {
                UndoOp::Restore { table, key, old } => f(table, key, old.is_some()),
                UndoOp::DupAdded { table, key, .. } => f(table, key, false),
            }
        }
    }

    pub fn into_ops(self) -> Vec<UndoOp> {
        self.ops.into_inner()
    }
}

/// Replay a block's undo record backwards.
pub fn apply_undo(w: &WriteTxn, ops: &[UndoOp]) -> Result<()> {
    for op in ops.iter().rev() {
        match op {
            UndoOp::Restore { table, key, old } => match old {
                Some(v) => w.put(table, key, v)?,
                None => {
                    w.del(table, key)?;
                }
            },
            UndoOp::DupAdded { table, key, val } => {
                w.del_dup(table, key, val)?;
            }
        }
    }
    Ok(())
}

fn field(o: &mut Vec<u8>, b: &[u8]) {
    o.extend_from_slice(&(b.len() as u32).to_le_bytes());
    o.extend_from_slice(b);
}

pub fn encode(ops: &[UndoOp]) -> Vec<u8> {
    let mut o = Vec::new();
    o.extend_from_slice(&(ops.len() as u32).to_le_bytes());
    for op in ops {
        match op {
            UndoOp::Restore { table, key, old } => {
                o.push(if old.is_some() { 1 } else { 0 });
                o.push(table.len() as u8);
                o.extend_from_slice(table.as_bytes());
                field(&mut o, key);
                if let Some(v) = old {
                    field(&mut o, v);
                }
            }
            UndoOp::DupAdded { table, key, val } => {
                o.push(2);
                o.push(table.len() as u8);
                o.extend_from_slice(table.as_bytes());
                field(&mut o, key);
                field(&mut o, val);
            }
        }
    }
    o
}

pub fn decode(b: &[u8]) -> Result<Vec<UndoOp>> {
    let bad = || StoreError::Corrupt { table: "core.v1.undo", why: "truncated undo record" };
    let mut pos = 0usize;
    let mut take = |n: usize| -> Result<&[u8]> {
        let s = b.get(pos..pos + n).ok_or_else(bad)?;
        pos += n;
        Ok(s)
    };
    let n = u32::from_le_bytes(take(4)?.try_into().unwrap()) as usize;
    let mut ops = Vec::with_capacity(n);
    for _ in 0..n {
        let kind = take(1)?[0];
        let tl = take(1)?[0] as usize;
        let table = String::from_utf8(take(tl)?.to_vec()).map_err(|_| bad())?;
        let klen = u32::from_le_bytes(take(4)?.try_into().unwrap()) as usize;
        let key = take(klen)?.to_vec();
        let mut val = || -> Result<Vec<u8>> {
            let l = u32::from_le_bytes(take(4)?.try_into().unwrap()) as usize;
            Ok(take(l)?.to_vec())
        };
        ops.push(match kind {
            0 => UndoOp::Restore { table, key, old: None },
            1 => UndoOp::Restore { table, key, old: Some(val()?) },
            2 => UndoOp::DupAdded { table, key, val: val()? },
            _ => return Err(bad()),
        });
    }
    Ok(ops)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let ops = vec![
            UndoOp::Restore { table: "core.v2.outputs".into(), key: vec![1, 2], old: None },
            UndoOp::Restore { table: "ledger.v1.tag".into(), key: vec![9], old: Some(vec![7, 7, 7]) },
            UndoOp::DupAdded { table: "core.v1.txs".into(), key: vec![5], val: vec![6] },
        ];
        assert_eq!(decode(&encode(&ops)).unwrap(), ops);
        assert!(decode(&encode(&ops)[..10]).is_err());
    }

    /// The key filter never says a stored key is absent; its false hits stay low with room (a
    /// fraction of a percent a filter), and grow with the overload (no cliff) when it is gone.
    #[test]
    fn key_filter_has_no_false_absent_and_few_false_hits() {
        let h = |i: u64| Overlay::key_hash(&i.to_be_bytes());
        // (room, keys expected, most false hits): from the smallest filter up (five of them), sized
        // at the start, and in 1 MB (filters for 512 Ki keys, the largest then takes twice its size).
        for (room, expect, max_fp) in [(64usize << 20, 0u64, 0.012), (64 << 20, 1_000_000, 0.004), (1 << 20, 0, 0.2)] {
            let room = Cell::new(room);
            let mut f = KeyFilter::new(expect, &room);
            assert!(f.is_empty());
            let n = 1_000_000u64;
            for i in 0..n {
                f.insert(h(i), &room);
            }
            assert!(!f.is_empty());
            assert!((0..n).all(|i| f.contains(h(i))), "a stored key reads as absent");
            let fp = (n..2 * n).filter(|&i| f.contains(h(i))).count() as f64 / n as f64;
            assert!(fp < max_fp, "false hits {fp} (room {}, full {})", room.get(), f.is_full());
            let tight = max_fp > 0.1;
            assert_eq!(f.is_full(), tight, "room left {}", room.get());
            assert!(f.bytes() <= if tight { 1 << 20 } else { 8 << 20 }, "{} bytes for a million keys", f.bytes());
        }
    }
}
