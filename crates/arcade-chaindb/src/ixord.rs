//! The ord family's index files (docs/INDEXFILES.md §9): the settled, append-only parts of
//! the ord index's tables as kinds I (ids), N (numbers), R (records) and L (block lines),
//! and the readers that answer from them.
//!
//! The ord index itself lives in arcade-ledger (ord.rs); this crate knows its tables only by
//! name, and its records (JSON objects, keys sorted, as serde_json writes them) only as far as
//! a conversion needs: the birth height `h`, the number `n`, whether every piece is located,
//! and the `burned` / `lost` marks a later block adds.
//!
//! Every reader here asks the table first, as before index files. Only when the table misses
//! and the kind is flagged trimmed (`ixf:trim:<tag>`; nothing sets it yet, as for the address
//! kinds) are the files read. So no answer changes while the tables hold every row.

use crate::db::{ChainDb, Rd};
use crate::ixfile::Kind;
use crate::ixset::KindSet;
use crate::schema::*;
use arcade_store::key::{be_u32, be_u64};
use arcade_store::{KeyBuf, ReadTxn, Result, StoreError};
use std::borrow::Cow;

/// The ord index's tables (arcade_ledger::ord; a test there checks the names are the same).
pub const INSC: &str = "ord.v1.insc";
pub const NUM: &str = "ord.v1.num";
pub const IDS: &str = "ord.v1.ids";
pub const BLOCK: &str = "ord.v1.block";
/// The ord indexer's name (its progress is STATE `ix:ord.v1`).
pub const INDEXER: &str = "ord.v1";
/// STATE: a counter changed whenever the ord index's rows are removed or replaced (the index
/// removed, an index copy put in its place). A conversion of an ord kind records it when it
/// starts and switches no reader if it changed.
pub const ORD_EPOCH: &str = "ixf:ord_epoch";

pub(crate) fn ord_epoch<R: Rd>(r: &R, c: u16) -> Result<u32> {
    Ok(r.get(STATE, &k_state(c, ORD_EPOCH))?.filter(|v| v.len() >= 4).map(|v| be_u32(&v, 0)).unwrap_or(0))
}

/// Whether any of `tables` is one an ord kind is converted from.
pub fn is_source(tables: &[String]) -> bool {
    tables.iter().any(|t| [INSC, NUM, IDS, BLOCK].contains(&t.as_str()))
}

/// The ord index's rows are going (or being replaced): its kinds stop answering from files and
/// the epoch moves on, in the same write. Callers clear the chain's cached sets after it.
pub(crate) fn ord_switched(w: &arcade_store::WriteTxn, c: u16) -> Result<()> {
    let e = ord_epoch(w, c)?.wrapping_add(1);
    w.put(STATE, &k_state(c, ORD_EPOCH), &e.to_be_bytes())?;
    // A direct build's rows (crate::ixdirect) go with the tables.
    w.del(STATE, &k_state(c, &crate::ixdirect::direct_state_name(INDEXER)))?;
    for k in Kind::ORD {
        w.del(STATE, &k_state(c, &crate::ixset::marker_name(k)))?;
        w.del(STATE, &k_state(c, &crate::ixset::trimmed_name(k)))?;
    }
    Ok(())
}

// ---------------- records, as far as a conversion reads them ----------------

fn ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\n' | b'\r') {
        i += 1;
    }
    i
}

/// The end of the string starting at `i` (its opening quote).
fn skip_string(b: &[u8], mut i: usize) -> Option<usize> {
    if b.get(i) != Some(&b'"') {
        return None;
    }
    i += 1;
    loop {
        match *b.get(i)? {
            b'"' => return Some(i + 1),
            b'\\' => i += 2,
            _ => i += 1,
        }
    }
}

/// The end of the JSON value starting at `i` (strings, objects and arrays matched; scalars
/// run to the next delimiter).
fn skip_value(b: &[u8], i: usize) -> Option<usize> {
    let i = ws(b, i);
    match *b.get(i)? {
        b'"' => skip_string(b, i),
        open @ (b'{' | b'[') => {
            let close = if open == b'{' { b'}' } else { b']' };
            let mut j = ws(b, i + 1);
            if b.get(j) == Some(&close) {
                return Some(j + 1);
            }
            loop {
                if open == b'{' {
                    j = ws(b, skip_string(b, ws(b, j))?);
                    if b.get(j) != Some(&b':') {
                        return None;
                    }
                    j += 1;
                }
                j = ws(b, skip_value(b, j)?);
                match *b.get(j)? {
                    b',' => j += 1,
                    c if c == close => return Some(j + 1),
                    _ => return None,
                }
            }
        }
        _ => {
            let mut j = i;
            while j < b.len() && !matches!(b[j], b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r') {
                j += 1;
            }
            (j > i).then_some(j)
        }
    }
}

