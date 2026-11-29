//! Indexers: protocol indexes (tags, profiles, ord, ...) built block by block in the SAME
//! commit as the chain, undone by the same undo record on a reorg, and never ahead of or
//! behind the chain. An indexer added to an already-synced chain catches up by replaying
//! stored blocks ([`crate::ChainDb::backfill`]).

use crate::undo::Logged;
use arcade_chain::params::ChainParams;
use arcade_chain::{Block, Hash256, OutPoint, Tx};
use arcade_store::{Result, TableDef};

/// What an input spent.
#[derive(Debug, Clone)]
pub struct Prevout {
    pub value: u64,
    pub script: Vec<u8>,
}

pub struct BlockCtx<'a, 'b, 'db> {
    pub l: &'a Logged<'b, 'db>,
    pub params: &'a ChainParams,
    pub block: &'a Block,
    pub height: u32,
    /// Per transaction, per input (empty for the coinbase).
    pub prevouts: &'a [Vec<Prevout>],
}

pub trait Indexer: Send + Sync {
    /// Stable name; its progress is kept under state key "ix:<name>".
    fn name(&self) -> &'static str;
    /// Its tables (add-on prefixes: ledger., msg., ord., ...).
    fn tables(&self) -> Vec<TableDef>;
    /// First height it reads on this chain.
    fn start_height(&self, params: &ChainParams) -> u32;
    /// Fold one block in. All writes go through `ctx.l` so they are undo-logged.
    fn connect(&self, ctx: &BlockCtx) -> Result<()>;
    /// The journal families this index's changes are kept under, each with the tables it
    /// covers (docs/ARCADECHAIN.md §2.2; crate::journal). None for an index without one.
    fn journals(&self) -> Vec<(u8, Vec<&'static str>)> {
        Vec::new()
    }
    /// How this index is built in bulk from stored blocks (crate::ixbulk, docs/INDEXINIT.md §2);
    /// None for an index that is only walked.
    fn bulk(&self) -> Option<&dyn Bulk> {
        None
    }
}

/// One block for a bulk build: only the transactions that matter to the index, and no prevouts
/// (the few values the index needs are looked up when it asks).
pub struct SparseCtx<'a, 'b, 'db> {
    pub l: &'a Logged<'b, 'db>,
    pub params: &'a ChainParams,
    pub height: u32,
    /// The block's hash.
    pub hash: Hash256,
    /// The transactions that matter, each with its position in the block, in block order: every
    /// one [`Bulk::candidate`] named, and every one spending a coin that has rows in
    /// [`Bulk::live_table`] (others may be among them; they must change nothing).
    pub txs: &'a [(u32, Tx)],
    /// The value of a spent output, looked up as the walk looks its prevouts up.
    pub value: &'a dyn Fn(&OutPoint) -> Result<u64>,
    /// The whole block with every input's prevout, as the walk gets it (for an index whose
    /// rules need all of a block once anything in it matters).
    pub whole: &'a dyn Fn() -> Result<(Block, Vec<Vec<Prevout>>)>,
}

/// An index that can be built in bulk: its block-by-block code runs over only the transactions
/// that matter, and must then write exactly the rows [`Indexer::connect`] writes for the block.
pub trait Bulk: Send + Sync {
    /// Whether a transaction can matter by its own bytes alone (read in parallel, in any order).
    /// The coinbase is never asked.
    fn candidate(&self, params: &ChainParams, tx: &Tx) -> bool;
    /// The table whose keys (C | txid 32 | vout u32 BE | ...) name the coins whose spender
    /// matters whatever its own bytes say.
    fn live_table(&self) -> &'static str;
    /// Whether [`Bulk::connect_sparse`] is content with **slim** transactions: only the id, the
    /// outpoints spent, the outputs and, for a transaction [`Bulk::candidate`] named, input 0's
    /// script are set (no other script, no witness, version, sequence, lock time or raw bytes).
    /// The build then carries them in its stream and never reads a block twice.
    fn slim(&self, _params: &ChainParams) -> bool {
        false
    }
    /// Fold one block in, given only the transactions that matter.
    fn connect_sparse(&self, ctx: &SparseCtx) -> Result<()>;
}
