# Index init: ord, addresses and the tx index built in bulk, or fetched from several arcades

Status: **§2 (the local build) is built for ord with its riders and hooked into arcaded**, with the
address build by sorted joins and index files written during the install (§2.5 says what was built, what
the build showed and where it departs from the design below). **§3 (swarm fetch) is not in arcaded**: it
was built and tested between three arcades in one process only (§3.7), and stays on a test branch
(`team/extras-fetch`) until it has run between real arcades. The design text of 2026-11-24 is kept as written.

Init installs (docs/INITSYNC.md) get a chain's blocks and coin set in hours instead of days. The
indexes on top of it are still walked block by block afterwards: on Dogecoin the ord index alone
is ~104 GB of tables and the address index ~260 GB, and each takes days. This applies init's
principles to them:

1. **A local bulk build** from the stored blocks: one parallel read of every block for all indexes
   at once, sorted joins instead of a random lookup per input, one ordered pass only where order
   matters (ord numbers and locations) and only over the transactions that matter, and sorted
   bulk writes. Its output is byte for byte what the walk writes: tables, index journals, ord
   fingerprints, index files.
2. **A swarm fetch** of the same results from several arcades at once, in pieces that already
   have fixed ids (index journal segments, index files), taken when two independent arcades agree,
   spot-checked against our own blocks, and recomputed in full in the background.

## 1. Why the walks are slow

| Index | Today | What costs |
|---|---|---|
| ord (+ names, tokens, maps) | `ChainDb::backfill_for`: 500 blocks per write, every block through `OrdIndexer::connect` | **Every input of every transaction gets its prevout looked up** (`locate` in the tx index, then the spent transaction read) to fill `BlockCtx::prevouts`, though ord needs a value only for inputs before one that carries an inscription. One thread. Undo records and a journal per block. JSON rows rewritten in random key order |
| addresses | `addrbuild::backfill_runs`: 8 threads over the stored blocks, sorted runs, merged writes | Already parallel and sorted, but **one `locate` + spent-transaction read per input** (random reads: on a hard disk, days) |
| tx index | `coreimport::write_txs_for` in the init build | One thread reads and hashes every transaction. On node 2 (8 TB hard disk) Dogecoin's pass is at block 1.9 M of 6.47 M after ~6 h (2026-11-24, block-number order) |

Each walk also reads the stored blocks again on its own: ord, addresses and the tx index are three
full reads of a 294 GB chain file on node 2.

## 2. The local build

