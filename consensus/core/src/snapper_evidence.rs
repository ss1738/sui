// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Research-only index of the native transaction votes behind a derived
//! certificate, built from committed blocks alone.
//!
//! A block records rejects only. The vote of validator `v` on the transactions
//! of block `b` is carried by the first block of `v` whose causal history holds
//! `b`, and a transaction with no reject entry there is an implicit accept. The
//! commit finalizer does not count that accept when `b` may have been garbage
//! collected before the voting block was proposed, and neither does this index.
//! An implicit accept does not show that `v` ran validation: blocks obtained
//! through commit sync are included without a vote.

use std::collections::{BTreeMap, BTreeSet};

use consensus_config::AuthorityIndex;
use consensus_types::block::{BlockRef, Round, TransactionIndex};

use crate::{
    BlockAPI as _, VerifiedBlock,
    block::{BlockTransactionVotes, GENESIS_ROUND},
    snapper::SnapperTransactionId,
};

struct Record {
    commit: u32,
    rejects: Vec<BlockTransactionVotes>,
    /// Blocks carrying observed transactions in the causal history of this one.
    history: BTreeSet<BlockRef>,
    /// Highest round of a block in the causal history that was never seen, or
    /// the genesis round. Votes on a block at or above it are all known.
    missing_round: Round,
}

/// What the committed DAG shows about each validator counted in a certificate.
#[derive(Default)]
pub(crate) struct Qualification {
    /// The validator proposed a block carrying the transaction.
    pub(crate) proposer: Vec<AuthorityIndex>,
    /// The voting block was seen and has no reject entry.
    pub(crate) implicit_accept: Vec<AuthorityIndex>,
    /// The voting block rejects a copy of the transaction.
    pub(crate) reject: Vec<AuthorityIndex>,
    pub(crate) unknown: Vec<AuthorityIndex>,
}

impl Qualification {
    pub(crate) fn status(&self) -> &'static str {
        if !self.reject.is_empty() {
            "rejecting-supporter"
        } else if !self.unknown.is_empty()
            || (self.proposer.is_empty() && self.implicit_accept.is_empty())
        {
            "incomplete"
        } else {
            "supported"
        }
    }
}

pub(crate) struct EvidenceIndex {
    gc_depth: Round,
    gc_round: Round,
    blocks: BTreeMap<BlockRef, Record>,
    /// Every position at which each observed transaction was committed.
    positions: BTreeMap<SnapperTransactionId, Vec<(BlockRef, TransactionIndex)>>,
    /// The voting block of a validator on a block, or `None` if it equivocated.
    voting: BTreeMap<(BlockRef, AuthorityIndex), Option<BlockRef>>,
    leader_rounds: BTreeMap<u32, Round>,
}

impl EvidenceIndex {
    pub(crate) fn new(gc_depth: Round) -> Self {
        Self {
            gc_depth,
            gc_round: GENESIS_ROUND,
            blocks: BTreeMap::new(),
            positions: BTreeMap::new(),
            voting: BTreeMap::new(),
            leader_rounds: BTreeMap::new(),
        }
    }

    pub(crate) fn set_leader_round(&mut self, commit: u32, round: Round) {
        self.leader_rounds.insert(commit, round);
    }

