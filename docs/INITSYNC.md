# Init installs: store first, build in bulk

*New to this? Start with the readable guide: [INITSWARM.md](INITSWARM.md).*

Status: **built on `team/init-sync`, every chain with a checkpoint on `team/all-chains`; the default where the chain allows it on `team/init-default` (2026-11-23); picked automatically per drive and chain on `team/init-auto` (2026-11-25). Not yet run to the end against Bitcoin or Dogecoin mainnet.** 2026-11-22.

```
arcade chain add btc                   # the default: init where the chain allows it, plain on a slow disk for a big chain
arcade chain probe                     # what the default reads: this arcade's drive (spins? random reads/s)
arcade chain add btc --init            # init or a refusal with the reason
arcade chain add btc --no-init         # a plain install: blocks connected one after the other
{"cmd": "chains.add", "key": "btc"}                 # API: the default (init_auto says why)
{"cmd": "chains.add", "key": "btc", "init": true}   # API: init or refuse
{"cmd": "chains.add", "key": "btc", "init": false}  # API: plain
```

**The default.** A new install that doesn't say (chains.add with no `init`, the app's Install
button, the startup chooser's queue) is picked automatically (crate::initauto): init when `check`
allows the chain and mode (the table below; mode full or chain), **except** plain where init's build
would be mostly random reads on a slow disk. A plain one where `check` refuses. chains.add's answer
says which: `init_install` true or false, `init_why_not` with the reason when the default is plain,
and `init_auto` with what the choice was made from. An installed chain, the home chain and the
ARCADE chain keep their own installs. Asked for explicitly (`init: true` or `false`, `--init`,
`--no-init`) the choice is the caller's, as before. `ARCADE_INIT_DEFAULT=0` in arcaded's
environment turns the default off (always plain); `ARCADE_INIT_AUTO=0` keeps init the default but
turns the automatic choice off (init wherever `check` allows it, as before 2026-11-25).

How the automatic choice is made (provisional, 2026-11-25; retuned as A/B results come in: the
constants and the rule table are in `crates/arcaded/src/initauto.rs`):

- **The drive probe** (crate::diskprobe, `chains.probe`, CLI `arcade chain probe [mount|home]`):
  for the drive the chain goes on, Linux's `/sys/block/<disk>/queue/rotational` (a partition
  resolved to its disk; LVM, LUKS and RAID to the disks under them, spinning if any spins; a loop
  device to the disk its file is on; btrfs through its mount's source; not trusted on a virtual
  machine, where virtio disks often say "spinning" on SSD storage), plus a short timed test: a temp
  file of at most 64 MB written and synced in the chain's folder (or the nearest folder above it),
  then 4 KiB reads at random places, one at a time, for at most 1 s, with the page cache bypassed
  (O_DIRECT, else `posix_fadvise` DONTNEED), then up to 0.5 s read in a row. The file is removed at
  once; the whole probe takes about 1–3 s. One probe at a time, kept per device until arcaded
  restarts (`chains.probe` with `fresh: true` measures again, at most once a minute). Any error
  gives "unknown", never a failed install. chains.add and the startup chooser measure when nothing
  is kept yet; `chains.list` only reads what is kept (and starts a probe of this arcade's drive in
  the background the first time), so its rows say "not measured" until then.
- **HDD-class** = the disk spins (on a real machine), or fewer than **400 random reads/s**
  (measured with the probe: a busy shared 8 TB HDD 17–27/s, a SATA SSD under LVM ~10,200/s, an
  NVMe SSD ~19,000/s).
- **Large chain** = **64 GB** or more for the mode, as arcades report it (`sizes.modes[mode]`).
- **The coin set** is taken as 1/32 of the chain's bytes, the same estimate the build uses to
  decide whether it derives the coins in memory: it fits when `ARCADE_INIT_COINS_MB` (default
  4096, at most three quarters of MemTotal) is at least that.

| Rule (first that applies) | Choice |
|---|---|
| `check` refuses the chain or mode | plain, with check's reason |
| the drive isn't measured, or nothing could be told | init (the old default) |
| SSD-class drive | init |
| HDD-class, no size reported for the chain | init |
| HDD-class, chain under 64 GB (Pepecoin, Luckycoin, Flopcoin) | init |
| HDD-class, large chain, coin set fits `ARCADE_INIT_COINS_MB` | init (coins worked out in memory) |
| HDD-class, large chain, coin set over `ARCADE_INIT_COINS_MB` | **plain** (provisional) |

