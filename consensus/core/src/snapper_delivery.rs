// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Research-only delivery of Snapper decisions with each committed sub-dag.
//!
//! The delivery tracker is fed committed blocks only, in commit order, with the
//! same calls as the committed view of the observer in `snapper_observer`. Its
//! output for a commit is therefore a function of the commit sequence. It is the
//! same on every validator and after a restart. It is attached to the sub-dag as
//! data. Nothing in consensus reads it, and the consumer in `sui-core` only logs
//! it. It exists only when the node registered a key extractor for observation.

use std::sync::Arc;

use tracing::warn;

use crate::{
    commit::CommittedSubDag,
    context::Context,
    snapper::SnapperCommitDecision,
    snapper_observer::{SnapperRegistrar, registered_registrar},
    snapper_tracker::SnapperTracker,
};

pub(crate) struct SnapperDecisionDelivery {
    context: Arc<Context>,
    tracker: SnapperTracker,
    last_commit: u32,
    /// Set when a commit was skipped. A tracker with a gap would report wrong
    /// decisions, so delivery stops for good.
    stopped: bool,
}

impl SnapperDecisionDelivery {
    /// Returns `None` unless the node registered a key extractor.
    pub(crate) fn new(context: Arc<Context>) -> Option<Self> {
        Some(Self::with_registrar(context, registered_registrar()?))
    }

    pub(crate) fn with_registrar(context: Arc<Context>, registrar: SnapperRegistrar) -> Self {
        Self {
            tracker: SnapperTracker::with_registrar(context.clone(), registrar)
                .collecting_decisions(),
            context,
            last_commit: 0,
            stopped: false,
        }
    }

    /// The decisions reached by processing `commit`. Commits must arrive in
    /// index order. A commit that was already processed returns nothing.
    pub(crate) fn decisions_for(&mut self, commit: &CommittedSubDag) -> Vec<SnapperCommitDecision> {
        let index = commit.commit_ref.index;
        if self.stopped || index <= self.last_commit {
            return Vec::new();
        }
        if index != self.last_commit + 1 {
            warn!(
                "Snapper decision delivery stopped: commit {index} follows {}",
                self.last_commit
            );
            self.stopped = true;
            return Vec::new();
        }
        self.last_commit = index;
        self.tracker
            .on_committed_anchor(commit.leader, &commit.blocks);
        let decisions = self.tracker.take_commit_decisions();
        let gc_round = commit
            .leader
            .round
            .saturating_sub(self.context.protocol_config.gc_depth());
        self.tracker.update_gc_round(gc_round);
        decisions
    }
}