STATE `ixinit` (in the chain's own store) holds, per index, its phase and progress; scratch lives
in `<chain>.indexinit/` beside the chain (the drive the chain is on, as `<chain>.initsync`).

### 2.1 When it runs

- After an init install reaches `done`, for the indexes it was installed with, **instead of**
  `addr_backfill` and the index walks.
- When an index is added to a chain more than 100,000 blocks behind it (`chain index add`).
- By hand: `arcade chain index init <key> <ord|addresses|txs>` (API `chains.index_init`).

It builds every index it covers up to the **settled height** `S` = the chain's tip at the start
less `UNDO_DEPTH` (1,000), so nothing it writes ever needs an undo record. Above `S` the normal
walk takes over with undo records and journals, as today (minutes: 1,000 blocks).

Until its index reaches `S`, the index answers "building" (chain status shows a row per phase,
as `Init · …`), the same way a walking index answers today while far behind.

### 2.2 Phases

| Phase | What | Parallel? | Reads | Writes |
|---|---|---|---|---|
| **X extract** | Every stored block ≤ `S`, once, in block-number order (the file's own order), by spans of 500 blocks over all cores. One read feeds every index that is on (below) | yes, spans | the stored blocks, sequentially | sorted run files per kind, zstd-1 |
| **J join** | Each input matched to the coin it spends: spends sorted by the spent txid against the tx index in key order, then by the spent outpoint against the made outputs | merge of sorted runs; sorts in parallel | run files, `core.v1.txs` in key order | address rows, spent-side runs |
| **O ord** | One pass in height order over **only** the transactions that matter to ord: envelope candidates and spenders of inscribed coins | no (this is where order matters) | candidate and spend streams from X; a block's transactions only when one of them matters | ord, rider and journal rows; ord fingerprints |
| **W write** | Tables in key order (MDBX append where the table is empty), index files per range | per table | sorted runs | the index's tables, journals, `index/*.ixf` |

**X, per transaction** (what each kind holds; `fp` = a 128-bit keyed hash of an outpoint, keyed
with a random per-build key so nobody can craft collisions):

| Kind | Row | For |
|---|---|---|
| `T` | full txid (32) → height, position | the tx index (when the init build hasn't written it), J |
| `M` made | outpoint (height, position, vout) → value, script id | J, address coins |
| `S` spend | spent txid, vout → spender height, position, vin | J |
| `R` receive | script id, height, position, txid prefix (12) → value | address history, receive side |
| `I` input | spender height, position, vin → `fp(spent outpoint)` | O (in spender order: needs no sort, spans are concatenated) |
| `C` ord candidate | height, position → input 0's spent txid, the envelope as read (start: ctype, count; continuation: its number), body when ≤ 64 KiB and kept by `keep_body` | O |
| per block | ord block line (`sha256(block hash + genesis piece lines)`) and genesis count; sum of spendable outputs; input count | ord fingerprints, checks of fetched data (§3.4) |

The ord block line and chunk hashes (`ord.chunks`) need no order: every block's line is final
after X, in parallel.

**J, the join** (replaces `locate` per input; the step INITSYNC lists as "not built" for the coin
derivation):

1. `S` sorted by spent txid, merged with the tx index read in key order: each spend gets the
   spent transaction's height and position. Where the table's 12-byte prefix has more than one
   transaction, the full txid decides (read from the block; rare). A spend with no match stops the
   build (the init build already refused such a chain).
2. Sorted by spent outpoint, merged with `M`: each spend gets the coin's value and script. That
   gives the spends rows (`core.v2.spends` / `P`) and the spent side of the address history
   (`core.v2.script_hist` / `H`). A made output no spend matched is an unspent coin: the address
   coins (`core.v2.by_script`). Those must equal the coin set the chain holds (count and total
   per script id): a free cross-check of init's coin set.

**O, the ord pass**, in height order. State: the pending multi-piece inscriptions (by txid, small),
the **live set** (`fp` of each coin carrying inscriptions → offset and number of each), counters
(`next`, `cursed`), rider state. For each block:

- Its `I` rows are checked against the live set and its `C` rows are taken in. A transaction
  matters when a `C` row names it or an input hits the live set. Only then is it read from the
  stored block (whole blocks are read when several of their transactions matter).
- A transaction that matters runs **the walk's own per-transaction code** (`OrdIndexer`, split so
  the walk and this pass share it, over a small state trait), so numbers, curses, parents,
  reinscriptions, burns, losses and the riders' `born`/`moved` calls are exactly the walk's.
- Input values: the walk looks up all of them; ord needs only the values of inputs before one that
  carries an inscription (scriptSig ord), and for Bitcoin-kind ord also an envelope's input offset
  and, when something goes to the fee, the block's fees. Those few are looked up as the walk does
  (most inscription moves carry on input 0 and need none).
- A block nothing in matters gets its `ord.v1.block` row (its line from X, the empty moves hash,
  its genesis count) and the empty journal record.
- Every block's journal record (`journal::encode` of the rows the block touched, with their
  values after it) is written as the walk writes it, so the built index can be cut into the same
  segments, sealed, offered and earned as a walked one (ARCADECHAIN §14.13: "only when its journals
  run from the index's start").

The live set is held in memory up to `ARCADE_INIT_INDEX_MB` (default a quarter of the machine's
memory; ~40 bytes per carrying coin, so ~7 GB for 180 M on Dogecoin) and spills to a scratch
table beyond it. Final `ord.v1.loc` and `ord.v1.at` come from it at the end, sorted. Inscription
records are kept by number while the pass runs (appended) and written by id in W.

**First version, then measure.** The pass first runs straight against the ord and rider tables
in large write transactions without undo records (already far faster: no prevout lookups for
almost every input, no per-block commits). The scratch store and the sorted final write of
`ord.v1.insc`/`loc`/`at` come second, if Pepecoin's timing shows the random writes dominate.

### 2.3 What is the same as the walk, and how that is tested

The build must write **the same rows and the same journal records** as the walk, for every table
the index owns. Tests:

- Synthetic chains (the ord and address tests already in `arcade-ledger` and `arcade-chaindb`):
  walk vs build, every table and every journal record equal, `ord.chunks` equal, index file ids
  equal (`ixconv` from walked tables vs written directly by the build).
- Stops at every phase, restart, same result.
- Real data on the mini: Pepecoin (walked ord index there is the oracle: 18.3 M inscriptions),
  Luckycoin and Flopcoin (addresses, tx index). Every row and journal record compared, plus
  `ixfiles check` sampling.

### 2.4 Which indexes

| Index | Built here | Not here |
|---|---|---|
| ord, with names, tokens (DRC-20 and the like), maps | scriptSig ord (doge, pep, peptest, …) and Bitcoin-kind ord (ltc; btc when its ord index exists) | collections (read outside the block's commit; its walk stays) |
| addresses | `script_hist`, `spends`, `by_script`; `H`/`P` index files directly when index files are on | |
| tx index | `core.v1.txs` when the init build didn't write it (an install from a Core folder, a plain install), `T` files | |
| ledger, profiles, messages, tags, dogefeed | | small or home-chain only: their walks stay; their journals can use §3 later |

### 2.5 What was built, and what the build showed (2026-11-26)

**Built** (`crates/arcade-chaindb/src/ixbulk.rs`, `undo.rs`; `arcade-ledger/src/ord.rs`;
`arcaded/src/ixinitsvc.rs`):

| | |
|---|---|
| X | One parallel read of the stored blocks (the address join's readers) writes the ord **stream**: per block its number, per transaction whether it is an envelope candidate and a fingerprint of each coin it spends. With the Addresses index waiting to be built from the stored blocks too, the address build's join read writes the stream on the way (one read for both); the ord build waits for it (3 minutes at most for it to start), else reads alone |
| O | Height order, one thread: a transaction is read from its block and run through the indexer only when it is a candidate or spends a coin in the live set. `OrdIndexer::connect` is split into `begin` / `connect_tx` / `end`; the walk and the pass both call them (`Bulk::connect_sparse`), so every row is made by the same code. Bitcoin-kind ord (Litecoin) reads the whole block with its prevouts once anything in it matters, and runs the walk's block code on it |
| W | The pass's rows are held in memory (an overlay under the indexer's `Logged`) and written **in key order in one write transaction** when the memory budget (half of `ARCADE_INIT_INDEX_MB`) or 4 GB of rows (`ARCADE_INDEX_INIT_FLUSH_MB`) is reached, every 15 minutes, on a stop and at the end. A filter of every key the store already holds is kept per table, so a new row reads the store only on a false hit (point 6) |
| journals, block lines | Made by the walk's own code per block (`journal::write`, the `ord.v1.block` row), through the same overlay |
| arcaded | A service thread builds an ord index more than 100,000 blocks behind the settled height (after an init install, or an index added late); the chain thread's walk of it stands back and carries on from the settled height. `chains.status` has `Index init · extract` and `Index init · ord` rows (at/of in blocks; a waiting row is 0 % of its real total, never 0 of 0). `arcade chain index init <key> ord` / `chains.index_init` builds by hand however near the tip. `ARCADE_INDEX_INIT=0` turns it off; a build that fails gives way to the walk |
| drive, pressure | Reads and writes go through the chain store's pace hook (the drive pacer with its pressure rule) and the CPU share. By the disk probe the address build joins on a slow or unmeasured drive and whenever the ord build shares its read, and looks each input up on a quick drive with nothing to share (`ARCADE_ADDR_JOIN` fixes it) |

**Where it departs from the design above, and why:**

1. **The first version (straight writes, no undo records) was no faster than the walk.** On the
   mini (NVMe), Pepecoin, both side by side: the pass reached block 300,488 after 315 s, the walk
   block 300,061 after 330 s; each wrote about 40 KB to the drive per inscription (~150 GB by
   block 300,000, 700–830 MB/s, half a core of CPU). The cost of the ord index is not the prevout
   lookups, it is a database page rewritten per row per commit. So the step §2.2 kept for "second"
   (hold the rows, write them sorted) was built at once, for every table rather than three.
2. **No separate J for ord, and W is part of the pass.** The address build keeps its own join
   and write steps (its `Addresses · 1–6` rows); ord's rows show as extract and ord.
3. **Fingerprints are 64 bits and unkeyed, not 128 keyed.** The live set counts rows per
   fingerprint, and the indexer's own code still looks rows up by the full outpoint, so two coins
   sharing a fingerprint can only make a transaction be read that then changes nothing. A crafted
   collision costs a read, never a row. Half the memory and half the stream.
4. **`C` rows carry no envelope or body**, only the candidate flag: the pass reads a mattering
   transaction from its block by (block number, position). That is a second read of those
   transactions (in block order), which on Pepecoin, where most transactions are inscriptions, is
   most of the chain once more. Carrying the raw candidates in the stream would remove it; not
   measured as the bottleneck on NVMe, likely worth it on a hard disk. (Removed since: "The pass no
   longer reads a block twice" below.)
5. **Block lines are not made in X** but by the walk's code in the pass (the block's hash comes
   from its height row); nothing to keep equal by hand.
6. **The live set does not spill.** When it passes its memory (half of `ARCADE_INIT_INDEX_MB`,
   at least a million coins) the build writes what it has and the walk takes over from there.
   The keys the store holds are kept as **split-block bloom filters** (`undo::KeyFilter`, 2 bytes
   a key, about 0.13 % false hits a filter), not a set of hashes (18 bytes a key): a false hit
   costs one store read, a miss is never wrong. They get a quarter of the budget, sized from the
   tables' rows and doubled as they fill (512 MB of an 8 GB box: up to about 250 M keys). Past that the
   largest takes the rest and its false hits grow (3 % at twice its size) instead of every row
   reading the store, as the hash set did past 30 M keys on 8 GB (Pepecoin, block ~304,853).
7. **X does not resume**: a stop during the read starts the read over (as the address join's).
   The pass resumes from its last write; a crash loses at most the last 15 minutes or 4 GB of rows.
   A write is one transaction, so the index is always whole at some height and the walk can take
   over at any time.
8. **Not built here**: the tx index from X, the cross-check of `by_script` against the coin
   set, the per-phase free-space check, chains on Shared storage (their index is walked).
   (Index files written directly by the build: built since, see "Index files written by the
   builds" below.)

9. **"Matters" has a third case the design missed**: a transaction spending a coin made
   earlier *in the same block* by a transaction that matters (inscribed and sent on in one
   block). The live set only learns of that coin after the block. The first real-data run
   left those moves out (Pepecoin: 13 inscriptions at a stale place, a few thousand rows
   wrong after them: `re` flags, block move hashes, token balances) while every synthetic test
   passed; the comparison against a walked index found it. Now every coin a mattering
   transaction makes counts as live for the rest of its block (too wide by the coins that get
   nothing: those spends are read and change nothing), and the test chain has the case.

**Measured** (2026-11-26/27, the mini: 32 cores, 121 GB, NVMe; Pepecoin to block 1,304,039,
ord with names, maps and tokens from block 186,920; `examples/ordbuild` in `arcade-ledger`:
`info | clear | build | compare`, on copies under `/home/mini/extras-check`):

| | time | |
|---|---|---|
| the walk (`backfill`, 500 blocks a write) | **4,792.8 s** | the oracle; every input's prevout looked up (35.3 M) |
| first version: the pass writing straight to the tables | stopped at block 306,989 after 686 s | the walk, side by side, was at 305,747 after 705 s: no faster |
| rows in memory, sorted writes of 4 GB, the store read for every row | 2,099 s | (its result had the same-block miss of point 9) |
| **as built**: + key hashes, + point 9 | **735.5 s** (6.5× the walk) | extract 21.5 s (14.0 s on a warm cache), pass 713.7 s of which 246.7 s in 8 sorted writes (98.8 M rows) |

The pass ran 20,173,370 of the chain's 28.3 M transactions through the index and looked up
148,404 spent values; 18,311,683 coins carried inscriptions at the end.

**Every row equal to the walk's** (`ordbuild compare`, both files read whole): the 17 ord and rider
tables (18,331,007 inscriptions and numbers, 18,328,402 places, 1,346,948 maps, 86,531 token
notes, the 997 unfinished chains with their 7,145 body pieces, …), the 1,117,120 journal records
of each of the four families (ord, names, tokens, maps), the index's height and where each
family's journals start.

What those numbers do not say: the runs shared the machine with each other, another walk of
the same chain and several builds (I/O pressure 40–70 % during most of the walk, about 10 %
during the last build), so the walk alone is quicker than 4,792 s (another walk of the same
chain that hour took 4,598 s); the built file is larger (66.6 GB against the walked 58.0 GB:
sorted writes into tables that already hold rows leave more free pages; a compacting copy
would give them back); nothing was run on a hard disk or on Dogecoin, and the arcaded service
(`ixinitsvc`: when it starts, the status rows, the walk standing back) is covered by unit tests
and the full suites, not yet by an install on a running arcade.

**Index files written by the builds** (2026-11-27, branch `team/ixdirect`;
`crates/arcade-chaindb/src/ixdirect.rs`, docs/INDEXFILES.md §10). W no longer writes the settled
rows of the big tables: with `ARCADE_IX_DIRECT` on (the default; `0` = the tables, as above) a
new address build by the join and a new bulk ord build write them straight into index files,
the same bytes a conversion of the tables would write.

| | |
|---|---|
| addresses (J) | The join keeps the rows at or below the files' height `F` (the end of the last whole range `UNDO_DEPTH` below the tip) in run files of their own, sorted by the files' keys: history by (script id, height, position), spends by the coin, the tx index rows as they are. When every spend is matched they are merged into `H`, `P` and `T` files, each read back whole, and switched on in the write that records the build's run files. `script_hist` and `spends` get the heights above `F` only (trimmed flags); `by_script` and `core.v1.txs` are whole, as before |
| ord (O, W) | Each sorted write hands `ord.v1.insc`, `ids`, `num` and `block` to sorted run files (`<chain>/index/direct-ord/`, recorded in STATE with the index's height in the same write) and everything else (`at`, `loc`, state, pending, riders, journals) to the store as before. The indexer reads a record or an id from the runs when it needs one (a filter and a sparse index per run in memory). At the end the runs are merged into `L`, `N`, `R` and `I` files; the rows above `F` and the records marked burned or lost after their range ended go to the tables; markers and trimmed flags in one write |
| the walk, new blocks | The ord index reads a settled row its table no longer holds from the files (`undo::Below`); so do the `ord.v1.types` build and the journal spot checks |
| a stop, a crash | The address join starts over (as before; its files with it). The ord pass goes on from its last write with the runs that write recorded. A pass that will not go on (bulk builds off, the live set too big) has its runs written out by whoever comes next: the pass, or the walk before its first block |
| status | `Index files · addresses` and `Index files · ord` rows in `chains.status`: waiting at 0 % of the heights the files will cover, then rows merged of rows sorted |

**Measured** (2026-11-27, the mini, Pepecoin to block 1,304,039; a copy of the converted chain
of INDEXFILES §9 under `/home/mini/ixdirect-check`, its files switched off, its ord and address
rows cleared, then `ARCADE_IX_DIRECT=1 addrjoin build` and `ARCADE_IX_DIRECT=1 ordbuild build`):

- **All 28 files (`H`, `P`, `T`, `I`, `N`, `R`, `L`; an era and three ranges each) are
  byte-identical (sha256) to the conversion's** of the same chain: 67,172,515 history rows,
  35,295,643 spends, 28,314,322 tx index rows, 18,330,979 ids, numbers and records, 1,113,080
  lines; 2.94 GB in all.
- Tables afterwards (MDBX pages in use): **39.6 GB against 56.7 GB** with every table written.
  Gone from the tables: `script_hist` 6,321 MB → 0.9 MB (12,799 rows above the files), `spends`
  1,345 → 0.4 MB, `ord.v1.insc` 6,755 → 0.2 MB (733 rows: 28 above the files, 705 marked since
  their range ended), `ids` 1,561 → 0, `num` 1,048 → 0, `block` 96 → 0.4 MB. Still there, as
  designed: `block_tx` 15.3 GB, the journals 13.0 GB, `at` + `loc` 5.7 GB, `by_script` 1.2 GB,
  `core.v1.txs` 0.9 GB. (The copy's file itself did not shrink: it was cleared in place. A fresh
  install was not measured.)
- The address build: **181 s** in all (the join 149 s, of which 54 s writing and reading back
  the three kinds' files; then address coins), 29 GB peak (page cache of the chain included).
- The ord build: **no clean time.** The run shared the drive with this branch's own test,
  clippy and release builds (one sorted write took 350 s under them where the others took
  10–60 s), and was killed twice by hand. What it did show: it went on from its last write both
  times (the second time with a newer build) and still ended with the converter's bytes; six
  runs of a kind were merged into one on the way (the example is built with the tests' limit of
  6, not 48); the last stretch alone, blocks 917,316–1,303,039, took 265 s: the pass 116 s, one
  sorted write 42 s, the files 107 s (37.8 M sorted rows merged, zstd 19, read back). The run
  files were 7.6 GB at their largest. In the mint waves the pass read the run files about
  1,600 times a second (rows the index asks for again: parents, earlier inscriptions); rows
  found are now remembered until the next write, which that run did not have: **to be timed.**

**The pass no longer reads a block twice** (2026-11-27, branch `team/ixv3`; point 4 above).
A 4-core, 8 GB arcade on a SATA SSD ran the pass at 2–16 blocks a second past Pepecoin's block
545,000, bound by the drive. What changed:

| | |
|---|---|
| X | For an index whose code is content with it (`Bulk::slim`: scriptSig ord, so Pepecoin and Dogecoin) a stream entry is the transaction **cut down to what the index reads**: its id, the outpoints it spends (the fingerprints follow from them), its outputs (value, script) and, for a candidate, input 0's script (the envelope piece). Other scripts, witnesses and signatures are left out. Each block's entries are one zstd frame (level 1). The address build's read writes the same entries when it writes the stream |
| O | A transaction that matters is built from its entry; the pass reads the stream front to back and holds one block of it at a time. Nothing is asked of `block_tx` |
| values | Still looked up (tx index, then the one output): only for the inputs before an input that carries an inscription. On Pepecoin 148,404 lookups for 20,173,370 transactions run (0.7 %) |
| Bitcoin-kind ord (Litecoin) | **As before**: no slim entries; a block with anything that matters is read whole with every prevout. Its rules need every input's value (offsets, fees to the coinbase), which wants a join of the spent values in X: not built |
| the address join | Reads the stored blocks once, in order, and joins by sorting: nothing to change. (Its other way, a lookup per input, is only chosen on a quick drive) |
| `ARCADE_INDEX_INIT_REREAD=1` | The path before: fingerprint entries, what matters read from its block. A stream of the older form (`ixstream1`) is thrown away and read anew |

**Not measured yet.** The comparison (the mini, a cleared copy of the direct-built Pepecoin
chain under `/home/mini/ixv3-check`, each build under `systemd-run --user --scope -p
MemoryMax=6G` with `ARCADE_INIT_INDEX_MB=2048`, the path before first) was cut off 4 minutes
into the first run: the mini left the network. What that run (the path before) showed until
then: the read of all 1,116,120 blocks took 14.5 s under the limit; the pass was at block
304,294 after 211 s, having read 33.6 GB from the drive; and **at block 304,853 the index's
keys no longer fit a quarter of the 2,048 MB, so from there the store is read for every new
row** (departure 6). An 8 GB arcade gets the same 2 GB by default (a quarter of its memory), so
that, and not only the second read of the blocks, is likely part of what bound the 8 GB arcade
to its drive; the slim stream does not change it. The stream's size on Pepecoin and the two
times are **to be measured** (`run.sh v2 ARCADE_INDEX_INIT_REREAD=1; run.sh v3` there).

**Tests** (`crates/arcade-ledger/tests/ord_bulk.rs`): a scriptSig-ord chain (single and
multi-piece inscriptions, an unfinished chain, moves on input 0 and on a later input, an
inscription sent to the fee, a reinscription, a coin carrying two, tokens, names, maps) and a
Bitcoin-kind ord chain (cursed, vindicated, a pointer, one sent to the fee, LTC-20): every row of
every ord and rider table, every journal record and the state rows equal to the walk's; the same
with a stop in the read, a stop after every 1, 3 and 40 stretches of blocks, a crash, no memory at
all (every stretch written at once and read back), and with the stream written by the address
build's read (whose address rows also equal the live ones). Both paths (the slim stream, and what
matters read from its block again) on both chains: in one go, with stops and fresh starts, and
with the path changed between a stop and the next start; the same rows, and by count nothing
read twice on the slim path.

## 3. Swarm fetch

### 3.1 What is fetched

Only pieces that already have a fixed id, so independent arcades can agree on them:

| Index | Unit | Id | Made by |
|---|---|---|---|
| ord, names, tokens, maps | an **index journal segment** (ARCADECHAIN §14.12: whole ranges, ≥ 16 MiB, cut by the journal's bytes) | Merkle root over the segment's raw bytes; the ARCADE catalog holds confirmed roots | every arcade whose journals run from the index's start (`arcseg::families`), walked or built here |
| addresses | an `H` or `P` **index file** (range or era, docs/INDEXFILES.md) | file id (header, row hashes, first keys) | every arcade that converted or built its files |
| tx index | **not fetched** | | X builds it in the same read; connecting blocks needs the table |

Journals are the history the tables are rebuilt from: a fixed segment never changes, while a
table copy (V1SHARE) is only the same on arcades at one height. A journal segment can also be
checked block by block against our own blocks (§3.4), a table copy only as a whole.

### 3.2 Fetching

As the init blocks phase: every arcade offering a unit at once (have-lists per chain, family and
range in `vx hi`; sealed replicas answer by opening their leaves), jobs sized by bytes, a failed
or refused piece goes to another holder, a holder that fails three times steps aside, pieces and a
have-bitmap in `<chain>.indexinit/fetch/` so a restart goes on. Only units whose last height is
≤ `S` are asked for, and each must end on our own block at its last height (journal: the block hash
in its last `ord.v1.block` line; files: the hash in the header).

### 3.3 Trust, per unit (the trust colours)

**Independent** = a different mesh key **and** a different network group (/16 IPv4, /32 IPv6),
as init's headers count sources: one host or one range counts once.

| Colour | When | The unit is |
|---|---|---|
| **green** | its root is confirmed in the ARCADE catalog, or **2+ independent arcades** announce the same id, or our own build made the same id | used |
| **yellow** | one source only | used, and its range is first in line for the background recompute. Shown, no alert |
| **grey** | no source | built locally |
| **red** | sources disagree on the id for the same range, a check in §3.4 fails, or the background recompute differs | not used (or taken out); the local build replaces it; the makers that offered it are named in status and events and never asked again. **The only colour that alerts** |

When two ids are offered for one range, the one with more independent sources is tried (the
catalog's confirmed root first), and the range is red until the recompute settles it.

### 3.4 Checks before use (against our own blocks)

**On every unit, in full** (cheap, from X's per-block sums, which run anyway):

- ord journals: every block's `ord.v1.block` line equals our line for that block (the whole
  envelope discovery, every block); numbers run without gaps or repeats; births per block equal
  the `ord.v1.num` rows the block adds; `next` at the end equals the count.
- `H` files: per height, the received amounts add up to our block's spendable outputs. `P` files:
  per spender height, as many rows as our block has inputs.

**Spot checks** on blocks we pick at random (our own randomness, after the unit is in):

- ord: a picked block is run through the walk's code on our stored block, with the state before
  it read from the fetched journals themselves (the fold's sorted runs answer "the value of this
  key as of height h−1"), and its journal record must come out byte for byte. A forged move,
  number, owner or token transfer in that block is caught.
- addresses: a picked height's rows are recomputed (prevouts looked up for that block only) and
  compared while the adoption read (`Reader::verify`) passes through the file.
- 1,000 blocks per chain plus every block of a unit that is yellow: a forgery touching 0.5 % of
  blocks is caught with 99 % probability; anything smaller is left to the recompute.

### 3.5 Building from what was fetched

- ord: the tables are the fold of the journals: every journal row as (table, key, height, value),
  sorted by (table, key), the last height's value kept (gone when it is gone), written in key
  order. Segments are read in parallel; nothing needs height order. Missing segments from height
  `h` on: fold up to `h − 1`, then the O pass from `h` (the fold is its starting state).
- addresses: files are adopted as INDEXFILES §3 adopts them (read whole, `.ok` mark), the
  marker set at their last height and the trimmed flags set, so the readers take those heights
  from the files only; the tables hold the heights above. Address coins come from the local coin
  set (X's `M` minus spends, or the init build's `by_script`).

### 3.6 Background recompute ("verified")

The local build (§2) runs afterwards at low priority (drive pacer, CPU share), yellow ranges
first, and compares its own journal segments and file ids with the fetched ones. Equal: green,
"verified". Different: red, the local rows replace the fetched ones (the same switch as a copy),
the makers are named. Until then the status says "fetched, n of m units green, verifying x %".

### 3.7 As built on the test branch (`team/extras-fetch`, 2026-11-26; not in arcaded)

Code: `crates/arcaded/src/xfetch.rs` (the swarm, the checks, apply and recompute in arcaded; tests in
`xfetch/tests.rs`), `crates/arcade-chaindb/src/ixfold.rs` (fold, spot checks, recompute, address files adopted),
`ixfile::Skeleton` (a file checked without its blocks), `arcade_ledger::ord::block_line` (our line of a block),
`crates/arcade-ledger/tests/ord_fold.rs`, `crates/arcade-chaindb/src/tests/ix.rs`
(`fetched_address_files_are_adopted_before_the_build`).

**Wire: frame `xf`, version 1** (`v`; a frame of another version is ignored, so mixed links are safe):

| Op | Head | Blob |
|---|---|---|
| `hi` | `{v, nets: {net: {s: [[family, first, last, bytes, root hex, made]], x: [[kind "H"/"P", first, last, bytes, id hex, checksum hex, made]]}}}`, on link-up and on change | |
| `g` | `{v, id, net, u: "s" (segment piece) / "k" (file skeleton) / "x" (file piece), w: family or kind, a, b, r: root or id, s: checksum, i: piece}` | |
| `gb` | `{id, seq, end[, err: "busy" / "gone"]}`, 60 KiB slices | the answer |

- **Segment pieces** are runs of 8,192 leaves (1,040,384 bytes). The catalog's tree (RFC 6962, split at the largest
  power of two) makes every whole aligned piece a subtree and the last one too, so a piece's answer, `u16 LE count |
  that many path hashes | the piece's bytes`, is checked on its own: the piece's subtree root with the path must lead
  to the segment's root (`merkle::verify` over the piece roots). The holder needs only the piece roots, made with one
  read of the segment (in the background, not on a link's thread: until then it answers `busy`).
- **Files**: the skeleton (`header | footer | trailer`, checked: checksum, file id, offsets, first keys) first, from
  any holder, then pieces of whole blocks of about 1 MiB (`Skeleton::pieces`), each block checked against the
  skeleton's row hash, filter hash and first key, and its filter rebuilt. Pieces come only from holders announcing
  the same checksum: the id doesn't cover the block offsets (another zstd build may compress differently).
  The skeleton and the block checks hold for every kind, the ord kinds of docs/INDEXFILES.md §9 too (rows of their
  own size: a block's rows must split into exactly its row count); only `H` and `P` files are offered so far.
- Limits as `vx`: 6 answers at once, 240 a minute per asker (`busy`), 4 pieces in flight per holder, a piece lost
  after 120 s, a holder silent for 15 min let go, a holder whose pieces fail their check three times steps aside.
- `made: false` for a unit this arcade fetched (and hasn't recomputed): it serves pieces, its word doesn't count.
  Fetched ord journals are not offered or attested to the ARCADE catalog either (`arcseg::families`) until the
  recompute here made the same records.

**When**: the ord index (with its riders) when its next height is 20,000 or more below the settled height (also
right after an init install with it: it is then at nothing); address files while the Addresses index waits for its
build from the stored blocks and that build hasn't begun. The ord walk and the address build wait while units that
would cover them are coming in (at most 15 minutes with no piece). **Off by default** until it has run between real arcades
(so far only the in-process three-arcade tests; every timed run had it off). On: `ARCADE_INDEX_FETCH=1` or API
`chains.index_fetch_set {on: true}`; `ARCADE_INDEX_FETCH=0` keeps it off. Status: `chains.index_fetch_status {key}`, and `index_fetch`
(colour and a line) in chain status.

**Apply**: ord journals are folded in height order from the index's next height (whatever was walked stays): a green
unit in one write with about 1,000 random blocks per chain run through the index's own code; a yellow unit every
block run through it, 500 blocks a write. The records become this arcade's journal rows. Address files that tile
`0..=F` for both `H` and `P` go to `index/` with `.ok` marks, the markers and trimmed flags are set, the build reads
the blocks above `F` only, and address coins come from the whole coin set (`addr_coins_from`). **Red after use**: a
recompute that differs resets the ord index (rows, journals, height) and it is walked again; the makers are named.

#### What the build showed

1. **"Fold sorted by key, nothing needs height order" (§3.5) is not what was built.** The spot check needs the state
   just before a block, which a key-sorted fold doesn't have; and the fold must start from wherever the walk is. The
   fold is in height order (one put per changed row and block; journals are after-values, so it equals the key-sorted
   fold's result). For Dogecoin's ~60 GB of journals that is more writes than the sorted fold; measure on Pepecoin.
2. **"Background recompute, yellow ranges first" (§3.6) can't be done range by range** without the state before each
   range. As built, yellow units are recomputed in full *while they are folded* (every block run through the index's
   own code, as §3.4 asks for yellow units), and the background recompute walks the whole index again from its start
   into a scratch database (`<chain>.indexinit/recompute`), at the walk's pace, until the local bulk build (§2)
   replaces it (`xfetch::build_locally` is the hook).
3. **Disagreement**: §3.3 says the better-backed id "is tried" while the range is red. As built a red slot takes
   nothing until the walk passes it (the fold carries on from there with the next units); with a catalog root, the
   catalog decides (green) and makers of other ids are named. Naming makers of a disagreement without the catalog
   waits for the recompute.
4. **Red after a fold costs a rebuild from the start.** Rows written under fetched records can't be told apart once
   folded, so a differing recompute resets the whole ord index. A cheaper path (fold back to the unit before, from
   the journals) needs a reverse fold.
5. **Address files and the ord "numbers" check**: the numbers check runs for scriptSig ord only (Bitcoin-kind ord has
   cursed numbers); the line check runs for every ord chain. `H` checks skip height 0 (genesis outputs are never
   indexed). Rider families (names, tokens, maps) get the form checks and the spot checks, no check of their own.
6. **Independence uses the link's address group**: an arcade heard only over a relay (no direct address) counts as its
   own group by its id, so one host behind many relayed ids could look like several makers. Same as init's headers.
7. **A segment holder reads the whole segment once** to lay out its piece roots (kept for the 8 last served). A big
   single range (hundreds of MB of journal in one range) makes that slow the first time; the asker waits `busy`.

## 4. Reorgs

- Nothing is built or fetched above `S` (1,000 below the tip at the start). The chain itself can't
  disconnect that deep (it keeps no undo records below `UNDO_DEPTH`, and after an init install none
  below the init tip), so no reorg reaches what was built. Blocks that arrive meanwhile wait for the
  walk, which keeps undo records as today.
- Every unit is checked to end on our block at its last height; a unit on another branch is red.
- If a reorg ever did reach below `S` (an operator's invalidate), journals make it cheap: the
  index's state at any height is the fold of its journals to that height, so it goes back to the
  fork by folding, then walks; no rebuild from the start.

## 5. Resume after a restart

| Phase | Kept | After a restart |
|---|---|---|
| X | run files per span, recorded in STATE `ixinit` (as `addr_runs`) | finished spans are kept, the rest read again |
| J | the merge position, saved every 50 M rows | goes on from it |
| O | every 10,000 blocks (and on stop): the live set and pending to scratch, the tables and journals to that height, in one write with `ixinit.ord_to` | goes on from the next block |
| W | merge position per table (rows are put, so writing a row twice changes nothing) | goes on from it |
| fetch | pieces and have-bitmap | goes on; a holder silent for 15 min is let go |

Scratch from a build of another `S`, key or format is deleted. A failure a retry can't fix (a spend
with no coin, a fetched unit failing a check twice from every source) stays in status with its
reason; anything else is tried again after 10 minutes, as init.

## 6. Disk and memory

Free room is checked before each phase (the estimates below, plus `ARCADE_INIT_FREE_GB`); the
build waits and says what it needs, as init does. Peak = scratch of the running phase + the
tables written so far. Run files are zstd-1 (~2×).

| Dogecoin (estimates: ~400 M transactions, ~1.0 G inputs, ~1.2 G outputs, ~180 M inscriptions) | |
|---|---|
| X runs: M ~25 GB, S ~45 GB, R ~30 GB, I ~28 GB, C ~5 GB (T ~16 GB when needed) | ~135 GB |
| J scratch (the sorts of S, removed as they merge) | +~30 GB at most |
| ord tables + journals | ~104 GB + ~60 GB |
| address tables (or files: ~45 GB) | ~260 GB |
| **peak** (runs + join scratch + every table) | **~0.6 TB**; with address files ~0.35 TB. Runs are deleted as each index finishes |
| memory | live set ~7 GB in memory, else on disk; sorts 256 MB per sorter |

| Bitcoin (~1.2 G transactions, ~3.1 G inputs, ~3.3 G outputs; ord when an indexer exists) | |
|---|---|
| X runs | ~380 GB |
| address tables (files: ~110–135 GB) | ~0.7–0.95 TB |
| **peak** | **~1.4 TB**; with index files ~0.6 TB |

## 7. Time (estimates; the timing lines of the first runs replace them)

Every phase writes an `init timing` line (as init: rows, blocks, MB/s), kept in STATE and shown.

| | Dogecoin, 8 cores, NVMe | Dogecoin, 4 cores, hard disk | Bitcoin, 32 cores, NVMe | Bitcoin, 4 cores, hard disk |
|---|---|---|---|---|
| X (one read of the blocks) | 15–30 min | 1–6 h (read rate; node 2's tx index pass shows the risk) | 1–2 h | 4–10 h |
| J | 20–40 min | 2–4 h | 1–2 h | 8–16 h |
| O (ord) | 30–60 min | 2–5 h | (no Bitcoin ord yet) | |
| W (address tables / files) | ~1 h / 15 min | 3–6 h / 1 h | 3–5 h / 1 h | 1–2 days / 4–8 h |
| W (ord tables + journals) | 30–60 min | 2–4 h | | |
| **all three indexes** | **~3–4 h** | **~10–25 h** | **~6–10 h** | **~2–3 days** (files: ~1 day) |
| today's walks | days (ord on one machine: days; addresses: days) | weeks | days | weeks |

**Swarm instead** (Dogecoin, ord journals ~60 GB and address files ~45 GB to fetch): at 50–100 MB/s
from several arcades, ~20–40 min of download, then the fold and the table writes (~1 h NVMe, 3–5 h
hard disk), usable then; the recompute follows in the background. On a fast machine the local build
is nearly as fast; the swarm matters for hard disks and small machines, and its agreement is a
cross-check between arcades either way.

**First measurements (PR 1, the mini, Pepecoin to 1,304,039, cold cache, 8 reader threads):**

| | join (X + J) | lookup per input (the older path) |
|---|---|---|
| whole address build, NVMe | 523–527 s | 501 s |
| blocks covered in 30 min, simulated hard disk (8 ms reads) | 723,000 | 303,500 |

On NVMe the two paths are even (the join is ~5% slower: it writes and sorts its runs, where the
lookup's random reads cost little). On the slow disk the lookup stalls around blocks 290k–310k, where
each block's inputs spend coins from transactions of up to hundreds of MB that it reads at random,
while the join reads each block once in order and has 2.4× the blocks behind it at the timeout. The
join stays the default (`ARCADE_ADDR_JOIN=0` turns it off). Rows are identical by both paths and to
the walk (Pepecoin, Luckycoin, a test chain: every row of history, address coins, spends and tx index).

**The init build's own reads, one pass** (crate::initpass): the build read every stored block three
times (tx index, rules check, coin set) and looked up each input's spent coin in the tx index for
the rules and again for the coin set. Now readers read each block once (tx index runs), one replay
in height order keeps the coin set in memory and hands each block with its spent coins to the rules
checkers. The mini, Pepecoin 1..=1,304,039, cold cache, 4 rules threads, nothing written
(`examples/initpass`):

| | steps one by one | one pass |
|---|---|---|
| tx index rows read and sorted | 86 s | (in the pass) |
| rules check / coin set derived (side by side) | 250 s / 249 s | (in the pass) |
| **all three** | **360 s** | **128 s** (pass 114 s) |
| peak memory | 9.1 GB | 6.3 GB |
| tx index rows · digest | 28,320,581 · 09228d6a… | same |
| coin set · digest | 20,432,857 · 48fcfc05… | same |
| rules: blocks · inputs · broken | 1,304,039 · 35,305,848 · 0 | same |

A coin set over its memory budget (ARCADE_INIT_COINS_MB) stops the pass's coin and rules part where
it passed it. Since 2026-11-25 the pass then writes the coins and every later output and spend to
sorted runs, and the build joins them (crate::initjoin, the J phase of §2 for the coin set and the
rules: no lookup per input; INITSYNC.md "Speed" has the measurement: same digests as above with a
400 MB budget, 245 s). With `ARCADE_INIT_JOIN=0` the pass reads on for the tx index only and the
build does the rest the older way (rules from there, coin set on disk). `ARCADE_INIT_ONE_PASS=0`
turns the pass off.

## 8. Build order (each a PR, after approval)

1. **X + J for the tx index and addresses**: `crates/arcade-chaindb/src/ixinit.rs` (spans, run
   files, resume, joins), table writes through `addrbuild::merge_into`; tests equal to the
   walk-built tables; real pep/lky/flop on the mini.
2. **Index files written directly** by the build (`H`/`P`/`T`), ids equal to `ixconv`'s.
3. **O for ord + riders**: the per-transaction code split out of `OrdIndexer::connect` and
   `connect_ord` behind a state trait (the walk keeps using it), candidates in X, the ordered pass,
   journals; tests walk vs build on every table and journal record; real pep against the mini's
   walked ord index.
4. **Hooked into arcaded**: after init `done` and on `chain index add`, status rows, CLI/API,
   drive pacer, disk checks, timing lines.
5. **Swarm**: have-lists, fetch, the trust colours, the full and spot checks, the fold, adoption of
   files with the trimmed flags.
6. **Background recompute** and the red path.

Later: X shared with the init build itself (one read of the blocks for the tx index, the coin set
and the indexes; J replacing `DiskReplay`'s lookup per input).

## 9. Open points

1. **Trust floor.** SWARM §3.2 says agreeing holders prove availability, not correctness. Here
   two independent arcades are enough to *use* a unit (the user's rule, as INDEXBOOT's), because
   it is checked in full where that is cheap, spot-checked against our blocks, and recomputed
   locally. Should a release-signed or catalog-confirmed root be required before an index answers
   anything that moves money (token transfers, sends of inscribed coins), with yellow/green units
   only shown?
2. **Address files only below `F`** (trimmed flags) needs the readers to page history by position
   (INDEXFILES §7); until then an address with a very long history is slow in the explorer.
3. **Journal sizes** are estimated (~60 GB for Dogecoin ord); the first build measures them.
4. **Chains whose ord journals the catalog doesn't list** (not listed on mainnet, or arcades that
   started their index from a copy) can only use 2+ agreeing arcades, not the catalog.