Why this way: init is at least as fast as plain on SSDs (Pepecoin on a SATA SSD: 0.79x before the
speed fixes, ~1.0–1.11x after), and expected to win clearly on big chains there. Its weak spot is
a slow disk: on a busy shared 8 TB HDD the Dogecoin tx-index pass took 17 h 46 m (~4–5 h on an
SSD), and when the coin set doesn't fit in memory the coin derivation does one random read per
spent coin. Plain is chosen only where all three meet. The reason says what would make it init
instead (an SSD, or the `ARCADE_INIT_COINS_MB` this machine could hold), and `init: true` always
gets init. Example of `init_auto`:

```
{"choice": "plain", "rule": "slow_drive_large_chain", "provisional": true, "drive_class": "hdd",
 "why": "plain (provisional): a slow drive (27 random reads/s, sdb spins), a large chain (180 GB) and a coin set (~5.6 GB) over the coin memory (4.0 GB, ARCADE_INIT_COINS_MB): ...",
 "probe": {"disk": "sdb", "rotational": true, "reads_per_s": 27, "seq_mb_s": 1.5, "write_mb_s": 31.1, "file_mb": 40, "direct": true, ...},
 "chain_bytes": 193273528320, "coins_bytes": 6039797760, "coins_budget": 4294967296, "mem_total": 49392123904, ...}
```