/// A top-level member of a record: its key (without quotes), its value, and where the member
/// starts and ends (key to value).
struct Member<'a> {
    key: &'a [u8],
    value: &'a [u8],
    start: usize,
    end: usize,
}

/// The members of a JSON object, in order (None: not an object).
fn members(b: &[u8]) -> Option<Vec<Member<'_>>> {
    let mut i = ws(b, 0);
    if b.get(i) != Some(&b'{') {
        return None;
    }
    let mut out = Vec::new();
    i = ws(b, i + 1);
    if b.get(i) == Some(&b'}') {
        return (ws(b, i + 1) == b.len()).then_some(out);
    }
    loop {
        let start = i;
        let ke = skip_string(b, i)?;
        let key = &b[i + 1..ke - 1];
        let mut j = ws(b, ke);
        if b.get(j) != Some(&b':') {
            return None;
        }
        j = ws(b, j + 1);
        let ve = skip_value(b, j)?;
        out.push(Member { key, value: &b[j..ve], start, end: ve });
        i = ws(b, ve);
        match *b.get(i)? {
            b',' => i = ws(b, i + 1),
            b'}' => return (ws(b, i + 1) == b.len()).then_some(out),
            _ => return None,
        }
    }
}

fn int(v: &[u8]) -> Option<i128> {
    std::str::from_utf8(v).ok()?.parse().ok()
}

/// What a conversion needs of a record: its birth height, its number, and whether its piece
/// transactions are all named (a record copied from an old arcade names only its first one
/// until the background pass finds the others: such a record still changes).
#[derive(Debug, PartialEq, Eq)]
pub struct RecInfo {
    pub height: u32,
    pub number: i64,
    pub complete: bool,
}

pub fn rec_info(rec: &[u8]) -> Option<RecInfo> {
    let m = members(rec)?;
    let get = |k: &[u8]| m.iter().find(|x| x.key == k).map(|x| x.value);
    let height = u32::try_from(int(get(b"h")?)?).ok()?;
    let number = i64::try_from(int(get(b"n")?)?).ok()?;
    let pieces = get(b"pieces").and_then(int).unwrap_or(1);
    let txs = match get(b"txs") {
        Some(v) if v.first() == Some(&b'[') => {
            let mut n = 0i128;
            let mut j = ws(v, 1);
            if v.get(j) != Some(&b']') {
                loop {
                    j = ws(v, skip_value(v, j)?);
                    n += 1;
                    match *v.get(j)? {
                        b',' => j += 1,
                        b']' => break,
                        _ => return None,
                    }
                }
            }
            n
        }
        _ => 0,
    };
    Some(RecInfo { height, number, complete: txs >= pieces })
}

/// A record as it was at height `at`: without the marks (`burned`, `lost`: the height of the
/// block that burned or lost it) a later block added. The rest of the bytes are the table's
/// own (the members kept, the separators between them), so a record no later block changed
/// comes back as it is, and one a later block marked comes back as the index wrote it before.
pub fn rec_at(rec: &[u8], at: u32) -> Option<Cow<'_, [u8]>> {
    let m = members(rec)?;
    let later = |x: &Member| (x.key == b"burned" || x.key == b"lost") && int(x.value).is_some_and(|h| h > at as i128);
    if !m.iter().any(later) {
        return Some(Cow::Borrowed(rec));
    }
    let kept: Vec<&Member> = m.iter().filter(|x| !later(x)).collect();
    let mut out = Vec::with_capacity(rec.len());
    out.push(b'{');
    for (i, x) in kept.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        out.extend_from_slice(&rec[x.start..x.end]);
    }
    out.push(b'}');
    Some(Cow::Owned(out))
}

/// Blessed numbers rise with the height they were born at (the index numbers inscriptions in
/// block order): per height, the first and last number born there, from the records. N rows
/// (number -> id) get their height from it, without a lookup per row.
pub(crate) struct NumHeights(Vec<(u64, u64, u32)>);

impl NumHeights {
    /// From every record of chain `c` (one scan of `ord.v1.insc`, in short reads).
    pub(crate) fn load(db: &ChainDb, c: u16) -> Result<NumHeights> {
        let mut by_h: std::collections::BTreeMap<u32, (u64, u64)> = Default::default();
        let pre = k_chain(c);
        let mut after: Option<Vec<u8>> = None;
        loop {
            let rows = db.store(c).read(|r| r.scan_after(INSC, &pre, after.as_deref(), 200_000))?;
            for (k, v) in &rows {
                let info = rec_info(v).ok_or_else(|| bad_rec(k))?;
                if info.number < 0 {
                    continue;
                }
                let n = info.number as u64;
                let e = by_h.entry(info.height).or_insert((n, n));
                e.0 = e.0.min(n);
                e.1 = e.1.max(n);
            }
            match rows.last() {
                Some(l) if rows.len() == 200_000 => after = Some(l.0.clone()),
                _ => break,
            }
        }
        let v: Vec<(u64, u64, u32)> = by_h.into_iter().map(|(h, (a, b))| (a, b, h)).collect();
        if v.windows(2).any(|w| w[0].1 >= w[1].0) {
            return Err(StoreError::Other("index files: inscription numbers do not rise with their heights; the ord index cannot be converted".into()));
        }
        Ok(NumHeights(v))
    }

