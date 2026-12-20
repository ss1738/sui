// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Snapper votes, certificates and decisions over the DAG.
//!
//! Every block gets, once, a summary of its causal history: for each validator
//! the latest block of that validator in it, whether that validator has forked
//! there, the active Snapper transactions in it, and the transactions that have
//! a transaction certificate in it. The summary of a block is merged from the
//! summaries of its ancestors, so no causal history is ever traversed.
//!
//! The stance of a validator `v` on a version `o` at a block `b` is the stance
//! that `v` holds as of its latest block in the causal history of `b`, and
//! `none` if `v` forked there. Each block stores the cumulative stances of its
//! author. An ACK is implicit: the first block of `v` whose causal history
//! holds a transaction that spends `o` declares that transaction if it is the
//! only one and the block carries no entry for `o`. Entries declare Bottom.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use consensus_config::{AuthorityIndex, Stake};
use consensus_types::block::{BlockRef, Round};

use crate::{
    BlockAPI as _, VerifiedBlock,
    block::{GENESIS_ROUND, Transaction},
    context::Context,
    snapper::{
        SNAPPER_OBJECT_ID_LENGTH, SnapperObjectDecision, SnapperObjectKey, SnapperObjectStance,
        SnapperAbortEvidence, SnapperBottomReason, SnapperCommitDecision, SnapperEvidence,
        SnapperObjectStanceVote,
        SnapperResolutionObservation, SnapperResolutionPath,
        SnapperTransactionEnvelope, SnapperTransactionId,
        note_conflicting_decision, snapper_eval_approves, snapper_eval_timeout_rounds,
        snapper_eval_withholding,
    },
    snapper_observer::SnapperRegistrar,
};

/// Evaluation metadata about resolutions is kept this many rounds below the GC
/// round, so that harnesses can read it after the version is pruned.
const OBSERVATION_RETENTION_ROUNDS: Round = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stance {
    None,
    Tx(SnapperTransactionId),
    Bottom,
}

#[derive(Clone, Copy, Debug)]
struct ObjectStance {
    stance: Stance,
    /// The validator had a transaction as its stance on the version, so its
    /// Bottom is an unlock vote rather than a skip vote.
    had_tx: bool,
    /// The reason of the latest Bottom declaration.
    reason: Option<SnapperBottomReason>,
}

type Stances = BTreeMap<SnapperObjectKey, ObjectStance>;

struct BlockState {
    round: Round,
    own_prev: Option<BlockRef>,
    /// Latest block of each validator in the reflexive causal history.
    latest: Vec<Option<BlockRef>>,
    /// Validators with two blocks that are not on one chain in the history.
    forked: Vec<bool>,
    /// Highest round of an ancestor that was absent (below GC) at insertion.
    truncated_below: Round,
    /// The author's stances are unknown because its own chain is truncated.
    stances_unknown: bool,
    /// Active Snapper transactions in the reflexive causal history.
    txs: Arc<BTreeSet<SnapperTransactionId>>,
    /// Cumulative stances of the author as of this block.
    stances: Arc<Stances>,
    /// Active transactions with a transaction certificate in the history.
    certified: Arc<BTreeSet<SnapperTransactionId>>,
    tx_certs: Vec<SnapperTransactionId>,
    unlock_certs: Vec<SnapperObjectKey>,
}

struct TxInfo {
    inputs: Vec<SnapperObjectKey>,
    cert_authors: BTreeSet<AuthorityIndex>,
    /// The native transaction digest, present when a registrar supplied the inputs.
    label: Option<String>,
    /// True for a transaction with shared inputs, which a registrar reports. Its fast decision
    /// is not taken: it is decided by the committed anchor that orders it.
    requires_consensus: bool,
}

/// Summary of a causal history, shared by block insertion and proposals.
struct HistorySummary {
    latest: Vec<Option<BlockRef>>,
    forked: Vec<bool>,
    truncated_below: Round,
    txs: BTreeSet<SnapperTransactionId>,
    certified: BTreeSet<SnapperTransactionId>,
}

pub(crate) struct SnapperTracker {
    context: Arc<Context>,
    /// Set only on observer trackers, which read native payloads through it.
    registrar: Option<SnapperRegistrar>,
    /// Stances are read from blocks at most this many rounds below the block
    /// that reads them, so that the result does not depend on local GC.
    window: Round,
    gc_round: Round,
    blocks: BTreeMap<BlockRef, BlockState>,
    /// Blocks waiting for an ancestor above the GC round.
    pending: BTreeMap<BlockRef, VerifiedBlock>,
    latest_by_author: Vec<Option<BlockRef>>,
    txs: BTreeMap<SnapperTransactionId, TxInfo>,
    /// Transactions spending each unresolved version.
    spenders: BTreeMap<SnapperObjectKey, BTreeSet<SnapperTransactionId>>,
    /// Decisions with the round at which they were taken, until GC passes it.
    decisions: BTreeMap<SnapperObjectKey, (SnapperObjectDecision, Round)>,
    /// Highest resolved version per object after its decision is pruned: the
    /// versions that no longer exist, as the state machine would know them.
    resolved_versions: BTreeMap<[u8; SNAPPER_OBJECT_ID_LENGTH], u64>,
    ordered_certs: BTreeSet<SnapperTransactionId>,
    /// The first ordered block that forms an unlock certificate per version.
    ordered_unlock: BTreeMap<SnapperObjectKey, BlockRef>,
    abort_evidence: BTreeMap<SnapperObjectKey, (SnapperAbortEvidence, Round)>,
    ordered_objects: BTreeSet<SnapperObjectKey>,
    first_anchor_round: BTreeMap<SnapperObjectKey, Round>,
    timed_out: BTreeSet<SnapperObjectKey>,
    observations: BTreeMap<SnapperObjectKey, SnapperResolutionObservation>,
    /// Objects resolved since `take_commit_decisions` was last called. Only
    /// filled when `collect_decisions` is set, because only some trackers
    /// drain it.
    newly_resolved: Vec<SnapperObjectKey>,
    collect_decisions: bool,
    /// Evaluation counters: blocks inserted with an ancestor absent below GC,
    /// and ordered blocks whose certificates were never computed.
    truncated_insertions: u64,
    ordered_without_state: u64,
}

impl SnapperTracker {
    pub(crate) fn new(context: Arc<Context>) -> Self {
        let n = context.committee.size();
        let window = context.protocol_config.gc_depth().max(1);
        Self {
            context,
            registrar: None,
            window,
            gc_round: GENESIS_ROUND,
            blocks: BTreeMap::new(),
            pending: BTreeMap::new(),
            latest_by_author: vec![None; n],
            txs: BTreeMap::new(),
            spenders: BTreeMap::new(),
            decisions: BTreeMap::new(),
            resolved_versions: BTreeMap::new(),
            ordered_certs: BTreeSet::new(),
            ordered_unlock: BTreeMap::new(),
            abort_evidence: BTreeMap::new(),
            ordered_objects: BTreeSet::new(),
            first_anchor_round: BTreeMap::new(),
            timed_out: BTreeSet::new(),
            observations: BTreeMap::new(),
            newly_resolved: Vec::new(),
            collect_decisions: false,
            truncated_insertions: 0,
            ordered_without_state: 0,
        }
    }