**An operator who already runs the coin's Core** is asked in the app's installer ("Do you already
run Dogecoin Core on this computer?"). Yes, with its data folder: `chains.add` gets `core_dir`
(CLI `--core <datadir>`), the folder is checked at once (a Core datadir of this chain, not pruned)
and read in place when the install starts (`chains.copy_from_dir`, crate::localcopy), which is
faster than any download. That Core must be stopped by then; if it isn't, the install carries on
from the network and the event log says why. `chains.list` says per chain whether a new install
on this arcade's own drive would be an init install (`init_install`, with `init_why_not` and
`init_auto` as in chains.add's answer), for the installer's wording. A chain added on another
drive is decided for that drive when it is added.

**Which chains:** those with an **init checkpoint** in the release (`ChainParams::init_checkpoint`),
no proof of stake and no MWEB. `chains.add` with init refuses the others with the reason (by default they install plain):

| Chain | Init | Checkpoint (height) | Sources | `min_chain_work` |
|---|---|---|---|---|
| btc | yes | 691,719 | Core 22.0 `defaultAssumeValid`, two explorers | Core 22.0 |
| pep | yes | 1,300,000 | pepecoind on node 2 and node 3; pepeblocks.com, pepeplorer.com | Pepecoin Core (block 327,239) |
| peptest | yes | 1,570,000 | node 2's arcade; pepecoind testnet on node 2 and node 3; testnet.pepeblocks.com | Pepecoin Core testnet (87,222) |
| doge | yes | 4,800,000 | node 2's arcade (Dogecoin headers); blockchair.com, blockcypher.com | Dogecoin Core (5,050,000) |
| lky | yes | 1,180,000 | luckycoind on node 2; luckyscan.org | Luckycoin Core (620,035) |
| flop | yes | 930,000 | flopcoind on node 3; explorer.flopcoin.net | Flopcoin Core (111,006) |
| dgb | no | — | two explorers agree (24,580,000), but none of our reachable nodes holds DigiByte mainnet | Core has none (0) |
| dgbtest | no | — | only node 2's arcade; no public explorer or Core checkpoint for testnet26 | Core has none |
| ltc, ltctest, jkc | no | — | MWEB: the extension block can't be checked yet (below) | |
| kot | no | — | proof of stake after 1,000,000 (below) | |
| shic, bel, wjk | no | — | no chain data of ours to check a recent hash against (Bells' node is stopped) | |

The checkpoint is the **trust floor**. `min_chain_work` alone is weak on the small merge-mined
chains: a big Scrypt pool makes their work cheaply, so a few sources could feed a made-up chain
with enough of it. A made-up chain can't run through a block the release names. Headers at the
checkpoint's height must be that block (as with any checkpoint), no branch may start under it,
and the headers phase is done only once the best header chain runs through it. Unlike the older
`checkpoints`, it is **not** an assume-valid point: scripts under it are still checked
(`ChainParams::assume_valid` reads only `checkpoints`). Each hash comes from at least two
independent sources: our own nodes' chain data (read only) plus the coin's Core source or a
public explorer. A chain where that can't be done stays refused, with the reason given. Where the
coin's Core has an `nMinimumChainWork`, it is set too.

A proof-of-stake chain (Kotia after block 1,000,000) stays refused: its stake (kernel hash,
coin age, block signature) is checked only when a block is connected, which an init install never
does for the blocks it builds, and those checks are not small enough to add to the stored-block
checks. MWEB chains (Litecoin, its testnet, Junkcoin) stay refused: the bytes after a block's
transactions are stored and served as part of the block, but nothing checks them. Their header
could be checked against the HogEx output, but not their body: its roots are MMR roots over every
MWEB output and kernel ever made, which needs the whole MWEB state.

**AuxPoW chains** (doge, pep, peptest, flop, shic, bel, lky, jkc): the parent's proof of work is
hashed with the chain's own algorithm from its params (`params::auxpow_parent_algo`), in one
check shared by the header sync, the stored-block checks and borrowing (`check_auxpow_proof`).
AuxPoW headers are large (the parent's coinbase and two merkle branches), so a source may send at
most 16 KiB of headers per new header it brings in a round, plus one full message (32 MiB); past
that it is left out of the round.

**DigiByte** (when it gets a checkpoint): multi-algo headers are checked as in a normal sync.
Headers of the algorithms not implemented here (Groestl, Qubit, Odocrypt) count the minimum work,
so DigiByte Core's chainwork (a geometric mean over all algorithms) can't be compared with ours,
and DigiByte gets no `min_chain_work`: the checkpoint is its floor. The low-work-branch check keeps
the best chain's header at every 1,000th height instead of every height's work (32 bytes a
height, ~0.8 GB on DigiByte's 24.5 M); the list of blocks still to fetch is still one entry per
height (~0.9 GB at the start of a DigiByte install).

## Why

The normal sync downloads in parallel (`psync`) but hands every block, in height order, to one
writer that spends coins, checks the rules and runs every index in the same commit
(`connect_one`). On Bitcoin that writer is the whole story: the first sync took days. An init
install splits the work into passes that each do one thing over the whole chain, most of them in
parallel or as sorted bulk writes.

## Phases

STATE `init` (in the chain's own store) holds the phase. Every phase carries on where it was after
a restart. `arcade chain status <key>` shows a row per phase (`Init · headers`, `Init · blocks`,
`Init · build`) and the status JSON has `"init": "<phase>"`.

| Phase | What happens | Checked here |
|---|---|---|
| **headers** | Headers from up to 8 P2P peers (one per /16 or IPv6 /32) and the arcades offering the chain over bk. Each source is asked with a locator along our *best header* chain (the tip is still genesis). Then each is asked what follows our best header's *parent*. | Every header: link, proof of work, difficulty step, median time, future time (the normal header checks). Done only when **3 independent sources** answer with our best header itself, **and** its total work is at least the chain's `min_chain_work`. An empty answer never counts, nor a source on another tip, behind us, failing, or sending a bad header. Sources are keyed by network group (/16, IPv6 /32), P2P peers and arcades alike (an arcade by its address, resolved): one host, or one range, counts once however many ports or arcade ids it shows. **And the best header chain runs through the release's init checkpoint.** **Header spam:** a source that sends more than 20,000 headers in a round on a branch with less work than ours at the same height (or, past our best header, less work than it), or more than 16 KiB of headers per new header it brings (plus one full message), is left out of the round; no branch may start under the init checkpoint. |
| **blocks** | Every block on the best header chain not stored yet, fetched from every source at once (arcades + 24 P2P peers, as psync), **in any order**. Each worker checks and stores its own job (`ChainDb::init_store`). Nothing is connected, no index is touched. (Most of them are already stored by then: blocks are stored while the headers come in, below.) Then **headers again**: the two repeat until a headers round with agreement finds every block the build needs stored (below: the newest blocks may still be missing). | The block is the one asked for (hash), rebuilds byte-identically, coinbase first, merkle root = header's, no mutated tree (CVE-2012-2459), **no bytes after its transactions** (except Litecoin's MWEB block), **its own AuxPoW proves the work** (merge-mined chains: it is the copy kept and served), and **where SegWit is on at its height, the witness commitment matches** (a copy with witnesses stripped has the same txids and merkle root, so only this catches it). A refused or missing block goes back in the queue for a source that hasn't failed it yet; a source that refuses, leaves out or fails three batches in a row, or has failed every job left, steps aside. A round with no source working for 6 minutes ends and starts again. |
| **build** | (1) the stored blocks join the main chain (HEIGHT rows); (2) the tx index in one sorted pass (`write_txs_for`); (3) the coin set derived from the blocks (in memory up to `ARCADE_INIT_COINS_MB`; past it, by a sorted join of every spend to its coin, below, or with `ARCADE_INIT_JOIN=0` the older `DiskReplay`), **while** every block's rules and scripts are checked on every core; (4) only once both passed, the coin set is written (`apply_coin_diff`); (5) the tip moves to *best − 288*. | Every input spends a coin made before it (an earlier block, or an earlier transaction of its own block) and not spent before (else the build stops); the chain's coin and block rules (`value_rules`, `block_rules`: subsidy, fees, maturity, sizes, sigops, BIP34, lock times, versions, scripts with the flags of their height above the newest checkpoint, or all with `ARCADE_VERIFY_ALL_SCRIPTS=1`; Bitcoin's one checkpoint is a header fence only, so all). A block the rules refuse is **dropped and fetched again once** (its body may be a source's damaged copy): its rows go, the phase goes back to blocks, and the build starts over from step 1 (STATE `init_refetched` lists them). Refused again, it is the chain's own: the build stops. |
| **done** | The normal sync connects the last 288 blocks (with undo records, so the tip can reorg as usual) and follows. The address index and the protocol indexes are built from the stored blocks by their existing backfill paths (STATE `addr_backfill` from 1, the index walks). | As any sync. |

Each build step is recorded in STATE `init_built` once done (`main`, `txs`, `coins`, `rules`); the
rules check also records how far it got (`init_rules_to`). A build stopped half way redoes only
the step it was in (scratch from an earlier run is removed at the start: sorts and the coin
derivation start over). A build that fails on something a retry can't fix (a block refused again
after it was fetched again, a spend of a coin that never existed) stays in `build` with the reason
in `init_note` until the arcade restarts; any other failure (the disk, a read) is tried again
after 10 minutes. Nothing is half-moved: no coin is written before the rules passed, and the tip
stays at genesis.

**Scratch space.** The build's scratch is a folder beside the chain's own (`<chain>.initsync`), so
on the drive the chain was put on, not the arcade's home drive. Before the build it checks there
is room for the steps left (the tx index sort ~6% of the chain file, the coin set derived on disk
~90% with the sorted join, ~65% once the rules are checked, ~55% the older way, unless
`ARCADE_INIT_COINS_MB` holds it in memory: over 1/32 of the chain file) and waits,
saying how much it needs, until there is. Removing the chain removes the scratch; a chain in an
init install can't be moved to another drive until it is built. `ARCADE_INIT_COINS_MB` is taken
as at most three quarters of the machine's memory (MemTotal; a cgroup's MemoryMax is not read)
and at most 1 TB.

**Removing or stopping.** Store-only workers write nothing once their round is stopped, the build
checks for a stop between its steps and before the tip moves, and `chains.remove` waits (up to
half an hour) for the init phases to leave before it deletes the chain's file.

## Until it is built the chain is not used

- Its coins and addresses are not answered: `ChainDb::coin`, `coins_for_script`,
  `balance_for_script`, `history_for_script` and `spender` return an error while STATE `init` is
  not `done` (so balances, sends, claims, swaps and the rest refuse rather than read a coin set
  whose rules aren't checked yet); the Explorer answers nothing from the chain and the RPC
  (`call_on`, also what borrowers ask) answers -28 "in an init install".

- Its tip stays at genesis: no coins, so no balances from it; `far_behind` is true, so the
  arcade borrows the chain (as any chain catching up).
- It is not lent (coreshare `lent`), not announced in bk `hi`, and bk `hq`/`bq` answer "not held".
- No copies: `chains.copy_start`, `copy_from_dir` and `share.install` refuse while it runs, and
  `v1copy::checkpoint` only runs in the normal loop after it.
- The sync watchdog counts it as held (no stall alarms while it stores).

## When the build starts (no chasing the newest blocks)

The build builds to the best header less 288 (`TAIL`); the normal sync connects the rest. So the
build only needs the blocks up to there. After a headers round with agreement (3 sources, the
work, the checkpoint), the phase goes to **build** as soon as every block up to that height is
stored and the blocks still missing are the newest ones only: a run up to the best header
(`Lacking::ready`). Those are the normal sync's after the build. Before, the phases repeated
until a headers round found nothing new at all: on Dogecoin (one-minute blocks) every round took
1.5 to 2.5 minutes and found the 1 to 5 blocks that came during the one before, so after its first
blocks round (6,471,162 blocks in 2 h 56 m) it went round 30 times (2 h 46 m) before a round
happened to find none. Now that is one more headers round (minutes), then the build.

Why only a run at the top: blocks are numbered by height (below); the normal sync numbers the
blocks it stores next in the order it connects them, which is height order only if every block
it fetches lies above every stored one. A gap lower down is filled by the blocks phase first, as
before. Nothing about the trust changes: the build still only starts from a headers round with
agreement, work and the checkpoint, and builds only up to a height under its best header; the
build's first step still refuses to start if a block under its target isn't stored.
`ARCADE_INIT_UPTO` is as before (store up to that height, never build).

## Blocks during the headers

The headers phase is one source at a time, header after header (Dogecoin: 6.47 M AuxPoW headers
in 2 h 40 m), and the blocks used to wait for all of it. Now, while a headers round runs, a
second thread stores the blocks of the headers already stored, as in the blocks phase (the same
`psync::run_store`, its own connections: the arcades offering the chain and 24 P2P peers, store
only, any order, each block checked against its header):

- Along the best header chain as it is at that moment, from height 1 in the first round (in a
  later round, from where it started), up to `EARLY_MARGIN` (2,000) under the best header the
  round has reached so far, and never above `ARCADE_INIT_UPTO`.
- Store rounds start once at least `EARLY_MIN` (20,000) heights are ready: one walk down from
  the best header finds the blocks not stored yet, stored in rounds of at most `EARLY_MAX`
  (250,000); then the same again from where they ended, with the headers that came in meanwhile.
- When the headers round ends, the store round running finishes (none starts); the blocks phase
  then fetches whatever is still missing, as before. A store round that ends early (no source,
  the drive too full) ends the early blocks for that round; the blocks phase sees to it.
- Timing: `blocks during headers round N: ...` (blocks, MB, store rounds). Status shows the
  blocks stored meanwhile on the `Init · blocks` row.

**The trust model is the same.** Agreement, `min_chain_work` and the checkpoint still gate the
build, which builds only from the best header chain of a headers round that passed them. A
block stored early is only stored (no coins, no index) and had to match the header it was
asked for. **What it can cost:** headers from one source are not agreed yet. If the first
source feeds a branch (made up at low difficulty from far down, or an honest short fork), the
blocks of that branch get fetched too (only that source can send a made-up branch's blocks:
its sources step aside when nobody sends them, and the round ends after 6 minutes without a
working source). When the real chain's headers overtake it, the real blocks take those heights'
block numbers and the branch's bodies are dropped (`init_slot`, as when the best chain moves
between rounds), or are never used. So a lying first source can waste bandwidth and some disk,
not make anything be built. Under the checkpoint nothing can be wasted: no branch may start under
it. The two also share the drive, the CPU and the link: the headers may come in a little slower
while the blocks are stored, but on Dogecoin both took about the same time one after the other,
so overlapping them should save most of the shorter one (estimated 1.5 to 2.5 h of the 5 h 36 m).

## Status stays quick

`chains.status` (and `/api/v1/status?chain=`) used to count the stored blocks of an init install
by walking the best header chain down to the tip (6.4 M header reads on Dogecoin), cached for
30 s under one lock. With the drive busy storing blocks the walk took longer than the callers
waited, every later call queued on the lock, and status for that chain stopped answering for
hours. Now the count is the chain file's block count (a table stat: no walk) less the connected
blocks, or, for a chain kept in the shared file, what the phase loop last counted. No status
path walks the headers.

## Timing

Every phase writes a timing line, kept with the chain (STATE `init_timing`, the last 40, in
`chains.status` as `init_timing` and per row as `timing`) and in the journal ("init timing: ..."):

```
headers round 1: 925012 new headers to 925012 in 9m 12s · 1675.4 headers/s
blocks during headers round 1: 912000 blocks, 690000.0 MB stored in 40 store rounds while the headers came in
blocks round 1: 13012 blocks, 31034.2 MB stored in 4m 10s · 52.0 blocks/s · 124.1 MB/s
build main: 924724 heights joined in 41.2s
build txs: 1201234567 tx index rows in 58m 10s · 344123.0 rows/s
build join: ... coins and outputs, ... spends from block 41000 on in sorted runs; ... spends joined to their coins in ... (no tx index lookups), ... coins
build rules joined: 883724 blocks checked (heights 41001..924724) with the joined coins in ... · ... blocks/s
build coins: 924724 blocks derived on disk in ... · ... blocks/s
build rules: 924724 blocks checked (heights 1..924724) in ... · ... blocks/s
build coins written: 183000000 coins in ... · ... coins/s
build: to block 924724 in ...: ...
```

(Illustrative numbers.) Same lines on every run, so runs on different machines compare. While a
blocks round runs, a `blocks round in progress: ...` line (blocks, MB, blocks/s, MB/s so far) is
rewritten every 3 minutes, so a stop, a restart or an error never loses the measurement.

## Block numbers

Blocks arrive in any order, but each takes the block number of its height: STATE `init_b_base`
is fixed at the first block stored (the next free number, under it) and a block at height h is
stored as base + h; the block-number counter moves past every number handed out. So the main
chain's block numbers run in height order, as after a block-by-block sync (the compressed index
files need that). If the best header chain moves between rounds, a stored block on the old
branch holds its height's number: its body is dropped (header kept) and the new branch's block
takes the number.

## Memory in the blocks phase

What a round holds is bounded, however the sources behave:

- **Jobs are sized by bytes**, not a fixed count: a job is cut, when a worker takes it, to about
  48 MB of blocks at the size seen so far (the larger of the running average and the last job's;
  8 blocks while nothing is known yet, at most 250).
- **Each job has a byte limit** (four times its expected size, 64 MB to 256 MB; 256 MB while no
  size is known). A P2P peer stops being read there and is dropped; the job goes back in halves
  (nobody blamed: the blocks may just be bigger than the ones before) and the size estimate rises.
- **One budget for every job in flight**: their limits together stay under 6 GB (one job always
  goes out). With every source padding every block, that is what fetched blocks can take.
- **P2P blocks are checked as they arrive**: a `block` message larger than the chain's largest
  possible block (`ChainParams::max_block_bytes`: Bitcoin 4 MB + 1 MB of slack) is refused
  before it is read, and a block whose header is not one asked for (or comes twice) drops the
  peer at once.
- `init_store` parses and writes in batches of 16 MB, letting each raw block go as it is parsed:
  the parsed copies a worker holds stay small.

## Room on the drive

The blocks phase holds while the chain's drive has less free than `ARCADE_INIT_FREE_GB` (default
50) plus 12 GB for the next batches, and says so in the chain's status; it carries on by itself
once there is room again (checked before each round and every 30 seconds during one).