    /// The height number `n` was born at: Ok(None) when it is newer than every record read
    /// (born in a block connected since: not settled), an error when the records skip it.
    pub(crate) fn of(&self, n: u64) -> Result<Option<u32>> {
        let i = self.0.partition_point(|x| x.1 < n);
        match self.0.get(i) {
            Some(x) if x.0 <= n => Ok(Some(x.2)),
            None => Ok(None),
            Some(_) => Err(StoreError::Other(format!("index files: inscription number {n} has no record here: this ord index cannot be converted"))),
        }
    }
}

pub(crate) fn bad_rec(k: &[u8]) -> StoreError {
    StoreError::Other(format!("index files: the ord record {} is not one this build reads", hex::encode(k)))
}

// ---------------- lookups in the files ----------------

fn ord_set_get(set: &KindSet, key: &[u8]) -> Result<Option<Vec<u8>>> {
    for f in &set.files {
        if let Some(r) = f.get(key)? {
            return Ok(Some(r));
        }
    }
    Ok(None)
}

impl KindSet {
    /// I: the number of inscription `iid` (8 bytes, as `ord.v1.ids` holds it).
    pub fn ord_id(&self, iid: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(ord_set_get(self, &iid[..36])?.map(|r| r[40..48].to_vec()))
    }

    /// R: inscription `iid`'s record.
    pub fn ord_record(&self, iid: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(ord_set_get(self, &iid[..36])?.map(|r| r[44..].to_vec()))
    }

    /// N: the id of inscription number `n`. Numbers rise with heights, so only files whose
    /// first number is at or below `n` are asked (their filters turn the others away).
    pub fn ord_num(&self, n: u64) -> Result<Option<Vec<u8>>> {
        let key = n.to_be_bytes();
        for f in self.files.iter().rev().filter(|f| f.first_row_key().is_some_and(|k| k <= &key[..])) {
            if let Some(r) = f.get(&key)? {
                return Ok(Some(r[12..48].to_vec()));
            }
        }
        Ok(None)
    }

    /// N: up to `limit` (number, id) above `after` (from 0 when None), in number order.
    pub fn ord_nums_after(&self, after: Option<u64>, limit: usize) -> Result<Vec<(u64, Vec<u8>)>> {
        let Some(from) = after.map_or(Some(0), |a| a.checked_add(1)) else { return Ok(Vec::new()) };
        let mut out: Vec<(u64, Vec<u8>)> = Vec::new();
        for f in &self.files {
            let mut got = 0usize;
            f.scan_from(&from.to_be_bytes(), |r| {
                out.push((be_u64(r, 0), r[12..48].to_vec()));
                got += 1;
                got < limit
            })?;
        }
        out.sort_unstable_by_key(|x| x.0);
        out.truncate(limit);
        Ok(out)
    }

    /// L: the ord line of height `h` (68 bytes, as `ord.v1.block` holds it).
    pub fn ord_line(&self, h: u32) -> Result<Option<Vec<u8>>> {
        for f in self.files.iter().filter(|f| f.meta.first <= h && h <= f.meta.last) {
            if let Some(r) = f.get(&h.to_be_bytes())? {
                return Ok(Some(r[4..].to_vec()));
            }
        }
        Ok(None)
    }
}

// ---------------- the readers ----------------

/// One snapshot of a chain's ord index: its rows from the tables, and from the files where a
/// table was trimmed of them.
pub struct OrdView<'a> {
    db: &'a ChainDb,
    r: &'a ReadTxn<'a>,
    c: u16,
}

fn key(c: u16, b: &[u8]) -> Vec<u8> {
    KeyBuf::new().u16(c).bytes(b).done()
}