    // ----- Versions and transactions -----

    fn decision(&self, object: &SnapperObjectKey) -> Option<SnapperObjectDecision> {
        self.decisions.get(object).map(|(decision, _)| *decision)
    }

    fn is_resolved(&self, object: &SnapperObjectKey) -> bool {
        self.decisions.contains_key(object)
            || self
                .resolved_versions
                .get(&object.object_id)
                .is_some_and(|version| *version >= object.version)
    }

    fn inputs(&self, transaction: &SnapperTransactionId) -> &[SnapperObjectKey] {
        self.txs
            .get(transaction)
            .map_or(&[], |info| info.inputs.as_slice())
    }

    /// A transaction is active while one of its inputs is unresolved.
    fn is_active(&self, transaction: &SnapperTransactionId) -> bool {
        self.inputs(transaction)
            .iter()
            .any(|object| !self.is_resolved(object))
    }

    /// An input is consumed by another transaction or released.
    fn is_resolved_against(&self, transaction: &SnapperTransactionId) -> bool {
        self.inputs(transaction).iter().any(|object| {
            self.is_resolved(object)
                && self.decision(object) != Some(SnapperObjectDecision::Commit(*transaction))
        })
    }

    /// A tracker for observation: it reads owned inputs with `registrar` in
    /// place of the Snapper envelope. It must not drive proposals or decisions
    /// that the node acts on.
    pub(crate) fn with_registrar(context: Arc<Context>, registrar: SnapperRegistrar) -> Self {
        Self {
            registrar: Some(registrar),
            ..Self::new(context)
        }
    }

    /// Makes the tracker list its decisions for `take_commit_decisions`.
    pub(crate) fn collecting_decisions(mut self) -> Self {
        self.collect_decisions = true;
        self
    }

    pub(crate) fn tx_certs_of(&self, block: &BlockRef) -> Option<&[SnapperTransactionId]> {
        self.blocks
            .get(block)
            .map(|state| state.tx_certs.as_slice())
    }

    /// The validators whose stances acknowledge `transaction` at `block`, its
    /// author included. Empty if the block has not been processed.
    pub(crate) fn tx_cert_supporters(
        &self,
        block: &BlockRef,
        transaction: SnapperTransactionId,
    ) -> Vec<AuthorityIndex> {
        let Some(state) = self.blocks.get(block) else {
            return vec![];
        };
        let inputs = self.inputs(&transaction);
        self.context
            .committee
            .authorities()
            .map(|(authority, _)| authority)
            .filter(|authority| {
                let stances = if *authority == block.author {
                    Some(state.stances.as_ref())
                } else {
                    self.stances_from(
                        &state.latest,
                        &state.forked,
                        state.truncated_below,
                        state.round,
                        authority.value(),
                    )
                };
                stances.is_some_and(|stances| Self::acks(stances, inputs, transaction))
            })
            .collect()
    }

    fn owned_inputs(&self, data: &[u8]) -> Option<(Vec<SnapperObjectKey>, Option<String>, bool)> {
        match &self.registrar {
            Some(registrar) => registrar(data).map(|registration| {
                (
                    registration.owned_inputs,
                    Some(registration.label),
                    registration.requires_consensus,
                )
            }),
            None => SnapperTransactionEnvelope::decode(data)
                .map(|envelope| (envelope.owned_inputs, None, false)),
        }
    }

    fn record_transaction(&mut self, transaction: &Transaction) -> Option<SnapperTransactionId> {
        let (owned_inputs, label, requires_consensus) = self.owned_inputs(transaction.data())?;
        let id = SnapperTransactionEnvelope::transaction_id(transaction.data());
        if !self.txs.contains_key(&id) {
            let unresolved = owned_inputs
                .iter()
                .filter(|object| !self.is_resolved(object))
                .copied()
                .collect::<Vec<_>>();
            if unresolved.is_empty() {
                return Some(id);
            }
            for object in unresolved {
                self.spenders.entry(object).or_default().insert(id);
            }
            self.txs.insert(
                id,
                TxInfo {
                    inputs: owned_inputs,
                    cert_authors: BTreeSet::new(),
                    label,
                    requires_consensus,
                },
            );
        }
        Some(id)
    }

    fn spenders_in(
        &self,
        txs: &BTreeSet<SnapperTransactionId>,
        object: &SnapperObjectKey,
    ) -> usize {
        self.spenders
            .get(object)
            .map_or(0, |spenders| spenders.intersection(txs).count())
    }

    // ----- Decisions -----

    fn record_observation(
        &mut self,
        object: SnapperObjectKey,
        decision: SnapperObjectDecision,
        path: SnapperResolutionPath,
        round: Round,
    ) {
        let timestamp_ms = self.context.clock.timestamp_utc_ms();
        self.observations
            .entry(object)
            .or_insert(SnapperResolutionObservation {
                decision,
                path,
                round,
                timestamp_ms,
            });
    }

    fn resolve(
        &mut self,
        object: SnapperObjectKey,
        decision: SnapperObjectDecision,
        path: SnapperResolutionPath,
        round: Round,
    ) {
        self.decisions.insert(object, (decision, round));
        if self.collect_decisions {
            self.newly_resolved.push(object);
        }
        self.spenders.remove(&object);
        self.ordered_unlock.remove(&object);
        self.ordered_objects.remove(&object);
        self.first_anchor_round.remove(&object);
        self.timed_out.remove(&object);
        self.record_observation(object, decision, path, round);
    }

    /// Decides Commit for `transaction`, which aborts every transaction that
    /// conflicts with it.
    fn commit(
        &mut self,
        transaction: SnapperTransactionId,
        path: SnapperResolutionPath,
        round: Round,
    ) {
        let decision = SnapperObjectDecision::Commit(transaction);
        let inputs = self.inputs(&transaction).to_vec();
        if inputs
            .iter()
            .any(|object| self.is_resolved(object) && self.decision(object) != Some(decision))
        {
            note_conflicting_decision();
            return;
        }
        for object in inputs {
            if !self.is_resolved(&object) {
                self.resolve(object, decision, path, round);
            }
        }
        self.ordered_certs.remove(&transaction);
    }

    /// Decides Abort for every transaction that spends `object` and releases it.
    fn release(&mut self, object: SnapperObjectKey, path: SnapperResolutionPath, round: Round) {
        match self.decision(&object) {
            None if !self.is_resolved(&object) => {
                self.resolve(object, SnapperObjectDecision::Release, path, round)
            }
            Some(SnapperObjectDecision::Release) | None => {}
            Some(SnapperObjectDecision::Commit(_)) => note_conflicting_decision(),
        }
    }