## Smoke test: stop the store phase at a height (testing only)

`ARCADE_INIT_UPTO=<height>` in the arcade's environment: the install logs "init: storing up to
<height>" when it starts. A value that isn't a block height (a whole number over 0, so not empty
either) stops the install with that reason in its status; it never runs uncapped by mistake. The
headers phase runs as usual, the
blocks phase stores only blocks up to that height, then the install holds there ("stopped at
block N (ARCADE_INIT_UPTO, testing only)" in its status, with the last timing line); the build
never starts and the chain stays unusable. Meant to measure download and store speed on a real
chain (Bitcoin) with limited disk; remove the chain afterwards. Not for real installs.

## What is not checked, and when

- During **headers**: nothing about blocks. Agreement is about our best header only; a peer
  set controlled by one party in three network groups could agree on a chain, but it must also
  run through the release's init checkpoint and carry `min_chain_work` of real proof of work
  where the chain has one (which is why chains without a checkpoint can't use init).
- During **blocks**: no coin or script rule. A block whose body is the one its header commits
  to is stored even if it breaks a rule; the build finds it.
- `min_chain_work` is each coin's Core `nMinimumChainWork` where it has one (Bitcoin Core 22.0's,
  block 691,719, deliberately old: it is still far more work than anyone can make up, and it never
  holds a real install back). DigiByte's Core has none, and ours would not compare (above).
- The 288 blocks under the init tip have no undo records: a reorg deeper than that stops the
  sync (ReorgTooDeep), as after a coin-set copy.
- Chains without `value_rules`/`block_rules` get no rules pass (blocks checked against their
  headers and the coin derivation only), as their normal sync.
- BIP30's duplicate coinbases (Bitcoin 91,812/91,842 and 91,722/91,880) stay as two coins each,
  as in a normal sync; the tx index points such a txid at the copy stored last, which in an init
  install is arrival order, not height.

## Real-data runs (2026-11-22, the mini, throwaway arcade, `chain add <key> --init`)

| Chain | Headers | Blocks | Build | Result |
|---|---|---|---|---|
| pep (1,303,664 built) | ~22 min, 8 P2P sources, Core's work reached, through 1,300,000 | ~25 min, 23 sources | 8 min 13 s (coins 6 m 23 s, rules 5 m 29 s on every block) | tip 1,303,963 `172dff89…`: **20,432,802 coins, 105,476,635,900.49606538 PEP, the same as Pepecoin Core's `gettxoutsetinfo` on node 2 at that block** |
| lky (to best − 288) | ~15 min, through 1,180,000 | ~12 min, 16 sources | under 3 min | tip 1,191,761 `68328ddf…`: **339,201 coins, 19,990,625.40279840 LKY, the same as Luckycoin Core on node 2** |
| flop (939,354 built) | ~12 min, 6 P2P sources, through 930,000 | ~10 min, then 8 short rounds chasing one-minute blocks | 43 s | tip 939,649 `66bbe496…`: **442,220 coins, 101,832,005,807 FLOP, the same as Flopcoin Core on node 3** |

No source was left out for header volume on any of them (all three are merge-mined).
Pepecoin testnet can't be tried this way: it is every arcade's home chain, installed by its own
path (not `chains.add`), so `--init` answers that it is installed already. A new arcade's
borrowed home chain held every install in the queue (fixed on this branch).

## Speed (Bitcoin, ~925k blocks, ~720 GB of blocks, ~1.2 billion transactions, ~3 billion inputs)

What is parallel: block download and the per-block checks (every worker), the block readers of
the build's passes (up to 8 threads reading and parsing), the rules and script check (all cores).
What is serial: the header download (minutes), the store's single writer (bulk appends), the one
pass's replay (one thread, in height order: the coin set in memory, or past its budget writing
the join's runs), the join's merge (one thread), the address build afterwards (its own sorted
passes, ADDRBUILD.md).

**The build's reads are sequential.** The one pass (crate::initpass) reads the stored blocks once
for the tx index, the rules check and the coin set while the coin set fits `ARCADE_INIT_COINS_MB`:
no lookups at all. Past the budget, the older way looked up every input's coin in the tx index
twice (once for the coin set, once for the rules check): billions of random reads, days on a
spinning disk. Now (crate::initjoin, on unless `ARCADE_INIT_JOIN=0`):

1. The one pass writes the coins it holds when the budget is passed, then every later output and
   spend, to sorted run files keyed by the outpoint (txid, output number) and where it happens.
2. One merge over those runs gives each spend its coin (made before it and not spent yet; a txid
   made twice spends the later copy made before the spend). Every coin nothing spent goes to the
   coin set's runs, in the order the coin set is stored (written as before by `apply_coin_diff`);
   every spend with its coin goes to runs ordered by the spending block.
3. A second pass over the blocks, from where the rules check stopped, hands each block to the
   checkers with its spent coins read in order from those runs.

A spend with no coin (never made, made later, spent already) still refuses the blocks as before
(same error), and its block is checked against the rules the older way, so a broken chain gets the
same answer. Tested equal to the older way (tables, coin set and totals, the rules report) with
the budget passed part way and from the first block, stopped and resumed in the merge and in the
rules pass, and on broken chains. Cost: more scratch space than the older way (the runs carry
each coin's script, and a second set for the rules), about 90% of the chain file at worst.

Measured (2026-11-25, the mini, NVMe, Pepecoin 1..=1,304,039 read from a synced chain's files,
nothing written, a timing tool with a 400 MB coin budget, passed at block
296,627): the one pass 102 s, the merge of 85.6 million run rows (53.0 M coins and outputs,
32.6 M spends) 51 s, the rules check of blocks 296,628 onwards with the joined coins 84 s; 245 s
in all, on a box busy with other work. The tx index rows, the coin set (20,432,857 coins) and
the rules report (1,304,039 blocks, 35,305,848 inputs, 0 broken) came out with the same digests
as the one pass with the whole coin set in memory. The older way would have looked up about 70.6
million spent coins in the tx index for the same build (every input once for the coin set on
disk, the inputs up to the budget once more, the rest once more for the rules); the join looked
up none. Not measured on a spinning disk yet.

Rough estimates, not measured on mainnet yet:

| | 32 cores, NVMe, 64 GB+ RAM, 1 Gb/s | 4 cores, HDD, 16 GB RAM, 1 Gb/s |
|---|---|---|
| headers | ~10 min | ~10 min |
| blocks (network-bound, ~60–110 MB/s from 24 peers) | 2–4 h | 3–6 h (HDD writes) |
| tx index (read 720 GB + sort 1.2 G rows) | ~1 h | 3–5 h |
| coin set (`ARCADE_INIT_COINS_MB=24000`: in memory) | 2–3 h, in the one pass with the rules | past the budget: the sorted join, up to ~650 GB scratch, sequential reads and writes (not measured; the older lookups were estimated at 1–3 days) |
| rules + scripts (all cores) | 4–8 h (the longest step) | spent coins come in order, no random reads (not measured; the older way was estimated at 2–4 days) |
| **total to the tip** | **~8–14 h** | not measured (the older way was estimated at ~4–7 days) |
| today (per-block connect + indexes) | days (the first Bitcoin sync) | weeks |

Then the address index builds in the background as after any catch-up.

The HDD estimates are not measured. On a disk shared with a chain at its tip, the drive pacer
(below) still makes the build wait whenever that chain falls behind.

## Code

- `crates/arcade-chaindb/src/initsync.rs`: phases, headers round and agreement, `init_store`,
  `init_fetch_blocks` (one source at a time, for tests), `init_build`. Tests in `initsync_tests.rs`.
- `crates/arcade-chaindb/src/coreimport.rs`: `check_stored_block` (now with the witness
  commitment check), `write_stored`, `write_txs_for`, `Replay`, `DiskReplay`, `apply_coin_diff`.
- `crates/arcade-chaindb/src/rules.rs`: `replay` (spent coins read as one transaction each).
- `crates/arcade-chaindb/src/initpass.rs`: the one pass; `crates/arcade-chaindb/src/initjoin.rs`:
  the sorted join past the coin set's budget (`ARCADE_INIT_JOIN=0`: the older lookups).
- `crates/arcaded/src/initsync.rs`: the phases in the chain thread (`with_early_blocks`: blocks
  stored during a headers round), status rows.
- `crates/arcaded/src/psync.rs`: `run_store` (store-only, any order).
- `crates/arcade-chain/src/params.rs`: `ChainParams::min_chain_work`.

## Sharing a drive

An init install stores blocks and builds as fast as the drive allows. On a spinning disk that
starves a chain on the same drive that was at its tip: each new block's reads wait behind the
install (seen on node 2, 2026-11-23: Bitcoin stuck 8 blocks behind for 2 h while Dogecoin's
init wrote ~50 MB/s to the same 8 TB disk). So bulk work yields (crate::drivepace): a monitor
looks at every running chain every 5 s, and a chain that was at its tip in the last 6 h and is
now more than 2 blocks behind marks its drive as starved. So does one that knows a newer header but whose tip has not moved for 10 minutes: a chain starved badly enough fetches no headers either (the same thread does both), so it never looks more than one block behind (seen on node 2, 2026-11-24: Bitcoin 1 behind by its own headers and 25 behind in fact, for 4.5 h, while Dogecoin's init build read the same disk). A chain that was at its tip longer than 6 h ago no longer counts, so a chain broken for other reasons can't slow an install forever. The init loops (each 16 MB stored,
each 500 or 1,000 blocks of the tx index, coin set and rules replay) call
`arcade_chaindb::pace::wait`, which waits while the drive is starved, at most 30 s at a time,
so an install never stops for good. Chain status shows `drive_pace` while it yields; the event
log says when it starts and stops. `ARCADE_DRIVE_PACE=0` turns it off.

Those rules act only once a chain has already fallen behind, and on a badly starved disk that
can take a long time to show. So the pacer also watches the disk itself (Linux only):

- **How busy the drive is**, from `/proc/diskstats`: the share of the last 5 s the disk had at
  least one request in flight. For a chain on a partition it reads the whole disk's line (the
  disk's other partitions share its head and its queue); a device-mapper volume (LVM, LUKS) uses
  its own line. A file system with no block device of its own (btrfs subvolumes, overlay,
  network) has no line, so this rule never fires there.
- **How much tasks wait on I/O**, from Linux's pressure figures (PSI) over the last 10 s: "some"
  (at least one task waiting) and "full" (every running task waiting at once). It reads
  arcaded's own cgroup's `io.pressure` when it can (its own threads waiting, not other programs'
  on other disks), else `/proc/pressure/io` for the whole machine.

A drive that a chain following its tip lives on (at its tip in the last 6 h, not in init, not
paused) comes **under pressure** when it is at least 90% busy and pressure is high ("some" at
least 40% or "full" at least 20%) on 2 looks in a row (10 s). It stays under pressure until it is
below 70% busy or pressure is low ("some" under 20% and "full" under 10%) on 3 looks in a row, so
it does not flap. A busy disk alone, or pressure alone, is not enough: a disk can be 100% busy
with a short, healthy queue, and pressure is for the whole machine (or cgroup), not one disk.
On node 2 during the 2026-11-24 slowdown both were far over these marks (the disk ~100% busy,
"some" 50-60%, "full" 40-55%), so it would have fired within seconds.

Under pressure the install slows down rather than stops: each unit of work waits at most 5 s
(not 30 s), since no chain is known to be behind yet. If a chain does fall behind, the full wait
applies. Status shows why, for example `slowing down for the drive: drive 97% busy (9 in
flight), I/O pressure 63% (btc following its tip)`, and the event log says so when it starts (at
most every 30 min per drive). With no figures (not Linux, an old kernel, a container or VPS that
hides them) nothing changes: only the rules above apply. `ARCADE_DRIVE_PACE_PSI=0` turns just
this rule off.

Caveat: on a fast SSD or NVMe drive "busy" can read near 100% while the drive still has plenty of
room (it serves many requests at once); the pressure figure keeps that from firing on its own,
but the rule is tuned for spinning disks.

