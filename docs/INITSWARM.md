# Init Swarm: how an ARCADE node gets a whole chain fast

*A guide for people who want to understand the design, use it, or choose hardware for it.
The engineering reference, with every check and setting, is [INITSYNC.md](INITSYNC.md).*

## What it is, in one paragraph

When an ARCADE node installs a chain (Dogecoin, Pepecoin, Bitcoin, ...), it has to get every block
since the chain began and work out who owns what today. **Init Swarm** is the way it does that
quickly: it asks *many sources at once* (the swarm: other ARCADE nodes and the coin's own peers),
agrees with them on which chain is the real one, downloads all the blocks *in any order*, and only
then checks and builds everything in a few big passes. The usual way (a "plain" install) takes each
block in turn, checks it and files it before it looks at the next one.

**What kind of thing is it?** It is a **sync method** (a design for the *initial sync*, which
Bitcoin calls *initial block download*). It is not a new **protocol**: nothing new goes over the
wire. It speaks the coin's normal peer-to-peer messages and the block messages ARCADE nodes already
exchange. What is new is the *order of the work* on the node itself. So "the Init Swarm sync
method" or "the Init Swarm design" are both right; "protocol" would suggest a message format that
other software has to implement, and there is none.

In the code and the app it is called an **init install** (`chains.add ... init`), and "plain" means
the usual block-by-block sync.

## Why a different order is faster

A plain install is a single line: download block 1, check it, update the coin list, update every
index, then block 2, and so on. The download is parallel, but everything after it runs on one
writer, one block at a time. Each block touches the disk in many small places.

Init Swarm splits that one line into passes that each do **one kind of work over the whole chain**:

```
 plain:  [get b1 → check → coins → indexes] [get b2 → check → coins → indexes] [get b3 → ...] ...

 init:   headers ──────────►  (agree with the swarm which chain is real)
           blocks ═════════►  (all blocks, any order, from every source at once: store only)
                     build ►  join → tx index → coin set + rule/script checks (all cores) → write
                                        normal sync ► (the last 288 blocks, then follow the tip)
```

Bulk passes can sort their writes, read the disk in long runs, and use every CPU core for the
rule and script checks. That is where the time comes back.

## The four phases

| Phase | What happens | What protects you |
|---|---|---|
| **1. Headers** | Downloads the chain's block headers (80-byte summaries) from up to 8 coin peers and the ARCADE nodes that offer the chain. | Every header's proof of work is checked. The phase ends only when **3 independent sources** (different network ranges) agree on the same best header, its total work reaches the coin's known minimum, and the chain runs through a **checkpoint block** named in the release. |
| **2. Blocks** | Every block on that header chain is downloaded from every source at once, in any order, and stored as-is. Nothing is spent, nothing is indexed yet. Since the speed-up work, this already starts *during* phase 1. | Each block must be exactly the one its header promises: same hash, same merkle root, no extra bytes, the right merge-mining proof, the right SegWit commitment. A source that sends bad data is dropped. |
| **3. Build** | The stored blocks are joined into the main chain, the transaction index is written in one sorted pass, the coin set is worked out from the blocks while **every block's rules and scripts are checked on all cores**, and only then is the coin set written. | Nothing is used until it passes. A block that breaks a rule is fetched again once from someone else; if it still fails, the build stops. The coin set is never half-written. |
| **4. Done** | The normal sync connects the newest 288 blocks and follows the chain from then on. | Same as any node. |

While a chain is in phases 1–3 the node does **not** use it: no balances, no sends, no swaps, no
lending it to others. It borrows the chain from other ARCADE nodes meanwhile, as it would for any
chain that is catching up.

## Is it as safe as a plain sync?

The **rules are the same**: every block's coin rules and scripts are checked, as in a plain sync.
It is *not* an "assume valid" shortcut. What changes is *when* the checks happen (in bulk at the
end instead of block by block).

The one new trust question is in phase 1: "which chain is the real one?" is answered by agreement
before the blocks are checked. A group of liars could agree on a fake chain, so the design adds two
fences: the fake chain would also need the coin's minimum total proof of work, and it would have to
pass through a checkpoint block the release names (each checkpoint hash taken from at least two
independent sources). Chains where we can't set such a checkpoint, or can't check everything in
bulk, install plain. That currently means proof-of-stake chains, and Litecoin-family chains with
MWEB, whose extension blocks can't be checked in bulk yet.

The worst a dishonest source can do is waste some bandwidth and disk. It cannot make a bad block be
built into the coin set.

## How to use it

You don't need to do anything: the node **picks init or plain by itself** for each new install.
It is init wherever the chain allows it. The one case where it would install plain is a
**spinning disk** (or any disk that answers small random reads slowly), a **large chain** (64 GB
or more), a coin set **too big for the memory** init may use, *and* the sorted join turned off
(`ARCADE_INIT_JOIN=0`): only then would init's build be mostly random reads. With the sorted join
on (the default) the build reads in order even then, so init is picked. The rule is provisional
and on hold: no test has shown plain beating init on a spinning disk yet. The Pepecoin ABBA on a
spinning disk (below) is the first such test; the rule is kept or changed by its result.

```
arcade chain add doge              # the node picks (the answer's init_auto says what and why)
arcade chain add doge --init       # init, or tell me why not
arcade chain add doge --no-init    # plain, block by block
arcade chain probe                 # what the pick looks at: this node's drive (spins? reads a second)
arcade chain probe /mnt/data       # the same for another drive (one from  arcade chain drives)
arcade chain status doge           # rows "Init · headers", "Init · blocks", "Init · build"
```

**How it picks.** Before the first install on a drive, the node takes a quick look at it (about
1–3 seconds): it asks Linux whether the disk spins, writes a small test file (at most 64 MB) where
the chain will go, reads small pieces of it at random places with the computer's memory cache
bypassed, and deletes it. It remembers the answer until it restarts. Then:

| Drive | Chain | Memory for the coin set | Pick |
|---|---|---|---|
| SSD (or not measured) | any | any | init |
| spinning / slow | small (under 64 GB, like Pepecoin) | any | init |
| spinning / slow | large (like Dogecoin, Bitcoin) | enough (`ARCADE_INIT_COINS_MB`) | init |
| spinning / slow | large | not enough | init (the sorted join reads in order) |
| spinning / slow | large | not enough, and `ARCADE_INIT_JOIN=0` | **plain** |

The answer tells you what would change it: put the chain on an SSD, or give the coin set more
memory with `ARCADE_INIT_COINS_MB` when the computer has it, or just ask for `--init`.

- **One install at a time.** A node installs one chain at a time. If you add several, the rest
  wait in the install queue (`arcade chain queue`), smallest first. Two chains are never
  init-installed on the same disk at once.
- **Already running the coin's Core program?** Point the installer at its data folder (`--core
  <folder>`). Reading those blocks in place beats any download.
- **Turning the default off** for a node: `ARCADE_INIT_DEFAULT=0` in the node's environment
  (always plain unless you ask for `--init`). `ARCADE_INIT_AUTO=0` keeps init as the default but
  stops the automatic pick (init wherever the chain allows it, as before).
- **Progress and timing.** Every phase writes a timing line (`init timing: ...`) into the chain's
  status and the log, the same on every machine, so runs can be compared.

## Drive and hardware guide

What decides the speed, in order:

1. **The drive.** While the coin set fits in memory the build reads the blocks in order. When it
   doesn't, it now matches spends to coins with sorted files (sequential reads and writes) instead
   of looking up one earlier transaction per spent coin. Spinning disks used to struggle with
   those lookups; now the drive's sequential speed and free space matter most.
2. **The network,** for phase 2 (many sources at once usually fill a home link).
3. **Memory,** which lets the coin set be worked out in RAM instead of on disk
   (`ARCADE_INIT_COINS_MB`).
4. **CPU cores,** for the rule and script checks (they use all of them).

| Your setup | What to expect | Advice |
|---|---|---|
| **NVMe or SATA SSD** | Small chains (Pepecoin): init and plain now take about the same time, ~1.15 h on a 4-core desktop (measured below). Big chains: init is expected to win clearly (measurements running). | Use the default. |
| **Spinning hard disk (HDD)** | Slower than an SSD, but the build no longer pays a random read per spent coin when the coin set is too big for memory (the sorted join; not measured on an HDD yet). On a busy shared HDD we saw the transaction-index pass run ~8.6x slower than on an SSD (not a clean test: that disk was also serving Bitcoin). The node's quick probe measured that disk at 17–27 random reads a second, against ~10,000 for a SATA SSD and ~19,000 for an NVMe SSD. | Put chains on an SSD if you can (`chains.drives` lets each chain choose its drive). On an HDD, give the coin set memory with `ARCADE_INIT_COINS_MB` if you have it, and keep scratch space free. |
| **USB disk** | Like an HDD, often slower. Shingled (SMR) drives slow down badly under long writes. | Prefer a non-SMR drive; keep it on a USB 3 port. |
| **Rented VPS (virtual SSD)** | Fine. Disk speed varies with neighbours. We saw ~17 MB/s of blocks in phase 2, limited by the network, not the disk. | Use the default. Watch disk space: VPS disks are small. (On a virtual machine the probe ignores the "spinning" flag, which virtual disks often get wrong, and goes by the measured reads only.) |
| **Disk shared with chains already at their tip** | Bulk work could starve them. | Handled automatically: the **drive pacer** pauses bulk work while a chain on the same drive falls behind or stops moving, and slows it while the drive is saturated (≥ 90% busy with high Linux I/O pressure) before anything falls behind. `ARCADE_DRIVE_PACE_PSI=0` turns off the pressure part, `ARCADE_DRIVE_PACE=0` all of it. |

**Which kind is my drive?** `arcade chain probe` (or `arcade chain probe <mount>`) shows what the
node measured: `class` hdd, ssd or unknown, whether it spins, random reads a second, MB/s.

**Free space.** Keep the chain's own size, plus 50 GB, plus scratch space for the build: about 6%
of the chain file for the transaction-index sort and up to about 90% for the coin set if it is
worked out on disk (none if it fits in `ARCADE_INIT_COINS_MB`; 55% with `ARCADE_INIT_JOIN=0`). The node waits and says so in the chain's
status rather than filling the drive.

**Memory.** 8 GB is enough for small chains (the Pepecoin runs below). We test Dogecoin with its
extra indexes on 24 GB. Bitcoin with the coin set worked out on disk works but is slow; with 32 GB
or more, set `ARCADE_INIT_COINS_MB` (for example `24000`) to keep it in RAM.

## What we have measured so far

All runs use the same timing lines and finish with a check of the full coin set (number of coins,
total amount, a hash of the set), so a fast run can't hide a wrong result. Where a coin's own Core
program was available, the coin set was compared with it and matched exactly.

### Pepecoin zero to hero: the build in this change (November 2026)

From an empty disk to a Pepecoin node with **every extra index** (addresses, ledger, profiles, ord, names,
maps, tokens, collections; messages too on A, B and C), then Earn ARCADE sealing. Init install, no swarm fetch. A, B and C ran this work frozen before the sealing bar and the latest main; E ran it merged with
the latest main, as in this change. Times are from the moment the install was asked for.

| Machine | Wallet usable | Every extra built | Before this change | Sealed (from the start) |
|---|---|---|---|---|
| A: 4 cores, 8 GB, SATA SSD | 1.18 h | **3.21 h** | 6.43 h (first bulk build), 6.77 h (old walk) | still sealing |
| B: VPS, 8 vCPU, 24 GB | 0.50 h | **3.12 h** | old walk stopped at 9.48 h, well over a day | **17.25 h** (its CPU is shared with other work) |
| C: 1 TB spinning disk | 1.00 h | **2.41 h** | 8.15 h (second bulk build) | **11.12 h** |
| E: laptop, 7.4 GB, NVMe, installed by hand in the app | 0.81 h | **5.59 h** (the ord pass 4.3 h: least memory) | not run | still sealing |

- **Checked:** after sealing on C, with the sealed blocks' plain copies deleted, the coin set was an
  exact match with Pepecoin Core at block 1,313,322 (20,439,477 coins, the same total and block hash).
- **Usable while it seals:** the wallet works from "wallet usable"; the indexes work as each one is built;
  sealing runs after every install and index build is done (they take turns, so neither slows the other)
  and shows a bar per family with the time left.
- **Sealing takes space:** a sealed segment is about 1.5 times its bytes (the sealed copy plus two hash
  lists). On C: 46 GB after the install, about 86 GB once sealed.

### Pepecoin (~1.31 M blocks), 4-core desktop, 8 GB RAM, SATA SSD

| Build | Init | Plain | Plain ÷ init |
|---|---|---|---|
| Before the speed-up work | 1.31 h | 1.04 h | 0.79x (init slower) |
| + no tip chase, blocks during headers, quick status | 1.15 h | 1.16 h | 1.01x |
| + one-pass build (all fixes), ABBA: two runs each | **0.92 h** (0.95, 0.90) | **1.06 h** (1.05, 1.07) | **1.14x** (init faster) |

ABBA = init, plain, plain, init on the same build, so drift over the evening cancels out.

**What "within about 2%" means:** it is the *time* only. Two runs of the same kind took 0.95 h and
0.90 h, or 1.05 h and 1.07 h, because the network and the machine vary. The *data* is never
approximate. Every run ends on the same chain as the rest of the network, block for block, and
its coin set is exact. The runs stopped at different heights, because blocks kept coming in, and
their coin totals differed by exactly 10,000 PEP for each block mined in between. That is the
block reward, to the coin. On node 2 the test also compares each run's coin set with the
network's own Pepecoin Core at the same block: same block hash, same number of coins, same total.

### Dogecoin (~6.47 M blocks, with Ord, Names and DRC-20 indexes), 8-core VPS, 24 GB, virtual SSD

The first full init run, on the build before the speed-up work:

| Phase | Time |
|---|---|
| Headers | 2 h 40 m |
| Blocks (round 1) | 2 h 56 m (182.7 GB at 17.3 MB/s) |
| Chasing the newest blocks (removed since) | 2 h 24 m |
| Build: join | 32 m |
| Build: tx index, coins, rules | *running* |

The speed-up work removes the chase completely and overlaps blocks with headers (estimated 1.5 to
2.5 h saved). It also reads the stored blocks once for the whole build instead of once per step.

### Earlier smoke tests (mini PC, throwaway node)

Pepecoin about 55 min in total, Luckycoin and Flopcoin about half an hour each. Each coin set matched the coin's
own Core program exactly at the same block.

## Test matrix (Pepecoin first, then Dogecoin)

Every machine and disk type gets the same ABBA test (init, plain, plain, init) on the same build:
**combined** = upstream v0.1.183 plus the sorted join, the automatic init-or-plain pick and the
disk-pressure pacer (node 2 build 3693611, arcaded 4152b221). One test runs at a time, so tests
never share a disk, a CPU or the home internet link. Each row is filled in when its runs finish.

| # | Machine | Disk | Chain | Build | Status | Init (mean) | Plain (mean) | Plain ÷ init | Coin set |
|---|---|---|---|---|---|---|---|---|---|
| 1 | node 9 (4 cores, 8 GB) | SATA SSD (SanDisk 512 GB) | Pepecoin | one-pass (558a3b7) | done 11-25 | 0.92 h | 1.06 h | 1.14x | runs agree |
| 2 | node 2 (8 cores, 46 GB) | 8 TB WD Purple **HDD** | Pepecoin | combined | running 11-25 | | | | vs Pepecoin Core |
| 3 | node 2 | WD Blue 500 GB SATA **SSD** | Pepecoin | combined | next | | | | vs Pepecoin Core |
| 4 | node 2 | 1 TB WD Blue **HDD** (two idle Core daemons on it) | Pepecoin | combined | after 3 | | | | vs Pepecoin Core |
| 5 | node 9 | SATA SSD | Pepecoin | combined | after 4 | | | | runs agree |
| 6 | node 3 (VPS, 8 cores, 24 GB) | virtual SSD | Pepecoin | combined | needs a sudo step on node 3 | | | | runs agree |
| 7 | node 3 | virtual SSD | Dogecoin (+ ord) | combined | after 6 | | | | runs agree |
| 8 | node 9 | SATA SSD | Dogecoin (no extra indexes; coin set too big for 8 GB, so the sorted join is used) | combined | after 5, if the disk has room | | | | runs agree |

"Coin set" says how the runs' results were checked: every run's coin set (count, total, tip
block) is compared with the other runs, and on node 2 also with Pepecoin Core's own coin set at
the same block (it must match exactly).

## How we test (and how you can repeat it)

- **A/B on one machine:** the same chain installed with init (A) and plain (B), one after the
  other, the node restarted before each run, earning off, nothing else running on the box.
- **ABBA order:** init, plain, plain, init, all on one build. Networks and machines drift over a
  day; running the pair forwards and then backwards cancels that drift, and two runs of each show
  how much a single run can vary.
- **Two machines as a check on each other:** the same ABBA on a small desktop (SATA SSD) and a
  VPS (virtual SSD). Pepecoin runs on both, Dogecoin with its indexes on the VPS.
- **Done means done:** synced, at most 1 block behind, every stage caught up, seen twice 30 s
  apart. Then the coin set is hashed with `coinstats` and kept with the result.
- **Every run is recorded:** a status row every 30 s, the timing lines, the build's hash, the
  machine (CPU, RAM, disk model, free space, disk pressure). Results go to a summary table.

**Running now (from 2026-11-25): a spinning-disk ABBA.** Pepecoin, init, plain, plain, init, on
node 2's 8 TB WD Purple hard disk (8 cores, 46 GB RAM), by a throwaway test node. Everything else
on that disk (Bitcoin, the Dogecoin install, the install queue) is paused for the test and resumes
afterwards. Each run's coin set is compared with Pepecoin Core's at the same block.

Still to do: **crash/resume** tests (kill the node in each phase, restart, check the coin set
still matches).

## What's next for the design

- **Pick init or plain automatically: done** (2026-11-25, provisional rule; see "How it picks").
- **Make the build's lookups sequential: done** (2026-11-25; same coin set and rule results as before on real Pepecoin data, ~70 M random lookups avoided; not yet run on a spinning disk or a big chain). When the
  coin set is too big for memory (`ARCADE_INIT_COINS_MB`), the build used to look up every spent
  coin in the transaction index, twice: billions of random reads, days on a spinning disk. Now it
  writes the coins and every later spend to sorted files, matches each spend to its coin in one
  merge, and feeds the rule checks each block's coins in order: every read is sequential. It needs
  more scratch space than before (up to about 90% of the chain file instead of 55%).
  `ARCADE_INIT_JOIN=0` brings back the older lookups. Measuring it on a big chain on a spinning
  disk is next.
- **Pace by disk pressure: done** (2026-11-25, not yet tried on a real node). Bulk work also slows down (at most 5 s per unit of work) while a drive that a chain at its tip lives on is saturated: at least 90% busy *and* high Linux I/O pressure, held for 10 seconds. A chain that knows a newer block but hasn't moved for 10 minutes now counts as starved too.
- **Litecoin (MWEB)** and **proof-of-stake** chains, once their extra data can be checked in bulk.

## Words used here

- **Header:** the 80-byte summary of a block, with its proof of work.
- **Checkpoint:** a block, named in the release, that every real chain must pass through.
- **Coin set (UTXO set):** every unspent coin today: the "who owns what".
- **Transaction index:** where each transaction is stored, so it can be found by its id.
- **Plain install:** the usual block-by-block sync.
- **Swarm:** all the sources a node downloads from at once: other ARCADE nodes and the coin's
  own peers.
