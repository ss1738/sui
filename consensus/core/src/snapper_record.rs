// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Research-only: one record per commit of what the Snapper observer saw.
//!
//! A record is a function of the commit sequence, the committed blocks and the
//! stored finalizer result, so the same commit must give the same bytes on every
//! validator, live or replayed. It therefore holds no local time and nothing
//! about the validator that produced it.

use consensus_config::Stake;
use consensus_types::block::{BlockRef, Round, TransactionIndex};
use serde::Serialize;

/// A block reference with the whole digest. `Display` shortens it.
pub(crate) fn block_id(block: &BlockRef) -> String {
    format!(
        "{}:{}:{}",
        block.round,
        block.author.value(),
        hex(&block.digest)
    )
}

/// The serialized bytes of a fixed-size value, in hexadecimal.
pub(crate) fn hex(value: &impl Serialize) -> String {
    bcs::to_bytes(value)
        .expect("serializing a digest cannot fail")
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Record {
    /// Written once, before the first commit.
    Committee {
        epoch: u64,
        stakes: Vec<Stake>,
        quorum: Stake,
        gc_depth: Round,
    },
    Commit(CommitRecord),
}

#[derive(Serialize)]
pub(crate) struct CommitRecord {
    pub(crate) commit: u32,
    pub(crate) round: Round,
    pub(crate) digest: String,
    pub(crate) timestamp_ms: u64,
    pub(crate) leader: String,
    /// Positions of observed transactions, in commit order.
    pub(crate) ordered: Vec<Ordered>,
    /// Transaction payloads of the commit that are not owned-object user transactions.
    pub(crate) unobserved_transactions: usize,
    pub(crate) reject_votes: Vec<RejectVote>,
    /// Every position the finalizer rejected. `None` if no result is stored.
    pub(crate) finalizer_rejected: Option<Vec<Position>>,
    /// First certificates that appear in this commit.
    pub(crate) certificates: Vec<Certificate>,
    /// Decisions the committed-only tracker reached at this commit, in object order.
    pub(crate) decisions: Vec<serde_json::Value>,
    /// Committed blocks that the tracker has not processed yet.
    pub(crate) unprocessed_blocks: usize,
    /// False if the observer did not see every commit since the first one.
    pub(crate) history_complete: bool,
    pub(crate) complete: bool,
}

#[derive(Serialize)]
pub(crate) struct Ordered {
    pub(crate) tx: String,
    pub(crate) block: String,
    pub(crate) index: TransactionIndex,
    pub(crate) finalizer: Finalizer,
    #[serde(skip)]
    pub(crate) reference: BlockRef,
}

#[derive(Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Finalizer {
    NotRecorded,
    NotRejected,
    Rejected,
}

#[derive(Serialize)]
pub(crate) struct Position {
    pub(crate) block: String,
    pub(crate) index: TransactionIndex,
}

#[derive(Serialize)]
pub(crate) struct RejectVote {
    pub(crate) voter: usize,
    pub(crate) voting_block: String,
    pub(crate) target: Position,
}

#[derive(Serialize)]
pub(crate) struct Certificate {
    pub(crate) tx: String,
    pub(crate) block: String,
    /// Always `implicit-ack`: the certificate is derived, no validator voted it.
    pub(crate) basis: &'static str,
    pub(crate) status: &'static str,
    pub(crate) supporters: Vec<Supporter>,
}

#[derive(Serialize)]
pub(crate) struct Supporter {
    pub(crate) validator: usize,
    pub(crate) stake: Stake,
    pub(crate) evidence: Evidence,
    pub(crate) validation: Validation,
}

/// What the committed DAG shows about one validator and one transaction.
#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Evidence {
    Proposer,
    ImplicitAccept,
    Reject,
    Missing,
}

/// Whether the validator is known to have judged the transaction. Only a
/// reject is recorded, so an implicit accept leaves this unknown.
#[derive(Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Validation {
    Rejected,
    Unknown,
}