    /// Releases `object` and records the stances at `block`, whose certificate
    /// decided the Abort.
    fn release_with_evidence(
        &mut self,
        object: SnapperObjectKey,
        block: BlockRef,
        path: SnapperResolutionPath,
        round: Round,
    ) {
        let validators = self.evidence_at(block, &object);
        self.release(object, path, round);
        if let Some(validators) = validators {
            self.abort_evidence.insert(
                object,
                (
                    SnapperAbortEvidence {
                        block,
                        path,
                        validators,
                    },
                    round,
                ),
            );
        }
    }

    fn evidence_at(&self, block: BlockRef, object: &SnapperObjectKey) -> Option<Vec<SnapperEvidence>> {
        let state = self.blocks.get(&block)?;
        let author = block.author.value();
        let evidence = (0..self.context.committee.size())
            .map(|v| {
                let stances = if v == author {
                    Some(state.stances.as_ref())
                } else {
                    self.stances_from(&state.latest, &state.forked, state.truncated_below, state.round, v)
                };
                match stances.and_then(|stances| stances.get(object)) {
                    Some(ObjectStance {
                        stance: Stance::Bottom,
                        had_tx,
                        reason: Some(reason),
                    }) => SnapperEvidence::Bottom {
                        reason: *reason,
                        retracted: *had_tx,
                    },
                    Some(ObjectStance {
                        stance: Stance::Tx(_),
                        ..
                    }) => SnapperEvidence::Ack,
                    _ => SnapperEvidence::NoStance,
                }
            })
            .collect();
        Some(evidence)
    }

    fn can_commit(&self, transaction: &SnapperTransactionId) -> bool {
        !self.inputs(transaction).is_empty() && !self.is_resolved_against(transaction)
    }

    fn stake_of(&self, v: usize) -> Stake {
        let committee = &self.context.committee;
        committee.stake(committee.to_authority_index(v).unwrap())
    }

    fn quorum(&self) -> Stake {
        self.context.committee.quorum_threshold()
    }

    /// 2f+1 validators, by stake.
    fn direct_threshold(&self) -> Stake {
        let faulty = self.context.committee.total_stake() - self.quorum();
        2 * faulty + 1
    }

    // ----- Causal-history summaries -----

    /// Whether `low` is on the chain of own ancestors of `high`.
    fn on_chain(&self, high: BlockRef, low: BlockRef) -> bool {
        let mut current = Some(high);
        while let Some(reference) = current {
            if reference == low {
                return true;
            }
            let Some(state) = self.blocks.get(&reference) else {
                return false;
            };
            if state.round <= low.round {
                return false;
            }
            current = state.own_prev;
        }
        false
    }

    fn merge_latest(
        &self,
        latest: &mut [Option<BlockRef>],
        forked: &mut [bool],
        author: usize,
        candidate: BlockRef,
    ) {
        match latest[author] {
            None => latest[author] = Some(candidate),
            Some(current) if current == candidate => {}
            Some(current) => {
                let (high, low) = if current.round >= candidate.round {
                    (current, candidate)
                } else {
                    (candidate, current)
                };
                // A block below the window cannot be read, so it cannot fork.
                if high.round == low.round
                    || (low.round + self.window >= high.round && !self.on_chain(high, low))
                {
                    forked[author] = true;
                }
                latest[author] = Some(high);
            }
        }
    }

    fn summarize(
        &self,
        ancestors: &[BlockRef],
        own_transactions: &[SnapperTransactionId],
    ) -> HistorySummary {
        let n = self.context.committee.size();
        let mut summary = HistorySummary {
            latest: vec![None; n],
            forked: vec![false; n],
            truncated_below: GENESIS_ROUND,
            txs: own_transactions
                .iter()
                .filter(|tx| self.is_active(tx))
                .copied()
                .collect(),
            certified: BTreeSet::new(),
        };
        for ancestor in ancestors {
            let Some(state) = self.blocks.get(ancestor) else {
                if ancestor.round != GENESIS_ROUND {
                    summary.truncated_below = summary.truncated_below.max(ancestor.round);
                }
                continue;
            };
            summary.truncated_below = summary.truncated_below.max(state.truncated_below);
            for author in 0..n {
                summary.forked[author] |= state.forked[author];
                if let Some(candidate) = state.latest[author] {
                    self.merge_latest(
                        &mut summary.latest,
                        &mut summary.forked,
                        author,
                        candidate,
                    );
                }
            }
            summary
                .txs
                .extend(state.txs.iter().filter(|tx| self.is_active(tx)));
            summary
                .certified
                .extend(state.certified.iter().filter(|tx| self.is_active(tx)));
        }
        summary
    }

    /// Cumulative stances of an author at a block, from those at its previous
    /// block, the transactions that enter its history, and its Bottom entries.
    fn derive_stances(
        &self,
        previous: Option<&Stances>,
        txs: &BTreeSet<SnapperTransactionId>,
        new_txs: &[SnapperTransactionId],
        entries: &BTreeMap<SnapperObjectKey, SnapperBottomReason>,
    ) -> Stances {
        let mut stances = previous
            .map(|previous| {
                previous
                    .iter()
                    .filter(|(object, _)| !self.is_resolved(object))
                    .map(|(object, stance)| (*object, *stance))
                    .collect::<Stances>()
            })
            .unwrap_or_default();
        for transaction in new_txs {
            for object in self.inputs(transaction) {
                if self.is_resolved(object) || stances.contains_key(object) {
                    continue;
                }
                // This is the first block of the author whose history holds a
                // transaction that spends the version.
                let stance = if let Some(reason) = entries.get(object) {
                    ObjectStance {
                        stance: Stance::Bottom,
                        had_tx: false,
                        reason: Some(*reason),
                    }
                } else if self.spenders_in(txs, object) == 1 {
                    ObjectStance {
                        stance: Stance::Tx(*transaction),
                        had_tx: true,
                        reason: None,
                    }
                } else {
                    ObjectStance {
                        stance: Stance::None,
                        had_tx: false,
                        reason: None,
                    }
                };
                stances.insert(*object, stance);
            }
        }
        for (object, reason) in entries {
            if self.is_resolved(object) {
                continue;
            }
            stances
                .entry(*object)
                .and_modify(|stance| {
                    stance.stance = Stance::Bottom;
                    stance.reason = Some(*reason);
                })
                .or_insert(ObjectStance {
                    stance: Stance::Bottom,
                    had_tx: false,
                    reason: Some(*reason),
                });
        }
        stances
    }

