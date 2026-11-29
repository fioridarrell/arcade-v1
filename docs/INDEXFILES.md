# Index files: settled address and tx index rows in compressed files

Status: **part 1 built** (branch `team/index-files`): the file format, writer and reader, era merge, conversion from today's tables, and readers that use the files below a per-chain marker. Nothing changes for a chain until its operator converts it. Not built yet: see §7. The ord family's kinds (inscription ids, numbers, records, block lines): §9. **Written during the install** (branch `team/ixdirect`, 2026-11-27): a new address build and a bulk ord build write their settled rows straight into the files instead of the tables: §10.

Code: `crates/arcade-chaindb/src/ixfile.rs` (format), `ixset.rs` (a chain's files, the marker, what the readers ask), `ixconv.rs` (conversion), the readers in `db.rs`, tests in `ixfile.rs` and `src/tests/ix.rs`, a hand tool in `examples/ixfiles.rs`.

## 1. Why

The address tables (`core.v2.script_hist`, `core.v2.spends`) and the tx index (`core.v1.txs`) are almost entirely history that never changes, kept uncompressed in B-trees built for random inserts. On Bitcoin they are an estimated 0.7–0.95 TB. The same rows, sorted, cut into blocks and compressed by column, take roughly a sixth of that (§6), and a file of them is the same bytes on every arcade, so it can later be shared and checked by a hash.

## 2. The format (version 3)

One file holds the rows of one **kind** for one span of heights: a **range** or an **era** (ten ranges merged). A file is written once and never changed.

**Layout per chain** (`ixconv::Layout::for_chain`): a range is about the same stretch of time on every chain (about ten weeks, 10,000 Bitcoin blocks), so a lookup opens about as many files whatever the block interval:

| Chains | Block interval | Range | Era | Eras at late-2026 heights |
|---|---|---|---|---|
| btc (and any chain not listed) | 10 min | 10,000 | 100,000 | 9 |
| wjk | 2 min | 50,000 | 500,000 | |
| ltc, ltctest | 2.5 min | 40,000 | 400,000 | 8 |
| doge, pep, peptest, lky, flop, shic, bel, jkc, kot | 1 min | 100,000 | 1,000,000 | doge 6, pep 1 |
| dgb, dgbtest | 15 s | 400,000 | 4,000,000 | dgb 6 (not 245 at Bitcoin's layout) |

The layout is pinned in every file's header, so files cut another way never share an id, and a reader refuses files not cut by the chain's own layout, or not a whole range or era on its own boundary. Changing a chain's layout cuts other files: a new format version.

    header   80 bytes
             magic "ARCIXF\r\n" (8) | format u16 (3) | kind u8 | 0 | chain number u16 |
             row size u16 | key size u16 | rules version u16 | rows per block u32 |
             first height u32 | last height u32 | hash of the block at the last height (32) |
             range length u32 | ranges per era u32 | 0 (8)
    blocks   a fixed number of rows each, the last one shorter
             filter: 10 bits a row (fixed per kind), uncompressed
             per column: raw length u32 | stored length u32 | one zstd frame
             (a column of only zero bytes is stored as no bytes: stored length 0)
    footer   per block: first key | file offset u64 | sha256 of the block's canonical rows |
             sha256 of the block's filter
    trailer  rows u64 | blocks u32 | footer offset u64 | file id (32) | checksum (32) | "ARCIXEND"

All integers are big-endian. File name: `<kind>-<first height, 8 digits>-<last height, 8 digits>.ixf` in `<chain directory>/index/`.

- **Rules version** (`ixfile::RULES`, 1): what the rows mean beyond their byte layout (which outputs and inputs count as an address's, the script id, what is unspendable, what a position counts). Changing that changes the rows, so it is a new rules version even when the format stays; a reader refuses another version's files. Format 3 = format 2 plus the layout and the rules version in a longer header (version 2 files are refused: convert again).
- **Amounts** (H): one transaction's received or spent for one address, so never above the chain's `MAX_MONEY`, which consensus caps a transaction's outputs and inputs at. Dogecoin's supply (~150 B DOGE, 1.5·10¹⁹ koinu) nears `u64::MAX` (1.8·10¹⁹), but its `MAX_MONEY` is 10¹⁸; every chain's is under `u64::MAX`/8 (DigiByte's 2.1·10¹⁸ is the largest) except Kotia's, which is `i64::MAX` (no cap, as Blackcoin) and still fits (tested), and the columns carry the whole u64 range anyway.
- **Canonical rows** are fixed-size and big-endian, so their bytes sort as their keys do. They name a block by **height** and a transaction by its **position in the block**, never by the local block number, so every arcade on the same chain has the same rows.
- **Rows per block are fixed per kind**, not a size target, so every arcade cuts the same blocks.
- **Hashes are over canonical rows**, not compressed bytes. The **file id** is sha256(header | row count | every block's first key and row hash): it does not depend on the zstd version or level. The first keys are in it because the readers search them: a file with the right id cannot steer a lookup to another block (version 2; version 1 left them out). With the same zstd version and level (19; the version is pinned by `Cargo.lock`) the whole file is byte-identical, which the tests check across builders, thread counts, interrupted writes and merged-versus-direct eras.
- **Checksum**: sha256(header | footer | trailer up to the file id). It is checked when a file is opened, with the first keys rising and no block longer than a block of its kind can be (so no stated length makes a reader allocate more than that). Each block is checked against its row hash and its listed first key every time it is read, after being decompressed under a hard size cap (32 bytes a row and column).
- The footer (one entry per block) is held in memory while a file is open. For all of Bitcoin that is about 125 MB (about 1.3 M blocks of rows across the three kinds, with both hashes); the first keys alone would be about 30 MB.
- **Filters.** Each block starts with a Bloom filter (7 probes, a fixed arithmetic hash, the same on every machine) of its rows' lookup keys: the script id (H), the coin (P), the 8-byte txid prefix (T). A lookup reads and checks the filter of the one block its key could be in, and decodes the block only when the filter says the key may be there, so an address or txid that a file doesn't hold costs a small read, not a decompression. The filter's hash is in the footer and in the file id; `verify` rebuilds every filter from the rows.

### Kinds

| Kind | Row (key → value) | Row | Rows per block | Replaces |
|---|---|---|---|---|
| `H` history | script id (21) · height · position → received u64 · spent u64 | 45 B | 8,192 | `core.v2.script_hist` |
| `P` spends | created height · position · vout → spender height · position · vin | 24 B | 16,384 | `core.v2.spends` |
| `T` tx index | first 8 bytes of the txid · height · position (the whole row is the key) | 16 B | 4,096 | `core.v1.txs` |

- **H** is one row per (address, transaction), as in the table. The table's key has the first 12 bytes of the txid; the file has the position, and a reader that needs the txid reads that transaction from the stored block.
- **P** rows are filed under the **spender's** height: a spend comes into being with the spending block, so no older file ever changes. Finding who spent a coin means looking in the files from the coin's height on (§4).
- **T** keeps 8 bytes of the txid. Two transactions may share them; a lookup always confirms the full txid on the stored transaction.
- Address coins (`core.v2.by_script`) stay in MDBX: small and always changing.
- The ord index's settled tables have kinds of their own (I, N, R, L): §9.

### Column coding

Each block is turned into columns, and each column is compressed on its own (its own entropy table):

- `H`: a new-script flag per row · the new script ids (21 bytes each) · height as a varint (the step from the row above when the script is the same, else above the file's first height) · position · received · spent (varints).
- `P`: created height (step from the row above) · position (step while the height is the same) · vout (step while the transaction is the same) · the coin's age in blocks (spender height less created height) · spender position · vin (all varints).
- `T`: byte planes, most significant first: 8 planes of the txid prefix's step from the row above, 4 of the height above the file's first, 4 of the position. Txid prefixes are random, so their sorted steps are near-random numbers of a known size: byte planes cost about what the entropy is, where varints waste most of a byte a row.

## 3. Conversion from the tables

`ChainDb::convert_to_index_files(params, options, stop, note)`; by hand, with the arcade stopped: `cargo run --release -p arcade-chaindb --example ixfiles -- convert <chain.mdbx> <chain key>` (Ctrl-C saves a checkpoint and stops; a second Ctrl-C quits at once). Only the chain's own layout is accepted outside the tests.

- **What is settled.** The sealed height is the end of the last whole range that lies at least 1,000 blocks (`UNDO_DEPTH`) below both the tip and the height the coins are complete at. On Bitcoin, with a tip at 20,999, heights 0..=19,999 are sealed. The boundaries depend only on the chain's layout, never on where a pass started, and rows name blocks by height and position: an arcade whose blocks got other local numbers writes the same files (tested). Only settled rows are converted.
- **One scan per kind**, in key order, in short read transactions (200,000 rows each), so the database can recycle pages while the chain keeps syncing. Each row goes to the writer of its height's span: an era file where a whole era is settled, range files above it. Order: tx index, spends, history. Spends and history only while the Addresses index is on.
  - `txs`: a row's block number becomes its height; rows sharing 8 prefix bytes are sorted by height and position.
  - `spends`: block numbers become heights, and the row goes to the spender's span. This relies on block numbers rising with height on the main chain (true by construction: a block gets its number when it is first connected); it is checked first, and a chain where it does not hold is refused.
  - `script_hist`: the txid prefix becomes a position through one lookup in `txs` per row, then the rows of one (address, height) are sorted by position. **This lookup is random, not sequential** (see §8).
- **Checked before use.** Every finished file is read back whole (`Reader::verify`) and marked so (`<file>.ok` beside it, holding the file's id). A reader adopts a file (`KindSet::load`) only after reading it whole when it has no matching mark: a file copied in from another arcade, or written before marks existed, costs one full read the first time (Bitcoin: ~110–135 GB; `ixfiles verify` marks files ahead of that). This is the hook for files shared over the mesh: the id is not redesigned, and nothing is trusted for coming with a matching id. The marker is set in a write transaction that checks the chain still has the same block at the sealed height, and checks again that every row was in its table: nothing waits in the address log or the tx index runs, and (history, spends) the Addresses index is on and was not turned off or on since the pass began (a STATE counter, `ixf:addr_epoch`). The marker is flushed to disk (chain.mdbx does not flush every commit) before any range it no longer uses is deleted.
- **Resumable.** Every 50 M table rows, and when asked to stop, a pass saves a checkpoint (`index/convert-<kind>.ckpt`): where the scan is, and each open file's state (its block list and its open block's rows). The next run carries on from it and ends with the same bytes. A finished kind is skipped. A checkpoint of another job (another layout, level, chain, or Addresses epoch) is discarded. A pass from scratch (no marker) first deletes every file of its kind, so nothing an earlier install or an unfinished pass left is adopted.
- **Running it again later** converts the ranges that have settled since, merges ten ranges into their era (an era file already there, from a pass that stopped before switching, is read whole first and merged again if it is bad), switches the marker, then deletes the merged ranges. In this part that costs a full scan of each table again (the tables still hold everything); with the tail-only tables of part 2 it is a scan of about two ranges.
- **Room on the drive.** With `Options::free_bytes` set (the `ixfiles` tool sets it; the library makes no system calls itself), a pass first waits until the index directory's drive has `floor_bytes` (`ARCADE_IX_FREE_GB` in the tool, default 50) plus its estimated size free: the table's rows at a little over the measured bytes per row (history 18, spends 6, tx index 12), less what the kind's files already hold. It says so (`held: … GB free …`) every five minutes and goes on by itself once there is room; a stop while held writes nothing. At each checkpoint it waits again if the drive has dropped under the floor, and before each era merge it waits for the floor plus the era's ranges' bytes.
- **The tables are not changed.** `ChainDb::set_index_files_off(c)` (or `ixfiles off`) removes the markers and the tables answer alone again.
- Refused while address rows or tx index rows are still being built (`addr_pending`, `txs_pending`, tx index runs).

## 4. Readers

Per kind, STATE `ixf:<H|P|T>` = sealed height u32 | generation u32 (the last generation is also kept in `ixf:gen:<H|P|T>`, which `off` does not delete, so a marker never repeats an old value and a cached set is never mistaken for a new one; removing the chain also drops its cached sets). The sets are loaded outside the cache lock. **No marker: every reader does exactly what it did before.** With a marker `F`: heights ≤ `F` from the files, heights above from the tables. The marker is read in the same read transaction as the table rows, so one answer is one consistent view.

| Reader (`db.rs`) | With a marker |
|---|---|
| `history_for_script` | The table alone until the history table is flagged trimmed (`ixf:trim:H`; nothing sets it in this part, and the explorer must page by position first). Then each file: binary search of the in-memory first keys, read one block (the next only while the address's rows run on). Then the table's rows above `F`. The txid prefix of a file row is read from the stored block (one read per row); rows are returned in the table's order (height, then txid prefix) |
| `history_count_for_script` (new) | The same without reading any transaction. Used by the profile API, which only counts |
| A file's lookup | Binary search of the first keys for the block the key could be in (not the block before it when a block starts with exactly the key), then that block's filter, then the block |
| `tx_raw`, `tx_location`, `txids_by_t12`, `coin` | The `txs` table first; when it has no match and the table is flagged trimmed (`ixf:trim:T`), the T files: one block read per file, full txid confirmed on the stored transaction. The mempool's "in a block yet?" checks use `tx_raw_tables`, never the files |
| `spender` | `txs`/T to find the coin, then the `spends` table; when it has no row, the table is flagged trimmed (`ixf:trim:P`) and the coin is not unspent, the P files from the coin's height on, first hit wins |
| `balance_for_script`, `coins_for_script` | Unchanged (`by_script` stays in MDBX) |
| Connecting blocks (`connect_one`, `locate`, `locate_c`) | **Unchanged: tables only.** See §8 |

While the tables still hold the converted rows (all of this part), a tx or spend lookup that misses the table is a miss: no step sets the trimmed flags yet, so no reader reads a file and a damaged one breaks no lookup. The tests also delete the settled rows from the tables and check that every answer stays the same from the files alone.

### Reorgs

Index files only cover heights at least 1,000 blocks below the tip. That is the depth beyond which this database cannot disconnect a block at all (no undo record is kept deeper), so no reorg reaches a height a file covers, and files never need rewriting. A coin-cache wind-back at start goes to the height the coins were complete at, which the sealed height also stays 1,000 below. Every file's header names the block hash at its last height; a set whose file does not end on this chain's block at that height is refused when loaded.

### Errors

A missing, shortened, damaged or foreign file is an error from the reader that needs it, never a wrong or silently shorter answer. Other kinds keep working.

Turning the Addresses index off (or on) removes the history and spends markers: their tables are emptied, and files alone would give a part of the answer. They come back with the next conversion after the rows are built again.

## 5. Eras

Ten range files of an era are merged (a k-way merge of sorted rows) into one era file when the tenth is settled. A merged era is byte-identical to one written directly. The ranges are deleted after the readers have switched. When loading, at each height the file reaching furthest is used, so leftovers are harmless.

## 6. Sizes

Measured 2026-11-20 by `ixfiles bench` on real Bitcoin address run files from a 32-core NVMe test machine (heights 609,000–615,000; one run file, and two merged), zstd 19, including footers:

| Kind | Run rows | Raw in the run file | Index file, 1 run | Index file, 2 runs merged | Earlier whole-file estimate |
|---|---|---|---|---|---|
| H history | 3.70 M (3.27 M file rows) | 55 B/row | 14.5 B per run row (16.4 per file row) | 13.5 (15.5) | 8.6 |
| P spends | 1.87 M | 26 B/row | 3.8 B/row | 3.7 | 2.6 |
| T tx index | 3.78 M | 22 B/row | 8.4 B/row | 8.5 | 15.0 (12-byte prefix), ~9 est. |

**History is about twice the design's estimate, spends about 1.4 times; the tx index is as hoped.** The earlier figures compressed each column over a whole run file at once, where zstd finds repeats far apart (an amount received in one row and spent in another, for one). Cut into blocks of 8,192 rows sorted by address, most of that is out of reach, and script ids (hashes, about 21 bytes per new address) do not compress at all. Whole-chain estimates at these rates: history ~90–110 GB, spends ~10–13 GB, tx index ~10–12 GB: roughly 110–135 GB where the design said 75–100, against 0.7–0.95 TB of tables. History should gain from era files (longer runs per address), and has clear room left (bigger blocks, coding amounts against the address's earlier rows, a per-file dictionary); any of that is a new format version and must be settled before files are shared.

Notes: run files hold one history row per output or input; a file row is one per (address, transaction), as in the table. The run files carry no tx position, so the benchmark uses the rank of a row's txid among its block's as the position (same range and spread). That machine's T run files only hold transactions whose outputs were all spent before a cache flush, which does not change their randomness.

### Other chains (format 3, 2026-11-22, init installs on the mini)

| Chain | Sealed to | H history | P spends | T tx index | Conversion | `ixfiles check` |
|---|---|---|---|---|---|---|
| pep | 1,299,999 (era 0–999,999 + 3 ranges) | 67.2 M rows, 5.76 B/row | 35.3 M, 3.25 B/row | 28.3 M, 10.10 B/row | 161–187 s, 9.3 GB peak | every 400th: 20,148 addresses, 70,789 txs, 88,234 spends, 0 differ |
| lky | 1,099,999 (era + 1 range) | 4.1 M, 6.74 B/row | 2.6 M, 3.90 B/row | 1.5 M, 9.82 B/row | 8 s | every 25th: 9,368 addresses, 60,120 txs, 105,185 spends, 0 differ |
| flop (tx index only) | 899,999 (9 ranges: the first era isn't whole yet) | | | 1.1 M, 9.79 B/row | seconds | every 10th: 109,792 txs, 0 differ |

Converted twice each (pep, lky): the same rows and bytes both times. All 27 files pass `ixfiles verify`.

## 7. Not in this part

- **Catch-up buffers instead of `addr_log`** (new installs never writing the log, the runs or the big tables), and the **sealer** at the tip that writes each range as it settles. (Built since, §10: a new build from the stored blocks writes the files directly and never the settled table rows. Still open: the sealer, and a chain that syncs block by block with the log.)
- **Reclaim**: deleting converted rows from the tables and compacting. Needs §8's tx-lookup question answered first.
- **Range-parallel build from blocks plus spent coins (B + S)**, and the cross-check that both builders give the same file ids.
- **Mesh sharing** of files, manifests, checkpoints.
- A live trigger in the arcade (settings or admin action), progress in chain status, and the explorer reading history by position page by page (today `history_for_script` resolves every row's txid, which is slow for an address with a very long history once its chain is converted).
- Deleting index files when a chain is removed. (Moving them with a chain: built with §10, `ChainDb::relocate` copies the `index/` folder before it switches.)

## 8. What the design got wrong or left open

1. **Tx lookups while connecting blocks.** Every input of every new block is located by txid through the tx index. If `txs` lives only in T files, each input costs up to one block decompression per era (about ten on Bitcoin), far too slow at the tip. Before any `txs` rows are removed, either a small per-file filter, or a table of the txids that still have unspent coins, is needed. This part keeps `connect_one` on the tables.
2. **History conversion is not a purely sequential scan.** `script_hist` names a transaction by txid prefix and is sorted by address, so turning prefixes into positions is one random `txs` lookup per row (about 6 G on Bitcoin; hours with the table in memory, much longer on a hard drive). The build from blocks (part 2) has the position at hand and avoids it.
3. **History rows are about twice the estimated size** in fixed blocks (§6): 13.5–16.4 bytes a row measured, not 8.6.
4. **Memory for the footers** is about 125 MB for Bitcoin, not "a few megabytes" (the row and filter hashes are kept with the first keys).
5. **`history_for_script` returns txid prefixes**, so a converted chain pays one transaction read per history row; the count-only path avoids it, and the explorer should move to positions (part 2).
6. **Spends rows carry heights, not block numbers**, so a P lookup needs the coin's height (one block-meta and header read) and the answer one height-to-block read. Cheap, but not free.

## 9. Ord family

Status: **built** (branch `team/ord-ixfiles`): four kinds for the settled, append-only parts of the ord index, their conversion and their readers. Off unless an operator converts (the same `convert_to_index_files` / `ixfiles convert`, and only once the chain's history is in files); `ixfiles off` turns them off with the rest. Code: `ixord.rs` (table names, what a conversion reads of a record, the readers), the kinds and their coding in `ixfile.rs`, the passes in `ixconv.rs`, readers in `arcade-ledger` `ord.rs` (and `collreg.rs`, `sites.rs`, the explorer's block view). Tests: `src/tests/ix.rs` (a stand-in ord index) and `arcade-ledger/tests/ord_ixfiles.rs` (the real one).

### Survey: what settles and what does not

| Table | Key → value | Written | Changed later? | Here |
|---|---|---|---|---|
| `ord.v1.insc` | iid → record (JSON, keys sorted) | at birth | `burned` (sent to the fee or an OP_RETURN, any time later), `lost` (Litecoin kind); a copied index's `txs` filled in by the background pass (INDEXBOOT §3.1) | **R**, as it was at the end of its range |
| `ord.v1.num` | number → iid (blessed, kept groups) | at birth | never | **N** |
| `ord.v1.ids` | iid → number (all, cursed as two's complement) | at birth | never | **I** |
| `ord.v1.block` | height → line · moves · genesis pieces | every block | never | **L** |
| `ord.v1.at` | iid → where it is now | every move | always | stays: live state |
| `ord.v1.loc` | outpoint · offset · iid → () | every move | deleted when spent | stays: live state |
| `ord.v1.state`, `.pending`, `.pending_body`, `.pending_txs` | counters, unfinished inscriptions | | always | stay |
| `ord.v1.types` | derived per arcade (ORDTYPES.md) | | rebuilt | stays |
| `names.v1.claim` | iid → claim JSON | at birth | never | not converted (small; see below) |
| `names.v1.win`, `maps.v1.map` | name → number · iid | first claim | never (the first claim wins) | not converted: keyed by name, small |
| `tok.v1.tick`, `.bal`, `.holder` | token state, balances | every op | always | stay: live state |
| `tok.v1.xfer` | iid → open transfer | at birth | deleted at its first move | stays |
| `core.v1.journal` (families 1, 5, 6, 7) | height → the block's changes | every block | never | not converted: journals already have their own fixed-id units (ARCADE segments, `prune_journals` after sealing); the token transfer history lives only there |

Measured on Pepecoin (2026-11-27, a copy of an init install on the mini with the ord index walked from its stored blocks, with names, maps and tokens: tip 1,304,039, 18,331,007 inscriptions; MDBX pages per table):

| Table | Rows | Bytes | Bytes a row |
|---|---|---|---|
| `core.v1.journal` (ord + names + tokens + maps) | 4,468,480 | 12,899 MB | 2,887 |
| `ord.v1.insc` | 18,331,007 | 6,755 MB | 368 |
| `ord.v1.loc` | 18,328,402 | 2,647 MB | 144 |
| `ord.v1.at` | 18,328,402 | 2,591 MB | 141 |
| `ord.v1.ids` | 18,331,007 | 1,561 MB | 85 |
| `ord.v1.num` | 18,331,007 | 1,048 MB | 57 |
| `maps.v1.map` | 1,346,948 | 154 MB | 114 |
| `ord.v1.block` | 1,117,120 | 96 MB | 86 |
| `tok.v1.*`, `names.v1.*`, `ord.v1.pending*` | | 57 MB | |

About 28 GB in all, against 28.9 GB for the whole chain file before the ord index. The four converted tables are 9.46 GB of it; the live state (`at`, `loc`) 5.2 GB; the journals 12.9 GB, the largest part (see "Not in this part").

### Kinds

| Kind | Row (key → value) | Row | Rows per block | Replaces |
|---|---|---|---|---|
| `I` ids | iid (36) → birth height · number u64 | 48 B | 4,096 | `ord.v1.ids` |
| `N` numbers | number u64 → birth height · iid (36) | 48 B | 4,096 | `ord.v1.num` |
| `R` records | iid (36) → birth height · length u32 · record | 44 B + record | 1,024 | `ord.v1.insc` |
| `L` lines | height → line sha256 · moves sha256 · genesis pieces u32 | 72 B | 1,024 | `ord.v1.block` |

- **Filed under the birth height** (a record's `h`): the block that made the row. A file at or below the sealed height never changes, as for the address kinds.
- **R rows are of their own size**: a fixed head ending in the record's length, then the record (at most `MAX_VALUE`, 4 MiB; a block's records at most `MAX_BLOCK_VALUES`, 16 MiB, which bounds what a reader allocates). The canonical rows, hashes, ids, filters, merges and checkpoints are as for the fixed kinds; only the row boundaries are read from the lengths. No format version change: the address kinds' bytes are the same, and a build without these kinds refuses their files as of an unknown kind.
- **A record as it was at the end of its range** (range length of the chain's layout, `ixconv::range_end`): the `burned` / `lost` marks of blocks after that height are left out (a mark is the height of the block that made it), the rest is the table's bytes as they are. So a range file and the era it is merged into hold the same record, whoever wrote them and whenever (tested: a merged era is byte-identical to one written directly). The table keeps the record as it is now; it answers first.
- **I gets its height from the record** (the same key, so the lookups follow the scan's order); **N** from the records too, without a lookup per row: blessed numbers rise with heights (the index numbers in block order), so one scan of the records gives each height's first and last number (checked to rise). Numbers newer than that scan are above the sealed height.
- Column coding: I and R code the iid as T codes a txid (8 byte planes of the step from the row above, the other 24 bytes as they are, the envelope number as a varint), heights in byte planes (rows are in id order), I's number in byte planes; N codes the number and height as steps (nearly always 1 and 0) and the iid as it is; R leaves out the id's own txid in hex where the record names it (its `txs` starts with it), one 0 byte in its place, flagged per row; L keeps the moves hash only when the block moved something (most blocks' is the hash of nothing).

### Conversion

After the address kinds, in the same call, while the chain's history files are on (`ixf:H` set) and the chain has an ord index (`ix:ord.v1`). Order: L, I, N, R. Same sealed height rule, checkpoints, resume, room on the drive, era merges, read-back and `.ok` marks, marker switch in a write that checks the chain again.

Refused (an error; nothing switched): while the ord index has not read up to the sealed height (`ix:ord.v1`, checked again when switching); on Shared storage (a number whose record is not kept here); while a copied index's record does not name all its piece transactions yet. A conversion records the ord epoch (`ixf:ord_epoch`) and switches nothing if it moved: **clearing or removing the ord index's tables** (`remove_index_batch("ord.v1", …)`, `clear_rows_batch` with any of the four tables, as an index copy does before writing its own) moves the epoch and drops the ord kinds' markers in the same write, so files never answer for rows that are gone or replaced.

### Readers

`ChainDb::ord_read(c, |o: &OrdView| …)`: one snapshot; `o.num(n)`, `o.ids(iid)`, `o.insc(iid)`, `o.block(h)`, `o.nums_after(after, limit)`. Each asks the table first, as before index files; only when the table misses and its kind is flagged trimmed (`ixf:trim:<I|N|R|L>`, set by nothing yet) are the files read. `nums_after` merges both in number order (the table's row where both have one). Used by `ord::resolve`, `inscription`, `content`, `number_of`, `chunk`, `content_types`, `block_line` (new; the explorer's block view), `collreg::iid_of_number` and its records, `sites::records`.

Not file-aware (tables only), and the reason the ord rows are not reclaimed yet: the ord indexer while connecting (it reads `ids` for "already indexed", `insc` for a reinscription's curse and to mark a burn), the `ord.v1.types` build, and the index-copy fill pass. Before any settled ord row leaves its table these must read the files too; the burn mark can stay as it is if reclaim keeps in the table every record whose current value differs from its file's (the tests trim that way).

### Tests

`src/tests/ix.rs`: a stand-in ord index (the same tables, rows as the ord index writes them, undo-logged, with burns and losses of older inscriptions in later blocks): every OrdView answer alike from tables and files (also with blocks of 1/64 the rows), after the chain grows and an era is merged, with the settled rows removed; another arcade converting in one go with other threads and chunks writes the same bytes; a conversion stopped after every 64 table rows ends with the same bytes; a 990-block reorg just above the files and another branch; damaged files are errors (and `verify` finds them); the refusals; clearing the tables drops the markers. `arcade-ledger/tests/ord_ixfiles.rs`: the real ord index on a Dogecoin-kind chain with moves and burns: every reader above alike, with the settled rows only in files, and after a reorg of the last ten blocks.

### Sizes (Pepecoin, 2026-11-27)

The copy above, `ixfiles convert` (its address kinds were converted before): sealed to 1,299,999, an era and three ranges per kind, 16 files. The ord kinds took 2 min 18 s (wall, 32 cores, 18.6 GB peak, most of it the page cache of the tables read).

| Kind | Rows | Table bytes | File bytes | Bytes a row | Smaller by |
|---|---|---|---|---|---|
| `L` lines | 1,113,080 | 96 MB | 43.4 MB | 39.0 | 2.2× |
| `I` ids | 18,330,979 | 1,561 MB | 654.1 MB | 35.7 | 2.4× |
| `N` numbers | 18,330,979 | 1,048 MB | 610.5 MB | 33.3 | 1.7× |
| `R` records | 18,330,979 | 6,755 MB | 846.4 MB | 46.2 | 8.0× |
| all four | | 9,459 MB | 2,154 MB | | 4.4× |

`ixfiles check … 100`: every 100th settled row of each ord kind (11,130 lines, 183,309 ids, numbers and records) equal to its table's, every kind's row count equal to the table's settled rows (28 inscriptions and 4,040 lines are above the sealed height), and the address kinds as before: **0 differ**. Converted again from scratch (`ixfiles off`, then `convert`: every kind, 5 min 2 s): all 28 files, the ord kinds' 16 among them, byte-identical (sha256).

I and N are mostly the inscription id's txid (32 random bytes a row, 587 MB of each kind's bytes): the next saving there is naming an id by its genesis transaction's height and position (the tx index finds it), not a better coder.

### Not in this part

- **Reclaim** of the converted ord rows (see Readers: the indexer, the types build and the copy fill pass read the tables only).
- **Journals** (`core.v1.journal`, 12.9 GB on Pepecoin, more than the four converted tables together). Settled and never changed, so a J kind fits the format, but: they already have fixed-id units of their own (the ARCADE segments, after which `prune_journals` drops the rows and `ChainDb::journal` reads the sealed copy), so a J kind must agree with that path (files only where every height's row is still here, readers in the order table, files, sealed copy); and one block's record can be megabytes (every birth's rows of a mint wave), past `MAX_VALUE`, so J needs larger caps or records cut into parts. The token transfer history lives only here.
- **Names, maps** (`names.v1.*`, `maps.v1.map`: settled, but keyed by name and small: 155 MB) and the live state (`at`, `loc`, tokens).
- A Doge-sized measurement (its ord tables are about 104 GB; only Pepecoin was measured).

## 10. Written during the install

Status: **built** (branch `team/ixdirect`, 2026-11-27). Code: `crates/arcade-chaindb/src/ixdirect.rs`, with hooks in `ixinit.rs` (the address join), `ixbulk.rs` (the ord pass), `undo.rs` (`Below`: where an indexer reads a row its table does not hold), `db.rs` (connecting blocks, the walk). Tests: `src/tests/ix.rs` (`the_address_build_writes_the_files_a_conversion_would`), `arcade-ledger/tests/ord_direct.rs`.

A new build of the Addresses index from the stored blocks (by the join) and a bulk build of the ord index used to write every settled row into the big tables, and a conversion (§3, §9) made the files from them afterwards. Now the settled rows go **straight into the files**, in each kind's key order, cut by the chain's layout: **the same bytes a conversion of the same rows writes** (the format is deterministic; tested on synthetic chains and on Pepecoin, below). The tables get only what lies above the files.

**Switch.** `ARCADE_IX_DIRECT` (default on; `0`, `off`, `no`, `false`: the tables, as before); `ChainDb::set_index_files_direct`. It applies to a **new** build only: the Addresses index built from the first block by the join with no history or spends rows and no `H`/`P` files yet (an init install, or the index turned on for a stored chain); the ord index built in bulk from its first block with its four tables empty and no ord files. Anything else (a build that goes on over existing rows, a walk, Shared storage) writes the tables as before.

**How far the files reach.** `F` = the end of the last whole range at least `UNDO_DEPTH` below the tip, the height the coins are complete at, and the height the build read up to: the conversion's rule, so the files are the ones a conversion at that moment would write (eras where a whole era fits, ranges above). Heights above `F` (up to a range, plus the last 1,000 blocks) are written to the tables as before; they move into files with the next conversion.

| Kind | From | Written | Tables below `F` afterwards |
|---|---|---|---|
| `H` history | the join: the receive side from the read of the blocks, the spent side from the match of each spend to its coin, each with height and position at hand (no tx index lookup per row, §8.2) | run files sorted by (script id, height, position), merged and summed per (address, transaction) | **none**: `core.v2.script_hist` holds heights above `F` only; flagged trimmed |
| `P` spends | the same match | run files sorted by the coin (created height, position, vout), each row to the file of its spender's height | **none** in `core.v2.spends`; flagged trimmed |
| `T` tx index | the read of the blocks (block 0's rows as the table has them) | run files of whole rows | **`core.v1.txs` stays whole**: every input of a block being connected is located through it (§8.1). The files are there (ids, sharing, the next conversion starts above them) but not flagged trimmed |
| `L` lines | the ord pass, `ord.v1.block` | in height order | none; flagged trimmed |
| `N` numbers | the pass, `ord.v1.num`, with the birth height kept beside each row | by number | none; flagged trimmed |
| `I` ids | the records (the same keys; the number is the record's `n`) | by id | none; flagged trimmed |
| `R` records | the pass, `ord.v1.insc`: the newest value of each record, written as it was at the end of its range | by id | **only the records marked `burned` / `lost` after their range ended** (the table answers first, §9); flagged trimmed |

Address coins (`by_script`), the ord locations (`at`, `loc`), the state, pending pieces, names, maps, tokens and the **journals** are written to the tables exactly as before.

**The address build.** The join writes the file rows to run files of their own beside its others; when every spend is matched they are merged into the files, each file read back whole (`.ok`). The markers and trimmed flags are set in the same write that records the build's run files, so a stop or crash before it starts the join (and the files) over and nothing half-written is ever read; the build's later steps then merge only the rows above `F` into the tables.

**The ord pass.** Each sorted write of the pass hands the rows of the four tables to **sorted run files** in `<chain>/index/direct-ord/` instead of the store (synced before the write that records them in STATE `ixd:ord.v1`, together with the index's height: a restart goes on from exactly there; a run file the record does not name is never read). The index's own code still reads those rows while the pass runs (is this id indexed already, a parent, a record to mark burned or lost, a reinscription's first record): through `undo::Below`, per run a filter of its keys (12 bits a key) and every 64th key in memory, so a key that is not there costs no read. 48 runs of a kind are merged into one. When the pass ends (the settled height, a stop for good, or the live set outgrowing its memory) the runs are merged, the newest value of each key, into the files and the few table rows, the files are read back whole, and one write sets the markers, the trimmed flags and removes the record. Until then the walk of the index stands back: `ChainDb::backfill_for` finishes a pending build itself before it walks (also with bulk builds turned off since), and with no range settled yet every row goes to the tables.

**Readers that used the tables only** (§9 "Not file-aware"):

| Reader | Now |
|---|---|
| The ord index connecting a block or walking (`ids` for "already indexed" and parents, `insc` for a reinscription's curse and to mark a burn or a loss) | `Logged` reads a missing row through the files (`ixdirect::FilesBelow`, where the kinds are flagged trimmed). A burn of a record only its file holds writes the marked record to the table, which answers first; undoing the block puts the unmarked record there (tested: a burn of a 1,300-block-old inscription, then a reorg) |
| The `ord.v1.types` build | `ChainDb::ord_each_record` (the table's records, then the files' that the table does not hold), and its newest numbers through the files |
| The index-copy fill pass | unchanged, and right: it completes records of a copied index, which is never built this way (a record only a file holds is complete) |
| `history_for_script` | as §4: the files below `F` (one transaction read per row for its txid prefix), the table above. Slow for an address with a very long history; the explorer paging by position is still to do |

**Status.** `chains.status` has a row per write: `Index files · addresses` and `Index files · ord`. Waiting: 0 % of the heights the files will cover (`at` 0, `of` `F`+1, blocks); running: rows merged of the rows sorted; gone when the files are switched on. Never 0 of 0.

**Not built:** the **sealer** at the tip (each range closed into files as it settles, and its rows taken out of the tables): the tail above `F` stays in the tables until a conversion is run, and a conversion leaves its rows in the tables. The **tx index table** (see `T` above). **Journals** (§9). The run files are not compressed (Pepecoin: 7.6 GB of scratch at the largest, deleted when the files are written, against 9.5 GB of tables that are no longer written; Dogecoin's would be about ten times that; compressed in chunks they would be a quarter). A clean time for the ord build with direct files (see below).

### Pepecoin (2026-11-27, the mini)

A copy of §9's converted chain (tip 1,304,039, files to 1,299,999), its files switched off and its ord and address rows cleared, then both builds with direct files (`ARCADE_IX_DIRECT=1` with `examples/addrjoin` and `arcade-ledger`'s `examples/ordbuild`):

- **All 28 files are byte-identical (sha256) to the conversion's**: `H` 67,172,515 rows (386.9 MB), `P` 35,295,643 (114.8 MB), `T` 28,314,322 (286.0 MB), `I` / `N` / `R` 18,330,979 each (654.1 / 610.5 / 846.4 MB), `L` 1,113,080 (43.4 MB): 2.94 GB. The ord files came out so after the build was killed twice mid-pass and went on (once with a newer build), with runs merged on the way.
- **Tables: 39.6 GB of pages in use, against 56.7 GB** for the same chain with every table written (17.1 GB less: `script_hist` 6.3 GB, `spends` 1.3 GB, `ord.v1.insc` 6.8 GB, `ids` 1.6 GB, `num` 1.0 GB, `block` 0.1 GB, each now a megabyte or less). What is left: the blocks 15.3 GB, the journals 13.0 GB, `at` and `loc` 5.7 GB, `by_script` 1.2 GB, the tx index table 0.9 GB.
- The address build took 181 s with its files (54 s of it writing and reading them back); before, the same build was followed by a conversion of 161–187 s (§6).
- The ord build has no clean time yet (the run shared its drive with this branch's builds and was interrupted): docs/INDEXINIT.md §2.5.
- `ixfiles check` compares the files with the tables' settled rows, so on a trimmed chain it reports every sampled address as differing ("table 0 rows"): it needs a mode for trimmed chains.

### Tests

Synthetic chains, the direct build against the same build into the tables followed by a conversion: every file byte-identical; every reader's answer alike (address history, counts, tx lookups, spenders, coins, balances; every ord reader of §9); no settled row in the trimmed tables; journals and live tables equal; after a reorg above the files; with the address build stopped while it writes the files; with the ord pass stopped after every 3 and 40 stretches of blocks, after a crash, with no memory at all (a run per block, runs merged), and cut short for good with the walk finishing it.