    /// Adds a committed block. Blocks of one commit must arrive in round order.
    /// `transactions` lists the observed transactions that the block carries.
    pub(crate) fn insert(
        &mut self,
        block: &VerifiedBlock,
        commit: u32,
        transactions: &[(SnapperTransactionId, TransactionIndex)],
    ) {
        let reference = block.reference();
        let mut history = BTreeSet::new();
        let mut missing_round = GENESIS_ROUND;
        for ancestor in block.ancestors() {
            match self.blocks.get(ancestor) {
                Some(record) => {
                    history.extend(record.history.iter().copied());
                    missing_round = missing_round.max(record.missing_round);
                }
                None if ancestor.round > self.gc_round => {
                    missing_round = missing_round.max(ancestor.round);
                }
                None => {}
            }
        }
        for (transaction, index) in transactions {
            history.insert(reference);
            self.positions
                .entry(*transaction)
                .or_default()
                .push((reference, *index));
        }
        let own_previous = block
            .ancestors()
            .iter()
            .find(|ancestor| ancestor.author == reference.author && ancestor.round != GENESIS_ROUND)
            .and_then(|ancestor| self.blocks.get(ancestor));
        let first_seen = history
            .iter()
            .filter(|target| {
                own_previous.is_none_or(|previous| !previous.history.contains(*target))
            })
            .copied()
            .collect::<Vec<_>>();
        for target in first_seen {
            self.voting
                .entry((target, reference.author))
                .and_modify(|voting| *voting = None)
                .or_insert(Some(reference));
        }
        self.blocks.insert(
            reference,
            Record {
                commit,
                rejects: block.transaction_votes().to_vec(),
                history,
                missing_round,
            },
        );
    }

    /// Classifies `supporters` of `transaction` at the certificate block, using
    /// the votes in the blocks committed so far.
    pub(crate) fn qualify(
        &self,
        certificate: &BlockRef,
        transaction: SnapperTransactionId,
        supporters: &[AuthorityIndex],
    ) -> Qualification {
        let mut qualification = Qualification::default();
        let Some(certificate) = self.blocks.get(certificate) else {
            qualification.unknown = supporters.to_vec();
            return qualification;
        };
        let positions = self
            .positions
            .get(&transaction)
            .into_iter()
            .flatten()
            .filter(|(block, _)| certificate.history.contains(block))
            .collect::<Vec<_>>();
        for supporter in supporters {
            let (mut proposed, mut accepted, mut rejected) = (false, false, false);
            let mut unknown = false;
            for (target, index) in &positions {
                // A missing part of the history could hold a reject.
                unknown |= certificate.missing_round > target.round;
                if target.author == *supporter {
                    proposed = true;
                    continue;
                }
                let Some(voting) = self.voting.get(&(*target, *supporter)) else {
                    continue;
                };
                let Some((voting, record)) =
                    voting.and_then(|voting| Some((voting, self.blocks.get(&voting)?)))
                else {
                    unknown = true;
                    continue;
                };
                if record
                    .rejects
                    .iter()
                    .any(|vote| vote.block_ref == *target && vote.rejects.contains(index))
                {
                    rejected = true;
                } else if record.missing_round > target.round
                    || self.vote_may_be_skipped(*target, voting)
                {
                    unknown = true;
                } else {
                    accepted = true;
                }
            }
            let class = if rejected {
                &mut qualification.reject
            } else if unknown {
                &mut qualification.unknown
            } else if proposed {
                &mut qualification.proposer
            } else if accepted {
                &mut qualification.implicit_accept
            } else {
                &mut qualification.unknown
            };
            class.push(*supporter);
        }
        qualification
    }

    /// The rule of `CommitFinalizer::gced_transaction_votes_for_pending_block`.
    fn vote_may_be_skipped(&self, target: BlockRef, voting: BlockRef) -> bool {
        let (Some(target_record), Some(voting_record)) =
            (self.blocks.get(&target), self.blocks.get(&voting))
        else {
            return true;
        };
        if target_record.commit == voting_record.commit {
            return false;
        }
        self.leader_rounds
            .get(&(voting_record.commit - 1))
            .is_none_or(|leader| target.round <= leader.saturating_sub(self.gc_depth))
    }

    pub(crate) fn prune(&mut self, gc_round: Round) {
        self.gc_round = gc_round;
        self.blocks.retain(|block, _| block.round > gc_round);
        for record in self.blocks.values_mut() {
            record.history.retain(|block| block.round > gc_round);
        }
        for positions in self.positions.values_mut() {
            positions.retain(|(block, _)| block.round > gc_round);
        }
        self.positions.retain(|_, positions| !positions.is_empty());
        self.voting.retain(|(block, _), _| block.round > gc_round);
        let keep = gc_round.saturating_sub(self.gc_depth);
        self.leader_rounds.retain(|_, leader| *leader >= keep);
    }
}