    /// Stances of validator `v` at a block with summary `summary` and round
    /// `round`; `None` when they do not count.
    fn stances_of<'a>(
        &'a self,
        summary: &HistorySummary,
        round: Round,
        v: usize,
    ) -> Option<&'a Stances> {
        self.stances_from(&summary.latest, &summary.forked, summary.truncated_below, round, v)
    }

    fn stances_from<'a>(
        &'a self,
        latest: &[Option<BlockRef>],
        forked: &[bool],
        truncated_below: Round,
        round: Round,
        v: usize,
    ) -> Option<&'a Stances> {
        if forked[v] {
            return None;
        }
        let latest = latest[v]?;
        if latest.round + self.window < round || latest.round <= truncated_below {
            return None;
        }
        let state = self.blocks.get(&latest)?;
        (!state.stances_unknown).then_some(state.stances.as_ref())
    }

    fn acks(stances: &Stances, inputs: &[SnapperObjectKey], transaction: SnapperTransactionId) -> bool {
        !inputs.is_empty()
            && inputs.iter().all(|object| {
                stances
                    .get(object)
                    .is_some_and(|stance| stance.stance == Stance::Tx(transaction))
            })
    }

    /// Whether `n - f` validators ACK `transaction` at a block, given the
    /// stances of its author.
    fn forms_tx_cert(
        &self,
        summary: &HistorySummary,
        round: Round,
        author: usize,
        author_stances: &Stances,
        transaction: SnapperTransactionId,
    ) -> bool {
        let inputs = self.inputs(&transaction);
        if !Self::acks(author_stances, inputs, transaction) {
            return false;
        }
        let committee = &self.context.committee;
        let mut stake = self.stake_of(author);
        for v in 0..committee.size() {
            if v == author {
                continue;
            }
            if self
                .stances_of(summary, round, v)
                .is_some_and(|stances| Self::acks(stances, inputs, transaction))
            {
                stake += self.stake_of(v);
            }
        }
        stake >= self.quorum()
    }

    /// Stake of validators at Bottom on `object`, and of those among them that
    /// cast skip votes.
    fn bottom_stake(
        &self,
        summary: &HistorySummary,
        round: Round,
        author: usize,
        author_stances: &Stances,
        object: &SnapperObjectKey,
    ) -> (Stake, Stake) {
        let committee = &self.context.committee;
        let (mut unlock, mut skip) = (0, 0);
        for v in 0..committee.size() {
            let stances = if v == author {
                Some(author_stances)
            } else {
                self.stances_of(summary, round, v)
            };
            if let Some(stance) = stances.and_then(|stances| stances.get(object))
                && stance.stance == Stance::Bottom
            {
                let stake = self.stake_of(v);
                unlock += stake;
                if !stance.had_tx {
                    skip += stake;
                }
            }
        }
        (unlock, skip)
    }

    // ----- Block insertion -----

    pub(crate) fn add_block(&mut self, block: &VerifiedBlock) {
        let reference = block.reference();
        if reference.round <= self.gc_round
            || self.blocks.contains_key(&reference)
            || self.pending.contains_key(&reference)
        {
            return;
        }
        let waiting = block.ancestors().iter().any(|ancestor| {
            ancestor.round > self.gc_round && !self.blocks.contains_key(ancestor)
        });
        if waiting {
            self.pending.insert(reference, block.clone());
            return;
        }
        self.insert(block);
        self.insert_ready_pending();
    }

    fn insert_ready_pending(&mut self) {
        loop {
            let ready = self
                .pending
                .iter()
                .find(|(_, block)| {
                    block.ancestors().iter().all(|ancestor| {
                        ancestor.round <= self.gc_round || self.blocks.contains_key(ancestor)
                    })
                })
                .map(|(reference, _)| *reference);
            let Some(reference) = ready else {
                return;
            };
            let block = self.pending.remove(&reference).unwrap();
            self.insert(&block);
        }
    }

    fn insert(&mut self, block: &VerifiedBlock) {
        let reference = block.reference();
        let author = block.author().value();
        let own_transactions = block
            .transactions()
            .iter()
            .filter_map(|tx| self.record_transaction(tx))
            .collect::<Vec<_>>();
        let mut summary = self.summarize(block.ancestors(), &own_transactions);
        if summary.truncated_below > GENESIS_ROUND {
            self.truncated_insertions += 1;
        }
        let own_prev = block
            .ancestors()
            .first()
            .filter(|ancestor| ancestor.author == block.author() && ancestor.round != GENESIS_ROUND)
            .copied();
        if let Some(own_prev) = own_prev
            && let Some(current) = summary.latest[author]
            && current != own_prev
        {
            // Another branch of the author is in the history.
            summary.forked[author] = true;
        }
        summary.latest[author] = Some(reference);

        let previous = own_prev.and_then(|own_prev| self.blocks.get(&own_prev));
        let stances_unknown = match (own_prev, previous) {
            (Some(_), None) => true,
            (_, Some(previous)) => previous.stances_unknown,
            (None, None) => false,
        };
        let empty = BTreeSet::new();
        let previous_txs = previous.map_or(&empty, |previous| previous.txs.as_ref());
        let new_txs = summary
            .txs
            .difference(previous_txs)
            .copied()
            .collect::<Vec<_>>();
        let entries = block
            .snapper_object_stance_votes()
            .iter()
            .filter(|vote| vote.stance == SnapperObjectStance::Bottom)
            .map(|vote| (vote.object, vote.reason))
            .collect::<BTreeMap<_, _>>();
        let stances = self.derive_stances(
            previous.map(|previous| previous.stances.as_ref()),
            &summary.txs,
            &new_txs,
            &entries,
        );

        let round = reference.round;
        // A block whose author's stances are unknown or forked forms nothing.
        let mut tx_certs = Vec::new();
        let mut objects = BTreeSet::new();
        if !stances_unknown && !summary.forked[author] {
            for transaction in &summary.txs {
                objects.extend(self.inputs(transaction).iter().copied());
                if self.is_resolved_against(transaction) {
                    continue;
                }
                if self.forms_tx_cert(&summary, round, author, &stances, *transaction) {
                    tx_certs.push(*transaction);
                }
            }
        }
        let mut skip_certs = Vec::new();
        let mut unlock_certs = Vec::new();
        for object in objects {
            if self.is_resolved(&object) {
                continue;
            }
            let (unlock, skip) = self.bottom_stake(&summary, round, author, &stances, &object);
            if unlock >= self.quorum() {
                unlock_certs.push(object);
            }
            if skip >= self.quorum() {
                skip_certs.push(object);
            }
        }
        summary.certified.extend(tx_certs.iter().copied());

        if self.latest_by_author[author].is_none_or(|latest| latest.round < round) {
            self.latest_by_author[author] = Some(reference);
        }
        self.blocks.insert(
            reference,
            BlockState {
                round,
                own_prev,
                latest: summary.latest,
                forked: summary.forked,
                truncated_below: summary.truncated_below,
                stances_unknown,
                txs: Arc::new(summary.txs),
                stances: Arc::new(stances),
                certified: Arc::new(summary.certified),
                tx_certs: tx_certs.clone(),
                unlock_certs,
            },
        );

        // Direct decisions: blocks of 2f+1 validators each form a transaction
        // certificate, or one block forms a skip certificate.
        for transaction in tx_certs {
            let Some(info) = self.txs.get_mut(&transaction) else {
                continue;
            };
            info.cert_authors.insert(block.author());
            let stake = info
                .cert_authors
                .iter()
                .map(|author| self.context.committee.stake(*author))
                .sum::<Stake>();
            if stake >= self.direct_threshold() {
                if self.txs[&transaction].requires_consensus {
                    // Decided by the committed anchor that orders it.
                } else if self.can_commit(&transaction) {
                    if self.is_active(&transaction) {
                        self.commit(transaction, SnapperResolutionPath::Fast, round);
                    }
                } else if self.inputs(&transaction).iter().any(|object| {
                    self.decision(object)
                        .is_some_and(|d| d != SnapperObjectDecision::Commit(transaction))
                }) {
                    // Blocks of 2f+1 validators certify a transaction whose
                    // input was decided otherwise.
                    note_conflicting_decision();
                }
            }
        }
        for object in skip_certs {
            if !self.is_resolved(&object) {
                self.release_with_evidence(object, reference, SnapperResolutionPath::Fast, round);
            } else if matches!(self.decision(&object), Some(SnapperObjectDecision::Commit(_))) {
                note_conflicting_decision();
            }
        }
    }

    // ----- Committed anchors -----

    /// Applies the anchor rules on the blocks ordered up to `anchor`.
    pub(crate) fn on_committed_anchor(
        &mut self,
        anchor: BlockRef,
        committed_blocks: &[VerifiedBlock],
    ) -> Vec<(SnapperObjectKey, SnapperObjectDecision)> {
        let mut sorted = committed_blocks.to_vec();
        sorted.sort_by_key(|block| block.round());
        for block in &sorted {
            self.add_block(block);
        }
        for block in &sorted {
            let reference = block.reference();
            if let Some(state) = self.blocks.get(&reference) {
                self.ordered_certs.extend(state.tx_certs.iter().copied());
                for object in &state.unlock_certs {
                    self.ordered_unlock.entry(*object).or_insert(reference);
                }
            } else if reference.round > self.gc_round {
                self.ordered_without_state += 1;
            }
            for transaction in block.transactions() {
                let Some(id) = self.record_transaction(transaction) else {
                    continue;
                };
                for object in self.inputs(&id).to_vec() {
                    if !self.is_resolved(&object) {
                        self.ordered_objects.insert(object);
                        self.first_anchor_round.entry(object).or_insert(anchor.round);
                    }
                }
            }
        }

        let mut changed = Vec::new();
        for object in self.ordered_objects.clone() {
            if self.is_resolved(&object) {
                continue;
            }
            let certified = self
                .spenders
                .get(&object)
                .into_iter()
                .flatten()
                .copied()
                .filter(|tx| self.ordered_certs.contains(tx) && !self.is_resolved_against(tx))
                .collect::<Vec<_>>();
            if let Some(transaction) = certified.first().copied() {
                if certified.len() > 1 {
                    note_conflicting_decision();
                }
                self.commit(transaction, SnapperResolutionPath::CommittedAnchor, anchor.round);
            } else if let Some(block) = self.ordered_unlock.get(&object).copied() {
                self.release_with_evidence(
                    object,
                    block,
                    SnapperResolutionPath::CommittedAnchor,
                    anchor.round,
                );
            } else if let Some(timeout) = snapper_eval_timeout_rounds()
                && anchor.round >= self.first_anchor_round[&object] + timeout
            {
                self.timed_out.insert(object);
            }
            if let Some(decision) = self.decision(&object) {
                changed.push((object, decision));
            }
        }
        self.ordered_certs.retain(|tx| self.txs.contains_key(tx));
        changed
    }

    // ----- Proposals -----

    /// Bottom entries for the block that this validator proposes in
    /// `proposal_round` with `ancestors` and `transactions`. ACKs are implicit.
    pub(crate) fn proposal_entries(
        &mut self,
        proposal_round: Round,
        ancestors: &[BlockRef],
        transactions: &[Transaction],
    ) -> Vec<SnapperObjectStanceVote> {
        let own = self.context.own_index;
        let withholding = snapper_eval_withholding(own);
        let own_transactions = transactions
            .iter()
            .filter_map(|tx| self.record_transaction(tx))
            .collect::<Vec<_>>();
        let summary = self.summarize(ancestors, &own_transactions);
        let own_prev = ancestors
            .first()
            .filter(|ancestor| ancestor.author == own && ancestor.round != GENESIS_ROUND)
            .copied();
        let previous = own_prev.and_then(|own_prev| self.blocks.get(&own_prev));
        let previous_stances = previous.map(|previous| previous.stances.clone());
        let empty = BTreeSet::new();
        let previous_txs = previous.map_or(&empty, |previous| previous.txs.as_ref());
        let new_txs = summary
            .txs
            .difference(previous_txs)
            .copied()
            .collect::<Vec<_>>();

        // A transaction that enters the history: ACK it on all of its inputs,
        // or declare Bottom on every input on which the stance is none.
        let mut entries = BTreeMap::new();
        let before = self.derive_stances(previous_stances.as_deref(), &summary.txs, &[], &entries);
        for transaction in &new_txs {
            if self.is_resolved_against(transaction) {
                continue;
            }
            let inputs = self.inputs(transaction).to_vec();
            let sole = inputs
                .iter()
                .all(|object| self.spenders_in(&summary.txs, object) == 1);
            let approves = withholding.is_none() && snapper_eval_approves(own, *transaction);
            if sole && approves {
                continue;
            }
            let reason = if sole {
                SnapperBottomReason::Rejection
            } else {
                SnapperBottomReason::Conflict
            };
            for object in inputs {
                let at_none = before
                    .get(&object)
                    .is_none_or(|stance| stance.stance == Stance::None);
                if !self.is_resolved(&object) && at_none {
                    entries.entry(object).or_insert(reason);
                }
            }
        }

        // Recovery: conflicted, timed out, or an input of a transaction that is
        // resolved against.
        let stances = self.derive_stances(
            previous_stances.as_deref(),
            &summary.txs,
            &new_txs,
            &entries,
        );
        let mut recovery = self.timed_out.clone();
        for transaction in summary.txs.iter() {
            let resolved_against = self.is_resolved_against(transaction);
            for object in self.inputs(transaction) {
                if self.is_resolved(object) {
                    continue;
                }
                if resolved_against || self.spenders_in(&summary.txs, object) >= 2 {
                    recovery.insert(*object);
                }
            }
        }
        let author = own.value();
        for object in recovery {
            if self.is_resolved(&object) {
                continue;
            }
            let retract = match stances.get(&object).map(|stance| stance.stance) {
                None | Some(Stance::None) => true,
                Some(Stance::Bottom) => false,
                Some(Stance::Tx(transaction)) => {
                    self.is_resolved_against(&transaction)
                        || !(summary.certified.contains(&transaction)
                            || self.forms_tx_cert(
                                &summary,
                                proposal_round,
                                author,
                                &stances,
                                transaction,
                            ))
                }
            };
            if retract {
                // The recovery cause: a conflict at this block, else a timeout
                // or a transaction resolved against on another input.
                let reason = if self.spenders_in(&summary.txs, &object) >= 2 {
                    SnapperBottomReason::Conflict
                } else {
                    SnapperBottomReason::Timeout
                };
                entries.entry(object).or_insert(reason);
            }
        }
        entries
            .into_iter()
            .map(|(object, reason)| SnapperObjectStanceVote {
                object,
                stance: SnapperObjectStance::Bottom,
                reason,
            })
            .collect()
    }

    // ----- Garbage collection -----

    pub(crate) fn update_gc_round(&mut self, gc_round: Round) {
        self.gc_round = gc_round;
        // Blocks within `window` rounds of an insertable block stay readable.
        let keep_from = gc_round.saturating_sub(self.window);
        self.blocks.retain(|reference, _| reference.round >= keep_from);
        self.insert_ready_pending();
        self.pending.retain(|reference, _| reference.round > gc_round);

        let prune_before = keep_from;
        let pruned = self
            .decisions
            .iter()
            .filter(|(_, (_, round))| *round < prune_before)
            .map(|(object, _)| *object)
            .collect::<Vec<_>>();
        for object in pruned {
            self.decisions.remove(&object);
            let version = self.resolved_versions.entry(object.object_id).or_insert(0);
            *version = (*version).max(object.version);
        }
        let inactive = self
            .txs
            .iter()
            .filter(|(_, info)| {
                info.inputs.iter().all(|object| {
                    self.is_resolved(object) && !self.decisions.contains_key(object)
                })
            })
            .map(|(tx, _)| *tx)
            .collect::<Vec<_>>();
        for transaction in inactive {
            self.txs.remove(&transaction);
        }
        let observations_from = gc_round.saturating_sub(OBSERVATION_RETENTION_ROUNDS);
        self.observations
            .retain(|_, observation| observation.round >= observations_from);
        self.abort_evidence
            .retain(|_, (_, round)| *round >= observations_from);
    }

    // ----- Read-only hooks -----

    pub(crate) fn decision_of(&self, object: &SnapperObjectKey) -> Option<SnapperObjectDecision> {
        self.decision(object)
    }

    pub(crate) fn observation(
        &self,
        object: &SnapperObjectKey,
    ) -> Option<SnapperResolutionObservation> {
        self.observations.get(object).copied()
    }

    /// The decisions reached since the last call, in object order. A tracker
    /// fed committed blocks only gives the same list for the same commit on
    /// every validator. The local resolution time is left out because it
    /// differs between validators.
    pub(crate) fn take_commit_decisions(&mut self) -> Vec<SnapperCommitDecision> {
        let mut objects = std::mem::take(&mut self.newly_resolved);
        objects.sort();
        objects.dedup();
        objects
            .into_iter()
            .filter_map(|object| {
                let observation = self.observations.get(&object)?;
                let label = match observation.decision {
                    SnapperObjectDecision::Commit(id) => {
                        self.txs.get(&id).and_then(|info| info.label.clone())
                    }
                    SnapperObjectDecision::Release => None,
                };
                Some(SnapperCommitDecision {
                    object,
                    decision: observation.decision,
                    path: observation.path,
                    round: observation.round,
                    label,
                })
            })
            .collect()
    }

    pub(crate) fn abort_evidence(&self, object: &SnapperObjectKey) -> Option<SnapperAbortEvidence> {
        self.abort_evidence.get(object).map(|(evidence, _)| evidence.clone())
    }

    pub(crate) fn own_stance(&self, object: &SnapperObjectKey) -> Option<SnapperObjectStance> {
        let latest = self.latest_by_author[self.context.own_index.value()]?;
        match self.blocks.get(&latest)?.stances.get(object)?.stance {
            Stance::Tx(transaction) => Some(SnapperObjectStance::Transaction(transaction)),
            Stance::Bottom => Some(SnapperObjectStance::Bottom),
            Stance::None => None,
        }
    }

    pub(crate) fn has_transaction_certificate(&self, transaction: SnapperTransactionId) -> bool {
        self.txs
            .get(&transaction)
            .is_some_and(|info| !info.cert_authors.is_empty())
    }

    pub(crate) fn author_certificate_visible(
        &self,
        author: usize,
        transaction: SnapperTransactionId,
    ) -> bool {
        self.latest_by_author
            .get(author)
            .copied()
            .flatten()
            .and_then(|latest| self.blocks.get(&latest))
            .is_some_and(|state| state.certified.contains(&transaction))
    }

    /// Evaluation-only: sizes of the Snapper structures.
    pub(crate) fn sizes(&self) -> Vec<(&'static str, usize)> {
        let stance_entries = self
            .blocks
            .values()
            .map(|state| state.stances.len())
            .sum::<usize>();
        let history_txs = self
            .blocks
            .values()
            .map(|state| state.txs.len() + state.certified.len())
            .sum::<usize>();
        vec![
            ("blocks", self.blocks.len()),
            ("block_stance_entries", stance_entries),
            ("block_history_tx_entries", history_txs),
            ("pending", self.pending.len()),
            ("txs", self.txs.len()),
            ("spenders", self.spenders.len()),
            ("decisions", self.decisions.len()),
            ("resolved_versions", self.resolved_versions.len()),
            ("ordered_certs", self.ordered_certs.len()),
            ("ordered_unlock", self.ordered_unlock.len()),
            ("abort_evidence", self.abort_evidence.len()),
            ("ordered_objects", self.ordered_objects.len()),
            ("first_anchor_round", self.first_anchor_round.len()),
            ("timed_out", self.timed_out.len()),
            ("observations", self.observations.len()),
            ("truncated_insertions", self.truncated_insertions as usize),
            ("ordered_without_state", self.ordered_without_state as usize),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::{TestBlock, genesis_blocks};

    /// The three patterns of Figure 1 of the paper, with n = 4 and f = 1.
    /// Validators v1..v4 of the figure are authorities 0..3; round r is 1.
    fn context(own: u32) -> Arc<Context> {
        let (context, _) = Context::new_for_test(4);
        Arc::new(context.with_authority_index(AuthorityIndex::new_for_test(own)))
    }

    fn object() -> SnapperObjectKey {
        SnapperObjectKey {
            object_id: [9; SNAPPER_OBJECT_ID_LENGTH],
            version: 0,
        }
    }

    fn transaction(salt: u8) -> Transaction {
        Transaction::new(SnapperTransactionEnvelope::new(vec![object()], vec![salt; 8]).encode())
    }

    fn id(transaction: &Transaction) -> SnapperTransactionId {
        SnapperTransactionEnvelope::transaction_id(transaction.data())
    }

    fn block(
        round: Round,
        author: u32,
        ancestors: &[&VerifiedBlock],
        transactions: Vec<Transaction>,
        bottom: Option<SnapperBottomReason>,
    ) -> VerifiedBlock {
        let votes = bottom
            .map(|reason| SnapperObjectStanceVote {
                object: object(),
                stance: SnapperObjectStance::Bottom,
                reason,
            })
            .into_iter()
            .collect();
        VerifiedBlock::new_for_test(
            TestBlock::new(round, author)
                .set_ancestors(ancestors.iter().map(|b| b.reference()).collect())
                .set_transactions(transactions)
                .set_snapper_object_stance_votes(votes)
                .build(),
        )
    }

    fn genesis_round(transactions: Vec<(u32, Transaction)>) -> Vec<VerifiedBlock> {
        let genesis = genesis_blocks(&context(0));
        let genesis = genesis.iter().collect::<Vec<_>>();
        (0..4)
            .map(|author| {
                let txs = transactions
                    .iter()
                    .filter(|(a, _)| *a == author)
                    .map(|(_, tx)| tx.clone())
                    .collect();
                let mut ancestors = genesis.clone();
                ancestors.rotate_left(author as usize);
                block(1, author, &ancestors, txs, None)
            })
            .collect()
    }

    fn decision(tracker: &SnapperTracker) -> Option<(SnapperObjectDecision, SnapperResolutionPath)> {
        tracker
            .observation(&object())
            .map(|observation| (observation.decision, observation.path))
    }

    #[test]
    fn figure_1a_direct_commit() {
        let tx = transaction(1);
        let r1 = genesis_round(vec![(0, tx.clone())]);
        let a11 = block(2, 0, &[&r1[0], &r1[1], &r1[2]], vec![], None);
        let a12 = block(2, 1, &[&r1[1], &r1[0], &r1[2]], vec![], None);
        let a13 = block(2, 2, &[&r1[2], &r1[0], &r1[3]], vec![], None);
        let r2 = [&a11, &a12, &a13];
        let a21 = block(3, 0, &r2, vec![], None);
        let a22 = block(3, 1, &[&a12, &a11, &a13], vec![], None);
        let a23 = block(3, 2, &[&a13, &a11, &a12], vec![], None);

        let mut tracker = SnapperTracker::new(context(0));
        for b in r1.iter().chain([&a11, &a12, &a13]) {
            tracker.add_block(b);
        }
        // ACKs are implicit: v1 declares nothing for its round r+2 block.
        let refs = r2.iter().map(|b| b.reference()).collect::<Vec<_>>();
        assert!(tracker.proposal_entries(3, &refs, &[]).is_empty());
        assert_eq!(
            tracker.own_stance(&object()),
            Some(SnapperObjectStance::Transaction(id(&tx)))
        );

        tracker.add_block(&a21);
        assert_eq!(tracker.blocks[&a21.reference()].tx_certs, vec![id(&tx)]);
        assert!(decision(&tracker).is_none());
        tracker.add_block(&a22);
        assert!(decision(&tracker).is_none());
        tracker.add_block(&a23);
        assert_eq!(
            decision(&tracker),
            Some((SnapperObjectDecision::Commit(id(&tx)), SnapperResolutionPath::Fast))
        );
    }

    #[test]
    fn figure_1b_direct_abort_from_one_skip_certificate() {
        let tx = transaction(2);
        let r1 = genesis_round(vec![(0, tx.clone())]);
        let b11 = block(2, 0, &[&r1[0], &r1[1], &r1[2]], vec![], None);
        let b12 = block(2, 1, &[&r1[1], &r1[0], &r1[2]], vec![], Some(SnapperBottomReason::Rejection));
        let b13 = block(2, 2, &[&r1[2], &r1[0], &r1[3]], vec![], Some(SnapperBottomReason::Rejection));
        let b14 = block(2, 3, &[&r1[3], &r1[0], &r1[2]], vec![], Some(SnapperBottomReason::Rejection));
        let b21 = block(3, 0, &[&b11, &b12, &b13], vec![], None);
        let b22 = block(3, 1, &[&b12, &b13, &b14], vec![], None);

        let mut tracker = SnapperTracker::new(context(0));
        for b in r1.iter().chain([&b11, &b12, &b13, &b14, &b21]) {
            tracker.add_block(b);
        }
        assert!(decision(&tracker).is_none());
        tracker.add_block(&b22);
        assert_eq!(
            decision(&tracker),
            Some((SnapperObjectDecision::Release, SnapperResolutionPath::Fast))
        );
        let evidence = tracker.abort_evidence(&object()).unwrap();
        assert_eq!(evidence.block, b22.reference());
        let rejection = SnapperEvidence::Bottom {
            reason: SnapperBottomReason::Rejection,
            retracted: false,
        };
        assert_eq!(
            evidence.validators,
            vec![SnapperEvidence::Ack, rejection, rejection, rejection]
        );
    }

    #[test]
    fn figure_1c_bivalent_committed_anchor_decides() {
        let tx = transaction(3);
        let tx_prime = transaction(4);
        let r1 = genesis_round(vec![(0, tx.clone()), (3, tx_prime.clone())]);
        let c11 = block(2, 0, &[&r1[0], &r1[1], &r1[2]], vec![], None);
        let c12 = block(2, 1, &[&r1[1], &r1[0], &r1[2]], vec![], None);
        let c13 = block(2, 2, &[&r1[2], &r1[0], &r1[1]], vec![], None);
        let c14 = block(2, 3, &[&r1[3], &r1[1], &r1[2]], vec![], None);
        let c21 = block(3, 0, &[&c11, &c12, &c13], vec![], None);
        let c22 = block(3, 1, &[&c12, &c11, &c14], vec![], Some(SnapperBottomReason::Conflict));
        let c23 = block(3, 2, &[&c13, &c11, &c14], vec![], Some(SnapperBottomReason::Conflict));
        let c24 = block(3, 3, &[&c14, &c12, &c13], vec![], Some(SnapperBottomReason::Conflict));
        let c31 = block(4, 0, &[&c21, &c22, &c23], vec![], None);
        let c32 = block(4, 1, &[&c22, &c23, &c24], vec![], None);
        let c33 = block(4, 2, &[&c23, &c22, &c24], vec![], None);
        let c34 = block(4, 3, &[&c24, &c22, &c23], vec![], None);
        let anchor = block(5, 0, &[&c31, &c32, &c33], vec![], None);
        let round2 = [&c11, &c12, &c13, &c14];

        // The proposers compute the entries shown in the figure.
        for (own, ancestors, retracts) in [
            (0, [&c11, &c12, &c13], false),
            (1, [&c12, &c11, &c14], true),
            (2, [&c13, &c11, &c14], true),
            (3, [&c14, &c12, &c13], true),
        ] {
            let mut tracker = SnapperTracker::new(context(own));
            for b in r1.iter().chain(round2) {
                tracker.add_block(b);
            }
            let refs = ancestors.iter().map(|b| b.reference()).collect::<Vec<_>>();
            assert_eq!(!tracker.proposal_entries(3, &refs, &[]).is_empty(), retracts, "v{}", own + 1);
        }

        let all = r1
            .iter()
            .chain(round2)
            .chain([&c21, &c22, &c23, &c24, &c31, &c32, &c33, &c34])
            .cloned()
            .collect::<Vec<_>>();
        let mut tracker = SnapperTracker::new(context(0));
        for b in &all {
            tracker.add_block(b);
        }
        assert_eq!(tracker.blocks[&c21.reference()].tx_certs, vec![id(&tx)]);
        for b in [&c32, &c33, &c34] {
            assert_eq!(tracker.blocks[&b.reference()].unlock_certs, vec![object()]);
        }
        // Unlock votes are not skip votes, and one certificate block is not
        // enough for a direct Commit.
        assert!(decision(&tracker).is_none());
        // v1 keeps its ACK: a certificate is visible to it.
        let refs = [&c21, &c22, &c23].iter().map(|b| b.reference()).collect::<Vec<_>>();
        assert!(tracker.proposal_entries(4, &refs, &[]).is_empty());

        // An anchor that orders both kinds of certificate commits tx.
        tracker.add_block(&anchor);
        let mut ordered = all.clone();
        ordered.push(anchor.clone());
        tracker.on_committed_anchor(anchor.reference(), &ordered);
        assert_eq!(
            decision(&tracker),
            Some((
                SnapperObjectDecision::Commit(id(&tx)),
                SnapperResolutionPath::CommittedAnchor
            ))
        );

        // An anchor that orders only the unlock certificate releases the version.
        let mut tracker = SnapperTracker::new(context(1));
        for b in &all {
            tracker.add_block(b);
        }
        let ordered = all
            .iter()
            .filter(|b| b.reference() != c21.reference() && b.round() < 4 || b.reference() == c32.reference())
            .cloned()
            .collect::<Vec<_>>();
        tracker.on_committed_anchor(c32.reference(), &ordered);
        assert_eq!(
            decision(&tracker),
            Some((SnapperObjectDecision::Release, SnapperResolutionPath::CommittedAnchor))
        );
    }

    /// The three reason codes, as the proposer sets them.
    #[test]
    fn bottom_reason_codes() {
        // Rejection: the predicate of v2 rejects the transaction.
        let rejected = transaction(5);
        crate::snapper::set_snapper_eval_config(crate::snapper::SnapperEvalConfig {
            rejecting: [(id(&rejected), [1u32].into_iter().collect())]
                .into_iter()
                .collect(),
            ..Default::default()
        });
        let r1 = genesis_round(vec![(0, rejected)]);
        let mut tracker = SnapperTracker::new(context(1));
        for b in &r1 {
            tracker.add_block(b);
        }
        let refs = [&r1[1], &r1[0], &r1[2]].iter().map(|b| b.reference()).collect::<Vec<_>>();
        let entries = tracker.proposal_entries(2, &refs, &[]);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].reason, SnapperBottomReason::Rejection);

        // Conflict: v2 sees tx and tx' at its first block that touches the version.
        let r1 = genesis_round(vec![(0, transaction(6)), (3, transaction(7))]);
        let mut tracker = SnapperTracker::new(context(1));
        for b in &r1 {
            tracker.add_block(b);
        }
        let refs = [&r1[1], &r1[0], &r1[3]].iter().map(|b| b.reference()).collect::<Vec<_>>();
        let entries = tracker.proposal_entries(2, &refs, &[]);
        assert_eq!(entries[0].reason, SnapperBottomReason::Conflict);

        // Timeout: v2 ACKed, the version timed out and no certificate is visible.
        let r1 = genesis_round(vec![(0, transaction(8))]);
        let ack = block(2, 1, &[&r1[1], &r1[0], &r1[2]], vec![], None);
        let mut tracker = SnapperTracker::new(context(1));
        for b in r1.iter().chain([&ack]) {
            tracker.add_block(b);
        }
        assert!(matches!(
            tracker.own_stance(&object()),
            Some(SnapperObjectStance::Transaction(_))
        ));
        tracker.timed_out.insert(object());
        let refs = [&ack, &r1[0], &r1[2]].iter().map(|b| b.reference()).collect::<Vec<_>>();
        let entries = tracker.proposal_entries(3, &refs, &[]);
        assert_eq!(entries[0].reason, SnapperBottomReason::Timeout);

        // A Bottom entry: the version (32 + 8 bytes), the stance and the reason.
        let size = bcs::to_bytes(&entries[0]).unwrap().len();
        assert_eq!(size, SNAPPER_OBJECT_ID_LENGTH + 8 + 1 + 1);
    }

    /// Figure 1(c) without the certificate of v1: v2, v3 and v4 retract after
    /// the conflict and an anchor orders their unlock certificate.
    #[test]
    fn anchor_abort_evidence_shows_retracted_acks() {
        let r1 = genesis_round(vec![(0, transaction(9)), (3, transaction(10))]);
        let c11 = block(2, 0, &[&r1[0], &r1[1], &r1[2]], vec![], None);
        let c12 = block(2, 1, &[&r1[1], &r1[0], &r1[2]], vec![], None);
        let c13 = block(2, 2, &[&r1[2], &r1[0], &r1[1]], vec![], None);
        let c14 = block(2, 3, &[&r1[3], &r1[1], &r1[2]], vec![], None);
        let conflict = Some(SnapperBottomReason::Conflict);
        let c22 = block(3, 1, &[&c12, &c11, &c14], vec![], conflict);
        let c23 = block(3, 2, &[&c13, &c11, &c14], vec![], conflict);
        let c24 = block(3, 3, &[&c14, &c12, &c13], vec![], conflict);
        let c32 = block(4, 1, &[&c22, &c23, &c24], vec![], None);
        let ordered = r1
            .iter()
            .chain([&c11, &c12, &c13, &c14, &c22, &c23, &c24, &c32])
            .cloned()
            .collect::<Vec<_>>();
        let mut tracker = SnapperTracker::new(context(2));
        tracker.on_committed_anchor(c32.reference(), &ordered);
        let evidence = tracker.abort_evidence(&object()).unwrap();
        assert_eq!(evidence.path, SnapperResolutionPath::CommittedAnchor);
        let retracted = SnapperEvidence::Bottom {
            reason: SnapperBottomReason::Conflict,
            retracted: true,
        };
        assert_eq!(
            evidence.validators,
            vec![SnapperEvidence::Ack, retracted, retracted, retracted]
        );
    }
}