impl<'a> OrdView<'a> {
    /// The read transaction (for the tables that have no files: locations, pending pieces).
    pub fn txn(&self) -> &ReadTxn<'a> {
        self.r
    }

    fn files(&self, kind: Kind) -> Result<Option<std::sync::Arc<KindSet>>> {
        self.db.ix_trimmed(self.r, self.c, kind)
    }

    /// `ord.v1.num`: the id (36 bytes) of inscription number `n`.
    pub fn num(&self, n: u64) -> Result<Option<Vec<u8>>> {
        if let Some(v) = self.r.get(NUM, &KeyBuf::new().u16(self.c).u64(n).done())? {
            return Ok(Some(v));
        }
        match self.files(Kind::OrdNums)? {
            Some(set) => set.ord_num(n),
            None => Ok(None),
        }
    }

    /// `ord.v1.ids`: the number of inscription `iid` (8 bytes).
    pub fn ids(&self, iid: &[u8]) -> Result<Option<Vec<u8>>> {
        if let Some(v) = self.r.get(IDS, &key(self.c, iid))? {
            return Ok(Some(v));
        }
        match self.files(Kind::OrdIds)? {
            Some(set) if iid.len() == 36 => set.ord_id(iid),
            _ => Ok(None),
        }
    }

    /// `ord.v1.insc`: inscription `iid`'s record.
    pub fn insc(&self, iid: &[u8]) -> Result<Option<Vec<u8>>> {
        if let Some(v) = self.r.get(INSC, &key(self.c, iid))? {
            return Ok(Some(v));
        }
        match self.files(Kind::OrdRecs)? {
            Some(set) if iid.len() == 36 => set.ord_record(iid),
            _ => Ok(None),
        }
    }

    /// `ord.v1.block`: the ord line of height `h` (68 bytes).
    pub fn block(&self, h: u32) -> Result<Option<Vec<u8>>> {
        if let Some(v) = self.r.get(BLOCK, &KeyBuf::new().u16(self.c).u32(h).done())? {
            return Ok(Some(v));
        }
        match self.files(Kind::OrdLines)? {
            Some(set) if h <= set.upto => set.ord_line(h),
            _ => Ok(None),
        }
    }

    /// `ord.v1.num` in number order: up to `limit` (number, id) above `after` (from the
    /// first when None).
    pub fn nums_after(&self, after: Option<u64>, limit: usize) -> Result<Vec<(u64, Vec<u8>)>> {
        let pre = KeyBuf::new().u16(self.c).done();
        let ak = after.map(|a| KeyBuf::new().u16(self.c).u64(a).done());
        let table: Vec<(u64, Vec<u8>)> = self.r.scan_after(NUM, &pre, ak.as_deref(), limit)?.into_iter().map(|(k, v)| (be_u64(&k, 2), v)).collect();
        let Some(set) = self.files(Kind::OrdNums)? else { return Ok(table) };
        // Both, in number order; the table's row where both have one.
        let mut all: std::collections::BTreeMap<u64, Vec<u8>> = set.ord_nums_after(after, limit)?.into_iter().collect();
        all.extend(table);
        Ok(all.into_iter().take(limit).collect())
    }
}

impl ChainDb {
    /// Read chain `c`'s ord index in one snapshot ([`OrdView`]).
    pub fn ord_read<T>(&self, c: u16, f: impl FnOnce(&OrdView) -> Result<T>) -> Result<T> {
        self.store(c).read(|r| f(&OrdView { db: self, r, c }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_read_and_settled() {
        let r = br#"{"burned":1500,"ct":"text/plain","h":1200,"n":7,"p":3,"pieces":2,"size":5,"txs":["aa","b,]\"c"]}"#;
        assert_eq!(rec_info(r), Some(RecInfo { height: 1200, number: 7, complete: true }));
        assert_eq!(rec_info(br#"{"h":5,"n":-3,"pieces":3,"txs":["a"]}"#), Some(RecInfo { height: 5, number: -3, complete: false }));
        assert_eq!(rec_info(br#"{"h":5,"n":1,"txs":[]}"#).map(|i| i.complete), Some(false));
        assert!(rec_info(br#"{"h":5}"#).is_none() && rec_info(b"[1]").is_none() && rec_info(br#"{"h":5,"n":1"#).is_none());
        // As at a height: marks of later blocks go, the rest stays byte for byte.
        assert_eq!(&*rec_at(r, 1500).unwrap(), &r[..]);
        assert_eq!(&*rec_at(r, 1499).unwrap(), &br#"{"ct":"text/plain","h":1200,"n":7,"p":3,"pieces":2,"size":5,"txs":["aa","b,]\"c"]}"#[..]);
        let both = br#"{"h":1,"lost":9,"n":0,"burned":3}"#;
        assert_eq!(&*rec_at(both, 2).unwrap(), &br#"{"h":1,"n":0}"#[..]);
        assert_eq!(&*rec_at(both, 5).unwrap(), &br#"{"h":1,"n":0,"burned":3}"#[..]);
        assert_eq!(&*rec_at(br#"{"lost":9}"#, 1).unwrap(), b"{}");
        assert!(matches!(rec_at(br#"{"burned":true,"h":1}"#, 0).unwrap(), Cow::Borrowed(_)), "a mark that is no height stays");
        assert!(rec_at(b"{oops}", 0).is_none());
    }
}
