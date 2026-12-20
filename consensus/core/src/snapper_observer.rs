// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Research-only observation of native transactions by shadow Snapper trackers.
//!
//! Disabled unless the node registers a key extractor. The observer owns two
//! trackers that voting, proposals, finalization and execution never read, and
//! its only output is log lines with target `snapper_observation`.
//!
//! - `received` is fed every block this validator adds to its vote tracker, and
//!   reports local decisions.
//! - `committed` is fed committed blocks only, so what it reports is a function
//!   of the commit sequence. It reports the first commit that orders each
//!   transaction and the first commit that contains a transaction certificate.
//!
//! ACKs are implicit in causal history. These validators do not run Snapper, so
//! a certificate reported here is derived from native blocks under that rule.
//! It is not a vote that any validator cast. The committed view also reports
//! what the native transaction votes show about each counted validator. A native
//! reject is not treated as a Snapper Bottom stance and does not change which
//! certificates are derived.
//!
//! Each finalized commit yields one record (see `snapper_record`). After a
//! restart the observer thread first rebuilds its committed view from the
//! stored commits, so it reports the earlier records again. The received view
//! is not rebuilt.
//!
//! Delivery to the observer never blocks. A full queue or a lost thread stops
//! observation with a warning. A panic on the observer thread is not contained:
//! the release profile aborts the process. [`replay_snapper_observation`] runs
//! the committed view outside the validator instead.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use consensus_config::{AuthorityIndex, Committee, ConsensusProtocolConfig, Parameters};
use consensus_types::block::{BlockRef, Round, TransactionIndex};
use prometheus::Registry;
use tracing::{info, warn};

use crate::{
    BlockAPI as _, VerifiedBlock,
    commit::{CommitAPI as _, CommitDigest, CommittedSubDag},
    context::{Clock, Context},
    metrics::initialise_metrics,
    snapper::{SnapperCommitDecision, SnapperObjectKey, SnapperTransactionId},
    snapper_evidence::{EvidenceIndex, Qualification},
    snapper_record::{
        Certificate, CommitRecord, Evidence, Finalizer, Ordered, Position, Record, RejectVote,
        Supporter, Validation, block_id, hex,
    },
    snapper_tracker::SnapperTracker,
    storage::{Store, rocksdb_store::RocksDBStore},
};

/// Messages that may wait for the observer thread.
const QUEUE_CAPACITY: usize = 4096;
/// Registrations are never released, so observation stops at this many.
const MAX_TRACKED_TRANSACTIONS: usize = 100_000;
/// Commits read from the store at a time.
const REPLAY_BATCH_SIZE: u32 = 250;

/// The identity of a commit, as its record states it.
#[derive(Clone, Copy)]
struct CommitId {
    index: u32,
    digest: CommitDigest,
    timestamp_ms: u64,
    leader: BlockRef,
}

/// What the node knows about a native transaction that uses owned objects only.
pub struct SnapperRegistration {
    /// The native transaction digest, printed as is.
    pub label: String,
    /// All owned mutable inputs, gas objects included.
    pub owned_inputs: Vec<SnapperObjectKey>,
    /// The subset of `owned_inputs` that pays gas.
    pub gas_inputs: Vec<SnapperObjectKey>,
    /// True when the transaction also has shared inputs. Such a transaction is ordered through
    /// consensus, so it is decided at its ordering commit and never by a fast decision.
    pub requires_consensus: bool,
}

/// Decodes consensus transaction bytes. Returns `None` for anything that is not
/// an owned-object user transaction.
pub type SnapperRegistrar = Arc<dyn Fn(&[u8]) -> Option<SnapperRegistration> + Send + Sync>;

static REGISTRAR: OnceLock<SnapperRegistrar> = OnceLock::new();

/// Enables observation for consensus instances started after this call.
pub fn register_snapper_observation(registrar: SnapperRegistrar) {
    if REGISTRAR.set(registrar).is_err() {
        warn!("Snapper observation was already registered");
    }
}

/// Called on the observer thread with the label of a transaction that this validator's received
/// view decided to commit. It must not block. It cannot change what the validator votes or orders.
pub type SnapperDecisionSink = Arc<dyn Fn(&str) + Send + Sync>;

static DECISION_SINK: OnceLock<SnapperDecisionSink> = OnceLock::new();

/// Sets the receiver of local commit decisions, for consensus instances started after this call.
pub fn register_snapper_decision_sink(sink: SnapperDecisionSink) {
    if DECISION_SINK.set(sink).is_err() {
        warn!("The Snapper decision sink was already registered");
    }
}

struct Tracked {
    label: String,
    inputs: Vec<SnapperObjectKey>,
    ordered: bool,
    certified_received: bool,
    certified_committed: bool,
    decided_received: bool,
    decided_committed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Received,
    Committed,
}

impl View {
    fn name(self) -> &'static str {
        match self {
            Self::Received => "received",
            Self::Committed => "committed",
        }
    }
}

/// Time that the observer thread spends in each step, so that a run states where the observer's CPU
/// goes. Reported as an `event=cost` line every `COST_INTERVAL`.
#[derive(Default)]
struct Cost {
    blocks: u64,
    commits: u64,
    register: Duration,
    add_block: Duration,
    report_awaiting: Duration,
    report_scan: Duration,
    /// Tracked transactions visited by the decision scan, summed over all reports.
    scanned: u64,
    commit_total: Duration,
}

const COST_INTERVAL: Duration = Duration::from_secs(5);

struct Observation {
    cost: Cost,
    cost_reported: Instant,
    context: Arc<Context>,
    registrar: SnapperRegistrar,
    received: SnapperTracker,
    committed: SnapperTracker,
    transactions: BTreeMap<SnapperTransactionId, Tracked>,
    /// Registered transactions that have no decision yet in the received and committed view.
    undecided_received: BTreeSet<SnapperTransactionId>,
    undecided_committed: BTreeSet<SnapperTransactionId>,
    /// Blocks whose certificates the tracker has not computed yet, per view.
    awaiting_received: BTreeSet<BlockRef>,
    awaiting_committed: BTreeSet<BlockRef>,
    evidence: EvidenceIndex,
    committee_reported: bool,
    last_commit: u32,
    /// False once a commit is skipped or a block is given up on.
    history_complete: bool,
    /// Certificates found while processing the current commit.
    new_certificates: Vec<Certificate>,
    /// Records waiting for the finalizer result of their commit.
    pending: BTreeMap<u32, CommitRecord>,
}

impl Observation {
    fn new(context: Arc<Context>, registrar: SnapperRegistrar) -> Self {
        Self {
            cost: Cost::default(),
            cost_reported: Instant::now(),
            received: SnapperTracker::with_registrar(context.clone(), registrar.clone()),
            committed: SnapperTracker::with_registrar(context.clone(), registrar.clone())
                .collecting_decisions(),
            evidence: EvidenceIndex::new(context.protocol_config.gc_depth()),
            context,
            registrar,
            transactions: BTreeMap::new(),
            undecided_received: BTreeSet::new(),
            undecided_committed: BTreeSet::new(),
            awaiting_received: BTreeSet::new(),
            awaiting_committed: BTreeSet::new(),
            committee_reported: false,
            last_commit: 0,
            history_complete: true,
            new_certificates: Vec::new(),
            pending: BTreeMap::new(),
        }
    }

    fn full(&self) -> bool {
        self.transactions.len() >= MAX_TRACKED_TRANSACTIONS
    }

    fn register(&mut self, block: &VerifiedBlock, lines: &mut Vec<String>) {
        for transaction in block.transactions() {
            let id = SnapperTransactionId::from_transaction_bytes(transaction.data());
            if self.transactions.contains_key(&id) {
                continue;
            }
            let Some(registration) = (self.registrar)(transaction.data()) else {
                continue;
            };
            lines.push(format!(
                "event=register tx={} owned={} gas={} mixed={}",
                registration.label,
                keys(&registration.owned_inputs),
                keys(&registration.gas_inputs),
                registration.requires_consensus,
            ));
            self.undecided_received.insert(id);
            self.undecided_committed.insert(id);
            self.transactions.insert(
                id,
                Tracked {
                    label: registration.label,
                    inputs: registration.owned_inputs,
                    ordered: false,
                    certified_received: false,
                    certified_committed: false,
                    decided_received: false,
                    decided_committed: false,
                },
            );
        }
    }

    /// A block added to the vote tracker at `at_ms`.
    fn block(&mut self, block: &VerifiedBlock, at_ms: u64) -> Vec<String> {
        let mut lines = Vec::new();
        let started = Instant::now();
        self.register(block, &mut lines);
        let registered = Instant::now();
        self.received.add_block(block);
        self.cost.register += registered - started;
        self.cost.add_block += registered.elapsed();
        self.cost.blocks += 1;
        self.awaiting_received.insert(block.reference());
        self.report(View::Received, &format!("at_ms={at_ms}"), &mut lines);
        lines
    }

    /// An `event=cost` line when `COST_INTERVAL` has passed since the last one. Called by the
    /// observer thread only, so that replays stay a function of the stored commits.
    fn cost_line(&mut self) -> Option<String> {
        if self.cost_reported.elapsed() < COST_INTERVAL {
            return None;
        }
        self.cost_reported = Instant::now();
        let cost = &self.cost;
        let micros = |duration: Duration| duration.as_micros();
        Some(format!(
            "event=cost blocks={} commits={} register_us={} add_block_us={} report_awaiting_us={} \
             report_scan_us={} scanned={} commit_us={} tracked={}",
            cost.blocks,
            cost.commits,
            micros(cost.register),
            micros(cost.add_block),
            micros(cost.report_awaiting),
            micros(cost.report_scan),
            cost.scanned,
            micros(cost.commit_total),
            self.transactions.len(),
        ))
    }

    fn commit(&mut self, commit: CommitId, blocks: &[VerifiedBlock]) -> Vec<String> {
        let started = Instant::now();
        let lines = self.commit_lines(commit, blocks);
        self.cost.commit_total += started.elapsed();
        self.cost.commits += 1;
        lines
    }

    fn commit_lines(&mut self, commit: CommitId, blocks: &[VerifiedBlock]) -> Vec<String> {
        let mut lines = Vec::new();
        let CommitId { index, leader, .. } = commit;
        // Seen already, during the rebuild from the store.
        if index <= self.last_commit {
            return lines;
        }
        self.history_complete &= index == self.last_commit + 1;
        self.last_commit = index;
        self.report_committee(&mut lines);
        self.evidence.set_leader_round(index, leader.round);
        let mut ordered = Vec::new();
        let mut unobserved_transactions = 0;
        let mut reject_votes = Vec::new();
        for block in blocks {
            self.register(block, &mut lines);
            for (position, transaction) in block.transactions().iter().enumerate() {
                let id = SnapperTransactionId::from_transaction_bytes(transaction.data());
                let Some(tracked) = self.transactions.get_mut(&id) else {
                    unobserved_transactions += 1;
                    continue;
                };
                ordered.push(Ordered {
                    tx: tracked.label.clone(),
                    block: block_id(&block.reference()),
                    index: position as TransactionIndex,
                    finalizer: Finalizer::NotRecorded,
                    reference: block.reference(),
                });
                if !tracked.ordered {
                    tracked.ordered = true;
                    lines.push(format!(
                        "view=committed event=ordered tx={} commit={index} block={}",
                        tracked.label,
                        block.reference()
                    ));
                }
            }
            for vote in block.transaction_votes() {
                for target in &vote.rejects {
                    reject_votes.push(RejectVote {
                        voter: block.author().value(),
                        voting_block: block_id(&block.reference()),
                        target: Position {
                            block: block_id(&vote.block_ref),
                            index: *target,
                        },
                    });
                }
            }
            self.report_rejects(index, block, &mut lines);
            self.awaiting_committed.insert(block.reference());
        }
        let mut by_round = blocks.iter().collect::<Vec<_>>();
        by_round.sort_by_key(|block| block.round());
        for block in by_round {
            let observed = block
                .transactions()
                .iter()
                .enumerate()
                .filter_map(|(position, transaction)| {
                    let id = SnapperTransactionId::from_transaction_bytes(transaction.data());
                    self.transactions
                        .contains_key(&id)
                        .then_some((id, position as TransactionIndex))
                })
                .collect::<Vec<_>>();
            self.evidence.insert(block, index, &observed);
        }
        self.committed.on_committed_anchor(leader, blocks);
        let decisions = self
            .committed
            .take_commit_decisions()
            .iter()
            .map(SnapperCommitDecision::to_json)
            .collect();
        self.report(View::Committed, &format!("commit={index}"), &mut lines);

        // The linearizer excludes ancestors at or below this round from the next commit.
        let gc_round = leader
            .round
            .saturating_sub(self.context.protocol_config.gc_depth());
        self.committed.update_gc_round(gc_round);
        self.evidence.prune(gc_round);
        let awaiting = self.awaiting_committed.len();
        self.drop_below(View::Committed, gc_round, &mut lines);
        self.history_complete &= awaiting == self.awaiting_committed.len();
        self.pending.insert(
            index,
            CommitRecord {
                commit: index,
                round: leader.round,
                digest: hex(&commit.digest),
                timestamp_ms: commit.timestamp_ms,
                leader: block_id(&leader),
                ordered,
                unobserved_transactions,
                reject_votes,
                finalizer_rejected: None,
                certificates: std::mem::take(&mut self.new_certificates),
                decisions,
                unprocessed_blocks: awaiting,
                history_complete: self.history_complete,
                complete: false,
            },
        );
        lines
    }

    /// Records whose commit has no finalizer result, for the end of a replay.
    fn take_unfinalized(&mut self) -> Vec<CommitRecord> {
        std::mem::take(&mut self.pending).into_values().collect()
    }

    fn report_committee(&mut self, lines: &mut Vec<String>) {
        if self.committee_reported {
            return;
        }
        self.committee_reported = true;
        let stakes = self
            .context
            .committee
            .authorities()
            .map(|(authority, info)| format!("{}:{}", authority.value(), info.stake))
            .collect::<Vec<_>>();
        lines.push(format!(
            "view=committed event=committee stakes={} quorum={}",
            stakes.join(","),
            self.context.committee.quorum_threshold(),
        ));
        lines.push(record_line(&Record::Committee {
            epoch: self.context.committee.epoch(),
            stakes: self
                .context
                .committee
                .authorities()
                .map(|(_, info)| info.stake)
                .collect(),
            quorum: self.context.committee.quorum_threshold(),
            gc_depth: self.context.protocol_config.gc_depth(),
        }));
    }

    /// Every reject entry of a committed block, observed transaction or not.
    fn report_rejects(&self, commit: u32, block: &VerifiedBlock, lines: &mut Vec<String>) {
        for vote in block.transaction_votes() {
            for index in &vote.rejects {
                lines.push(format!(
                    "view=committed event=reject voter={} commit={commit} voting_block={} target={} index={index}",
                    block.author().value(),
                    block.reference(),
                    vote.block_ref,
                ));
            }
        }
    }

    /// What the commit finalizer decided to reject in a commit.
    fn finalized(
        &mut self,
        commit: u32,
        rejected: &BTreeMap<BlockRef, Vec<TransactionIndex>>,
    ) -> Vec<String> {
        // A commit that was already reported during the rebuild.
        let Some(mut record) = self.pending.remove(&commit) else {
            return Vec::new();
        };
        for ordered in &mut record.ordered {
            ordered.finalizer = if rejected
                .get(&ordered.reference)
                .is_some_and(|indices| indices.contains(&ordered.index))
            {
                Finalizer::Rejected
            } else {
                Finalizer::NotRejected
            };
        }
        record.finalizer_rejected = Some(
            rejected
                .iter()
                .flat_map(|(block, indices)| {
                    indices.iter().map(|index| Position {
                        block: block_id(block),
                        index: *index,
                    })
                })
                .collect(),
        );
        record.complete = record.history_complete && record.unprocessed_blocks == 0;
        let count = rejected.values().map(Vec::len).sum::<usize>();
        let mut lines = vec![format!(
            "view=finalized event=finalized commit={commit} rejected={count}"
        )];
        for (block, indices) in rejected {
            for index in indices {
                lines.push(format!(
                    "view=finalized event=rejected commit={commit} target={block} index={index}"
                ));
            }
        }
        lines.push(record_line(&Record::Commit(record)));
        lines
    }

    fn gc(&mut self, gc_round: Round) -> Vec<String> {
        let mut lines = Vec::new();
        self.received.update_gc_round(gc_round);
        self.report(View::Received, "at_ms=0", &mut lines);
        self.drop_below(View::Received, gc_round, &mut lines);
        lines
    }

    /// Stops waiting for blocks that the tracker will never process.
    fn drop_below(&mut self, view: View, gc_round: Round, lines: &mut Vec<String>) {
        let awaiting = match view {
            View::Received => &mut self.awaiting_received,
            View::Committed => &mut self.awaiting_committed,
        };
        let before = awaiting.len();
        awaiting.retain(|block| block.round > gc_round);
        let dropped = before - awaiting.len();
        if dropped > 0 {
            lines.push(format!(
                "view={} event=unprocessed blocks={dropped}",
                view.name()
            ));
        }
    }

    /// Reports certificates of newly processed blocks, then new decisions.
    fn report(&mut self, view: View, at: &str, lines: &mut Vec<String>) {
        let (tracker, awaiting, undecided) = match view {
            View::Received => (
                &self.received,
                &mut self.awaiting_received,
                &mut self.undecided_received,
            ),
            View::Committed => (
                &self.committed,
                &mut self.awaiting_committed,
                &mut self.undecided_committed,
            ),
        };
        let transactions = &mut self.transactions;
        let new_certificates = &mut self.new_certificates;
        let awaiting_started = Instant::now();
        awaiting.retain(|block| {
            let Some(certificates) = tracker.tx_certs_of(block) else {
                return true;
            };
            for id in certificates {
                let Some(tracked) = transactions.get_mut(id) else {
                    continue;
                };
                let seen = match view {
                    View::Received => &mut tracked.certified_received,
                    View::Committed => &mut tracked.certified_committed,
                };
                if !*seen {
                    *seen = true;
                    let mut line = format!(
                        "view={} event=certificate tx={} {at} block={block}",
                        view.name(),
                        tracked.label
                    );
                    // Only the committed view has the commit indices that the
                    // vote rules need.
                    if view == View::Committed {
                        let supporters = tracker.tx_cert_supporters(block, *id);
                        let votes = self.evidence.qualify(block, *id, &supporters);
                        line.push_str(&qualification_fields(&self.context.committee, &votes));
                        new_certificates.push(certificate(
                            &self.context.committee,
                            tracked.label.clone(),
                            block,
                            &votes,
                        ));
                    }
                    lines.push(line);
                }
            }
            false
        });
        let scan_started = Instant::now();
        self.cost.report_awaiting += scan_started - awaiting_started;
        self.cost.scanned += undecided.len() as u64;
        // Only transactions without a decision in this view can get one, and the set keeps the
        // order of `transactions`, so the lines come out in the same order as a scan of all of them.
        undecided.retain(|id| {
            let tracked = transactions
                .get_mut(id)
                .expect("an undecided transaction is registered");
            let decided = match view {
                View::Received => &mut tracked.decided_received,
                View::Committed => &mut tracked.decided_committed,
            };
            let Some(observation) = tracked
                .inputs
                .iter()
                .find_map(|object| tracker.observation(object))
            else {
                return true;
            };
            *decided = true;
            lines.push(format!(
                "view={} event=decision tx={} decision={} path={:?} round={} {at}",
                view.name(),
                tracked.label,
                match observation.decision {
                    crate::snapper::SnapperObjectDecision::Commit(_) => "commit",
                    crate::snapper::SnapperObjectDecision::Release => "release",
                },
                observation.path,
                observation.round,
            ));
            if view == View::Received
                && observation.decision == crate::snapper::SnapperObjectDecision::Commit(*id)
                && let Some(sink) = DECISION_SINK.get()
            {
                sink(&tracked.label);
            }
            false
        });
        self.cost.report_scan += scan_started.elapsed();
    }
}

fn record_line(record: &Record) -> String {
    let json = serde_json::to_string(record).expect("a record has only serializable fields");
    format!("view=record json={json}")
}

fn certificate(
    committee: &Committee,
    tx: String,
    block: &BlockRef,
    votes: &Qualification,
) -> Certificate {
    let mut supporters = [
        (&votes.proposer, Evidence::Proposer),
        (&votes.implicit_accept, Evidence::ImplicitAccept),
        (&votes.reject, Evidence::Reject),
        (&votes.unknown, Evidence::Missing),
    ]
    .into_iter()
    .flat_map(|(authorities, evidence)| {
        authorities.iter().map(move |authority| Supporter {
            validator: authority.value(),
            stake: committee.stake(*authority),
            evidence,
            validation: if evidence == Evidence::Reject {
                Validation::Rejected
            } else {
                Validation::Unknown
            },
        })
    })
    .collect::<Vec<_>>();
    supporters.sort_by_key(|supporter| supporter.validator);
    Certificate {
        tx,
        block: block_id(block),
        basis: "implicit-ack",
        status: votes.status(),
        supporters,
    }
}

fn qualification_fields(committee: &Committee, votes: &Qualification) -> String {
    let list = |authorities: &[AuthorityIndex]| {
        authorities
            .iter()
            .map(|authority| authority.value().to_string())
            .collect::<Vec<_>>()
            .join(",")
    };
    let stake = |authorities: &[AuthorityIndex]| {
        authorities
            .iter()
            .map(|authority| committee.stake(*authority))
            .sum::<u64>()
    };
    let non_rejecting = stake(&votes.proposer) + stake(&votes.implicit_accept);
    format!(
        " basis=implicit-ack status={} proposer={} implicit_accept={} reject={} unknown={} non_rejecting_stake={non_rejecting} quorum_without_rejecters_or_unknown={}",
        votes.status(),
        list(&votes.proposer),
        list(&votes.implicit_accept),
        list(&votes.reject),
        list(&votes.unknown),
        non_rejecting >= committee.quorum_threshold(),
    )
}

fn keys(objects: &[SnapperObjectKey]) -> String {
    objects
        .iter()
        .map(|object| {
            let id = object
                .object_id
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            format!("0x{id}@{}", object.version)
        })
        .collect::<Vec<_>>()
        .join(",")
}

enum Message {
    Block(VerifiedBlock, u64),
    Commit(CommitId, Vec<VerifiedBlock>),
    Finalized(u32, BTreeMap<BlockRef, Vec<TransactionIndex>>),
    Gc(Round),
}

/// The key extractor the node registered, if any.
pub(crate) fn registered_registrar() -> Option<SnapperRegistrar> {
    REGISTRAR.get().cloned()
}

/// Sends copies of blocks to the observer thread. Sending never blocks. Once a
/// message cannot be delivered, observation stops for good, because a tracker
/// with a gap would report wrong results.
pub(crate) struct SnapperObserver {
    context: Arc<Context>,
    sender: mpsc::SyncSender<Message>,
    /// Messages sent and not yet taken by the observer thread.
    pending: Arc<AtomicUsize>,
    stopped: AtomicBool,
}

impl SnapperObserver {
    /// Returns `None` unless the node registered a key extractor. Commits that
    /// `store` already holds are processed on the observer thread first.
    pub(crate) fn start(context: Arc<Context>, store: Arc<dyn Store>) -> Option<Self> {
        let registrar = REGISTRAR.get()?.clone();
        // Read before the thread starts: later commits arrive as messages.
        let rebuild_until = match store.read_last_commit() {
            Ok(last) => last.map_or(0, |commit| commit.index()),
            Err(error) => {
                warn!("Snapper observation is off: cannot read the last commit: {error}");
                return None;
            }
        };
        let (sender, receiver) = mpsc::sync_channel(QUEUE_CAPACITY);
        let mut observation = Observation::new(context.clone(), registrar);
        let pending = Arc::new(AtomicUsize::new(0));
        let thread_pending = pending.clone();
        let spawned = std::thread::Builder::new()
            .name("snapper-observer".to_string())
            .spawn(move || {
                // Numbers every line, so that a line lost by the logger shows.
                let mut sequence = 0u64;
                let mut emit = |lines: Vec<String>| {
                    for line in lines {
                        info!(target: "snapper_observation", "{line} seq={sequence}");
                        sequence += 1;
                    }
                };
                match replay_commits(store.as_ref(), &mut observation, rebuild_until) {
                    Ok(lines) => emit(lines),
                    Err(error) => {
                        warn!("Snapper observation stopped: cannot rebuild: {error}");
                        return;
                    }
                }
                // The deepest the queue was when a message was taken, since the last cost line.
                let mut queue_max = 0usize;
                while let Ok(message) = receiver.recv() {
                    queue_max = queue_max.max(thread_pending.fetch_sub(1, Ordering::Relaxed));
                    let lines = match message {
                        Message::Block(block, at_ms) => observation.block(&block, at_ms),
                        Message::Commit(commit, blocks) => observation.commit(commit, &blocks),
                        Message::Finalized(index, rejected) => {
                            observation.finalized(index, &rejected)
                        }
                        Message::Gc(gc_round) => observation.gc(gc_round),
                    };
                    emit(lines);
                    if let Some(line) = observation.cost_line() {
                        let depth = thread_pending.load(Ordering::Relaxed);
                        // A separate target, so that silencing `snapper_observation` keeps the
                        // timing and queue depth of runs that do not write the per-block lines.
                        info!(
                            target: "snapper_observer_cost",
                            "{line} queue_depth={depth} queue_max={queue_max}"
                        );
                        queue_max = 0;
                    }
                    if observation.full() {
                        warn!("Snapper observation stopped: transaction limit reached");
                        return;
                    }
                }
            });
        if let Err(error) = spawned {
            warn!("Snapper observation is off: cannot start its thread: {error}");
            return None;
        }
        info!("Snapper observation enabled");
        Some(Self {
            context,
            sender,
            pending,
            stopped: AtomicBool::new(false),
        })
    }

    fn send(&self, message: Message) {
        if self.stopped.load(Ordering::Relaxed) {
            return;
        }
        self.pending.fetch_add(1, Ordering::Relaxed);
        let Err(error) = self.sender.try_send(message) else {
            return;
        };
        self.pending.fetch_sub(1, Ordering::Relaxed);
        if !self.stopped.swap(true, Ordering::Relaxed) {
            let reason = match error {
                mpsc::TrySendError::Full(_) => "queue full",
                mpsc::TrySendError::Disconnected(_) => "observer thread gone",
            };
            warn!("Snapper observation stopped: {reason}; later records are missing");
        }
    }

    pub(crate) fn block(&self, block: &VerifiedBlock) {
        let at_ms = self.context.clock.timestamp_utc_ms();
        self.send(Message::Block(block.clone(), at_ms));
    }

    pub(crate) fn commit(&self, commit: &CommittedSubDag) {
        self.send(Message::Commit(
            CommitId {
                index: commit.commit_ref.index,
                digest: commit.commit_ref.digest,
                timestamp_ms: commit.timestamp_ms,
                leader: commit.leader,
            },
            commit.blocks.clone(),
        ));
    }

    pub(crate) fn finalized(&self, commit: &CommittedSubDag) {
        self.send(Message::Finalized(
            commit.commit_ref.index,
            commit.rejected_transactions_by_block.clone(),
        ));
    }

    pub(crate) fn gc(&self, gc_round: Round) {
        self.send(Message::Gc(gc_round));
    }
}

/// Runs the committed view over a stopped validator's consensus database, in
/// the calling process. The store is opened for writing, so pass a copy. The
/// last line states how many commits were read; output without it is not a
/// complete observation.
pub fn replay_snapper_observation(
    db_path: &str,
    committee: Committee,
    protocol_config: ConsensusProtocolConfig,
    registrar: SnapperRegistrar,
) -> Result<Vec<String>, String> {
    // Opening a missing path would create an empty database.
    if !std::path::Path::new(db_path).join("CURRENT").is_file() {
        return Err(format!("no database at {db_path}"));
    }
    let context = Arc::new(Context::new(
        0,
        Some(AuthorityIndex::ZERO),
        committee,
        Parameters::default(),
        protocol_config,
        initialise_metrics(Registry::new()),
        Arc::new(Clock::default()),
    ));
    replay(
        &RocksDBStore::new(db_path),
        Observation::new(context, registrar),
    )
}

fn replay(store: &dyn Store, mut observation: Observation) -> Result<Vec<String>, String> {
    let last = store
        .read_last_commit()
        .map_err(|error| error.to_string())?
        .map_or(0, |commit| commit.index());
    if last == 0 {
        return Err("the database holds no commit".to_string());
    }
    let mut lines = replay_commits(store, &mut observation, last)?;
    // Only the last commits can lack a finalizer result, at shutdown.
    let unfinalized = observation.take_unfinalized();
    let trailing_from = last + 1 - unfinalized.len() as u32;
    if unfinalized
        .first()
        .is_some_and(|record| record.commit != trailing_from)
    {
        return Err("a finalizer result is missing before later ones".to_string());
    }
    let count = unfinalized.len();
    for record in unfinalized {
        lines.push(record_line(&Record::Commit(record)));
    }
    lines.push(format!("view=end commits={last} unfinalized={count}"));
    Ok(lines)
}

/// Processes the stored commits up to `until`. A commit without a stored
/// finalizer result is left pending in `observation`.
fn replay_commits(
    store: &dyn Store,
    observation: &mut Observation,
    until: u32,
) -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    for start in (1..=until).step_by(REPLAY_BATCH_SIZE as usize) {
        let end = start.saturating_add(REPLAY_BATCH_SIZE - 1).min(until);
        let commits = store
            .scan_commits((start..=end).into())
            .map_err(|error| error.to_string())?;
        if commits.len() != (end - start + 1) as usize {
            return Err(format!("commits {start} to {end} have a gap"));
        }
        for commit in commits {
            let blocks = store
                .read_blocks(commit.blocks())
                .map_err(|error| error.to_string())?
                .into_iter()
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| format!("commit {} has a missing block", commit.index()))?;
            let id = CommitId {
                index: commit.index(),
                digest: commit.digest(),
                timestamp_ms: commit.timestamp_ms(),
                leader: commit.leader(),
            };
            lines.extend(observation.commit(id, &blocks));
            if let Some(rejected) = store
                .read_rejected_transactions(commit.reference())
                .map_err(|error| error.to_string())?
            {
                lines.extend(observation.finalized(commit.index(), &rejected));
            }
            if observation.full() {
                return Err("transaction limit reached".to_string());
            }
        }
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        block::{BlockTransactionVotes, TestBlock, Transaction, genesis_blocks},
        commit::{CommitDigest, TrustedCommit},
        snapper::SNAPPER_OBJECT_ID_LENGTH,
        storage::{WriteBatch, mem_store::MemStore},
    };

    const PREFIX: &[u8] = b"native";

    fn registrar() -> SnapperRegistrar {
        registrar_of(false)
    }

    fn registrar_of(requires_consensus: bool) -> SnapperRegistrar {
        Arc::new(move |data| {
            let version = *data.strip_prefix(PREFIX)?.first()?;
            let object = SnapperObjectKey {
                object_id: [7; SNAPPER_OBJECT_ID_LENGTH],
                version: version.into(),
            };
            Some(SnapperRegistration {
                label: format!("tx{version}"),
                owned_inputs: vec![object],
                gas_inputs: vec![],
                requires_consensus,
            })
        })
    }

    fn context() -> Arc<Context> {
        Arc::new(Context::new_for_test(4).0)
    }

    fn native(version: u8) -> Transaction {
        Transaction::new([PREFIX, &[version]].concat())
    }

    /// `rounds` fully connected rounds; validator 0 carries `transaction` in round 1.
    fn dag(context: &Context, rounds: Round, transaction: Transaction) -> Vec<Vec<VerifiedBlock>> {
        let mut previous = genesis_blocks(context);
        (1..=rounds)
            .map(|round| {
                previous = (0..4u32)
                    .map(|author| {
                        let mut ancestors =
                            previous.iter().map(|b| b.reference()).collect::<Vec<_>>();
                        ancestors.rotate_left(author as usize);
                        let transactions = if round == 1 && author == 0 {
                            vec![transaction.clone()]
                        } else {
                            vec![]
                        };
                        VerifiedBlock::new_for_test(
                            TestBlock::new(round, author)
                                .set_ancestors(ancestors)
                                .set_transactions(transactions)
                                .build(),
                        )
                    })
                    .collect();
                previous.clone()
            })
            .collect()
    }

    fn matching<'a>(lines: &'a [String], needle: &str) -> Vec<&'a String> {
        lines.iter().filter(|line| line.contains(needle)).collect()
    }

    fn commit_id(index: u32, blocks: &[VerifiedBlock]) -> CommitId {
        CommitId {
            index,
            digest: CommitDigest::MIN,
            timestamp_ms: 0,
            leader: blocks[0].reference(),
        }
    }

    /// One commit per round, with a finalizer result for the commits in
    /// `finalized`.
    fn store(rounds: &[Vec<VerifiedBlock>], finalized: &[u32]) -> MemStore {
        let store = MemStore::new();
        for (position, blocks) in rounds.iter().enumerate() {
            let index = position as u32 + 1;
            let commit = TrustedCommit::new_for_test(
                index,
                CommitDigest::MIN,
                u64::from(index),
                blocks[0].reference(),
                blocks.iter().map(|block| block.reference()).collect(),
            );
            let result = if finalized.contains(&index) {
                vec![(commit.reference(), BTreeMap::new())]
            } else {
                vec![]
            };
            store
                .write(WriteBatch::new(
                    blocks.clone(),
                    vec![commit],
                    vec![],
                    result,
                ))
                .unwrap();
        }
        store
    }

    fn observation() -> Observation {
        Observation::new(context(), registrar())
    }

    fn records(lines: &[String]) -> Vec<String> {
        matching(lines, "view=record json={\"type\":\"commit\"")
            .into_iter()
            .cloned()
            .collect()
    }

    #[test]
    fn replay_gives_the_same_records_every_time() {
        let rounds = dag(&context(), 4, native(1));
        let store = store(&rounds, &[1, 2, 3, 4]);
        let first = replay(&store, observation()).unwrap();
        let second = replay(&store, observation()).unwrap();
        assert_eq!(first, second);
        let records = records(&first);
        assert_eq!(records.len(), 4);
        assert!(records[0].contains("\"tx\":\"tx1\""));
        assert!(records[0].contains("\"finalizer\":\"not_rejected\""));
        assert!(
            records[2].contains("\"status\":\"supported\""),
            "{records:?}"
        );
        assert!(
            records
                .iter()
                .all(|record| record.contains("\"complete\":true"))
        );
        assert_eq!(first.last().unwrap(), "view=end commits=4 unfinalized=0");
    }

    fn sub_dags(rounds: &[Vec<VerifiedBlock>]) -> Vec<CommittedSubDag> {
        rounds
            .iter()
            .enumerate()
            .map(|(position, blocks)| {
                CommittedSubDag::new(
                    blocks[0].reference(),
                    blocks.clone(),
                    position as u64 + 1,
                    crate::commit::CommitRef::new(position as u32 + 1, CommitDigest::MIN),
                )
            })
            .collect()
    }

    fn delivered(rounds: &[Vec<VerifiedBlock>]) -> Vec<Vec<serde_json::Value>> {
        let mut delivery = crate::snapper_delivery::SnapperDecisionDelivery::with_registrar(
            context(),
            registrar(),
        );
        sub_dags(rounds)
            .iter()
            .map(|commit| {
                delivery
                    .decisions_for(commit)
                    .iter()
                    .map(SnapperCommitDecision::to_json)
                    .collect()
            })
            .collect()
    }

    fn recorded(lines: &[String]) -> Vec<Vec<serde_json::Value>> {
        records(lines)
            .iter()
            .map(|line| {
                let record: serde_json::Value =
                    serde_json::from_str(line.strip_prefix("view=record json=").unwrap()).unwrap();
                record["decisions"].as_array().unwrap().clone()
            })
            .collect()
    }

    #[test]
    fn delivered_decisions_equal_the_recorded_decisions_and_repeat() {
        let rounds = dag(&context(), 8, native(1));
        let from_delivery = delivered(&rounds);
        assert_eq!(from_delivery, delivered(&rounds));
        let lines = replay(&store(&rounds, &(1..=8).collect::<Vec<_>>()), observation()).unwrap();
        assert_eq!(from_delivery, recorded(&lines));
        let all = from_delivery.concat();
        assert_eq!(all.len(), 1, "{from_delivery:?}");
        assert_eq!(all[0]["decision"], "commit");
        assert_eq!(all[0]["tx"], hex_of(&native(1)));
    }

    fn hex_of(transaction: &Transaction) -> String {
        SnapperTransactionId::from_transaction_bytes(transaction.data())
            .0
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    #[tokio::test]
    async fn recovered_commits_carry_the_decisions_of_the_original_run() {
        let mut config = consensus_config::ConsensusProtocolConfig::for_testing();
        config.set_transaction_voting_enabled_for_testing(true);
        let context = Arc::new(Context::new_for_test(4).0.with_protocol_config(config));
        let rounds = dag(&context, 8, native(1));
        let store = Arc::new(store(&rounds, &(1..=8).collect::<Vec<_>>()));

        let mut original = crate::snapper_delivery::SnapperDecisionDelivery::with_registrar(
            context.clone(),
            registrar(),
        );
        let expected = sub_dags(&rounds)
            .iter()
            .map(|commit| {
                original
                    .decisions_for(commit)
                    .iter()
                    .map(SnapperCommitDecision::to_json)
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        assert!(expected.iter().any(|decisions| !decisions.is_empty()));

        let dag_state = Arc::new(parking_lot::RwLock::new(crate::dag_state::DagState::new(
            context.clone(),
            store,
        )));
        let tracker = crate::transaction_vote_tracker::TransactionVoteTracker::new(
            context.clone(),
            Arc::new(crate::block_verifier::NoopBlockVerifier {}),
            dag_state.clone(),
        );
        let (args, mut receiver) = crate::CommitConsumerArgs::new(0, 8);
        let restarted = crate::snapper_delivery::SnapperDecisionDelivery::with_registrar(
            context.clone(),
            registrar(),
        );
        let mut observer = crate::commit_observer::CommitObserver::new_with_snapper_delivery(
            context,
            args,
            dag_state,
            tracker,
            Some(restarted),
        )
        .await;
        let mut resent = Vec::new();
        for index in 1..=8u32 {
            let commit = tokio::time::timeout(std::time::Duration::from_secs(5), receiver.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(commit.commit_ref.index, index);
            resent.push(
                commit
                    .snapper_decisions
                    .iter()
                    .map(SnapperCommitDecision::to_json)
                    .collect::<Vec<_>>(),
            );
        }
        assert_eq!(resent, expected);
        observer.stop().await;
    }

    #[tokio::test]
    async fn the_first_resent_commit_carries_the_decisions_before_the_replay_point() {
        let mut config = consensus_config::ConsensusProtocolConfig::for_testing();
        config.set_transaction_voting_enabled_for_testing(true);
        let context = Arc::new(Context::new_for_test(4).0.with_protocol_config(config));
        let rounds = dag(&context, 8, native(1));
        let store = Arc::new(store(&rounds, &(1..=8).collect::<Vec<_>>()));

        let mut original = crate::snapper_delivery::SnapperDecisionDelivery::with_registrar(
            context.clone(),
            registrar(),
        );
        let expected = sub_dags(&rounds)
            .iter()
            .map(|commit| {
                original
                    .decisions_for(commit)
                    .iter()
                    .map(SnapperCommitDecision::to_json)
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let replay_after = 5usize;
        assert!(expected[..replay_after].iter().any(|d| !d.is_empty()));

        let dag_state = Arc::new(parking_lot::RwLock::new(crate::dag_state::DagState::new(
            context.clone(),
            store,
        )));
        let tracker = crate::transaction_vote_tracker::TransactionVoteTracker::new(
            context.clone(),
            Arc::new(crate::block_verifier::NoopBlockVerifier {}),
            dag_state.clone(),
        );
        let (args, mut receiver) = crate::CommitConsumerArgs::new(replay_after as u32, 8);
        let restarted = crate::snapper_delivery::SnapperDecisionDelivery::with_registrar(
            context.clone(),
            registrar(),
        );
        let mut observer = crate::commit_observer::CommitObserver::new_with_snapper_delivery(
            context,
            args,
            dag_state,
            tracker,
            Some(restarted),
        )
        .await;
        let mut resent = Vec::new();
        let mut catch_up = Vec::new();
        for index in replay_after as u32 + 1..=8 {
            let commit = tokio::time::timeout(std::time::Duration::from_secs(5), receiver.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(commit.commit_ref.index, index);
            resent.push(
                commit
                    .snapper_decisions
                    .iter()
                    .map(SnapperCommitDecision::to_json)
                    .collect::<Vec<_>>(),
            );
            catch_up.push(
                commit
                    .snapper_catch_up
                    .iter()
                    .map(SnapperCommitDecision::to_json)
                    .collect::<Vec<_>>(),
            );
        }
        assert_eq!(resent, expected[replay_after..]);
        assert_eq!(catch_up[0], expected[..replay_after].concat());
        assert!(catch_up[1..].iter().all(|decisions| decisions.is_empty()));
        observer.stop().await;
    }

    #[test]
    fn delivery_ignores_replayed_commits_and_stops_at_a_gap() {
        let rounds = dag(&context(), 6, native(1));
        let commits = sub_dags(&rounds);
        let mut delivery = crate::snapper_delivery::SnapperDecisionDelivery::with_registrar(
            context(),
            registrar(),
        );
        let expected = delivered(&rounds).concat();
        assert!(!expected.is_empty());

        let mut seen = Vec::new();
        for commit in &commits {
            seen.extend(delivery.decisions_for(commit));
            assert!(delivery.decisions_for(commit).is_empty());
        }
        let seen = seen
            .iter()
            .map(SnapperCommitDecision::to_json)
            .collect::<Vec<_>>();
        assert_eq!(seen, expected);

        let mut skipped = crate::snapper_delivery::SnapperDecisionDelivery::with_registrar(
            context(),
            registrar(),
        );
        for commit in &commits[1..] {
            assert!(skipped.decisions_for(commit).is_empty());
        }
    }

    #[test]
    fn a_rebuilt_observer_continues_with_identical_records() {
        let rounds = dag(&context(), 4, native(1));
        let store = store(&rounds, &[1, 2, 3, 4]);
        let whole = records(&replay(&store, observation()).unwrap());

        let mut restarted = observation();
        let mut lines = replay_commits(&store, &mut restarted, 2).unwrap();
        // A commit the rebuild already covered is ignored.
        assert!(
            restarted
                .commit(commit_id(2, &rounds[1]), &rounds[1])
                .is_empty()
        );
        assert!(restarted.finalized(2, &BTreeMap::new()).is_empty());
        for commit in store.scan_commits((3..=4).into()).unwrap() {
            let blocks = &rounds[commit.index() as usize - 1];
            let id = CommitId {
                index: commit.index(),
                digest: commit.digest(),
                timestamp_ms: commit.timestamp_ms(),
                leader: commit.leader(),
            };
            lines.extend(restarted.commit(id, blocks));
            lines.extend(restarted.finalized(commit.index(), &BTreeMap::new()));
        }
        assert_eq!(records(&lines), whole);
    }

    #[test]
    fn a_missing_finalizer_result_is_reported_or_refused() {
        let rounds = dag(&context(), 3, native(1));
        let lines = replay(&store(&rounds, &[1, 2]), observation()).unwrap();
        let last = records(&lines).pop().unwrap();
        assert!(last.contains("\"finalizer_rejected\":null"), "{last}");
        assert!(last.contains("\"complete\":false"));
        assert_eq!(lines.last().unwrap(), "view=end commits=3 unfinalized=1");

        assert!(replay(&store(&rounds, &[1, 3]), observation()).is_err());
        assert!(replay(&MemStore::new(), observation()).is_err());
    }

    #[test]
    fn a_skipped_commit_makes_later_records_incomplete() {
        let rounds = dag(&context(), 3, native(1));
        let mut observation = observation();
        let mut lines = Vec::new();
        for index in [1u32, 3] {
            let blocks = &rounds[index as usize - 1];
            lines.extend(observation.commit(commit_id(index, blocks), blocks));
            lines.extend(observation.finalized(index, &BTreeMap::new()));
        }
        let records = records(&lines);
        assert!(records[0].contains("\"complete\":true"));
        assert!(records[1].contains("\"history_complete\":false"));
        assert!(records[1].contains("\"complete\":false"));
    }

    #[test]
    fn a_record_states_reject_votes_and_the_finalizer_result() {
        let rounds = dag_with_rejects(&context(), 4, &[1, 2, 3]);
        let target = rounds[0][0].reference();
        let mut observation = observation();
        let mut lines = Vec::new();
        for (position, blocks) in rounds.iter().enumerate() {
            let index = position as u32 + 1;
            lines.extend(observation.commit(commit_id(index, blocks), blocks));
            let rejected = if index == 1 {
                BTreeMap::from([(target, vec![0])])
            } else {
                BTreeMap::new()
            };
            lines.extend(observation.finalized(index, &rejected));
        }
        let records = records(&lines);
        assert!(
            records[0].contains("\"finalizer\":\"rejected\""),
            "{records:?}"
        );
        assert!(
            records[0].contains(&format!(
                "\"finalizer_rejected\":[{{\"block\":\"{}\",\"index\":0}}]",
                block_id(&target)
            )),
            "{records:?}"
        );
        for voter in 1..4 {
            assert!(
                records[1].contains(&format!("\"voter\":{voter},")),
                "{records:?}"
            );
        }
        // The rejected transaction is not reported as approved by anyone.
        assert!(!records.iter().any(|record| record.contains("approved")));
    }

    #[test]
    fn replay_refuses_a_path_without_a_database() {
        let path = std::env::temp_dir().join("snapper-replay-no-database");
        let result = replay_snapper_observation(
            path.to_str().unwrap(),
            context().committee.clone(),
            context().protocol_config.clone(),
            registrar(),
        );
        assert!(result.is_err());
        assert!(!path.exists());
    }

    #[test]
    fn committed_view_reports_ordering_and_certificate_commits() {
        let context = context();
        let rounds = dag(&context, 4, native(1));
        let mut observation = Observation::new(context, registrar());
        let mut lines = Vec::new();
        // One commit per round.
        for (index, blocks) in rounds.iter().enumerate() {
            lines.extend(observation.commit(commit_id(index as u32 + 1, blocks), blocks));
        }
        assert_eq!(matching(&lines, "event=register tx=tx1").len(), 1);
        let ordered = matching(&lines, "view=committed event=ordered tx=tx1 commit=1 ");
        assert_eq!(ordered.len(), 1);
        // Round 2 ACKs; a round 3 block is the first to see a quorum of ACKs.
        let certificate = matching(&lines, "view=committed event=certificate tx=tx1 commit=3 ");
        assert_eq!(certificate.len(), 1, "{lines:?}");
        assert_eq!(matching(&lines, "event=certificate").len(), 1);
        assert_eq!(
            matching(&lines, "event=decision tx=tx1 decision=commit").len(),
            1
        );
    }

    #[test]
    fn received_view_reports_a_local_decision() {
        let context = context();
        let rounds = dag(&context, 4, native(1));
        let mut observation = Observation::new(context, registrar());
        let mut lines = Vec::new();
        for block in rounds.iter().flatten() {
            lines.extend(observation.block(block, 5));
        }
        assert_eq!(
            matching(&lines, "view=received event=certificate tx=tx1").len(),
            1
        );
        assert_eq!(
            matching(
                &lines,
                "view=received event=decision tx=tx1 decision=commit path=Fast"
            )
            .len(),
            1
        );
        assert!(matching(&lines, "view=committed").is_empty());
    }

    #[test]
    fn received_view_takes_no_fast_decision_for_a_transaction_that_needs_consensus() {
        let context = context();
        let rounds = dag(&context, 4, native(1));
        let mut observation = Observation::new(context, registrar_of(true));
        let mut lines = Vec::new();
        for block in rounds.iter().flatten() {
            lines.extend(observation.block(block, 5));
        }
        assert_eq!(matching(&lines, "event=register tx=tx1").len(), 1);
        assert!(matching(&lines, "event=register tx=tx1")[0].ends_with("mixed=true"));
        assert_eq!(
            matching(&lines, "view=received event=certificate tx=tx1").len(),
            1
        );
        assert!(matching(&lines, "view=received event=decision").is_empty());
    }

    #[test]
    fn committed_view_decides_a_transaction_that_needs_consensus_at_its_anchor() {
        let context = context();
        let rounds = dag(&context, 4, native(1));
        let mut observation = Observation::new(context, registrar_of(true));
        let mut lines = Vec::new();
        for (index, blocks) in rounds.iter().enumerate() {
            lines.extend(observation.commit(commit_id(index as u32 + 1, blocks), blocks));
        }
        assert_eq!(matching(&lines, "event=certificate").len(), 1);
        let decisions = matching(&lines, "event=decision tx=tx1 decision=commit");
        assert_eq!(decisions.len(), 1, "{lines:?}");
        assert!(
            decisions[0].contains("path=CommittedAnchor"),
            "{decisions:?}"
        );
    }

    /// Like `dag`, but the blocks of `rejecting` reject the transaction.
    fn dag_with_rejects(
        context: &Context,
        rounds: Round,
        rejecting: &[u32],
    ) -> Vec<Vec<VerifiedBlock>> {
        let mut previous = genesis_blocks(context);
        let mut target = None;
        (1..=rounds)
            .map(|round| {
                previous = (0..4u32)
                    .map(|author| {
                        let mut ancestors =
                            previous.iter().map(|b| b.reference()).collect::<Vec<_>>();
                        ancestors.rotate_left(author as usize);
                        let mut block = TestBlock::new(round, author).set_ancestors(ancestors);
                        if round == 1 && author == 0 {
                            block = block.set_transactions(vec![native(1)]);
                        }
                        if let Some(target) = target
                            && round == 2
                            && rejecting.contains(&author)
                        {
                            block = block.set_transaction_votes(vec![BlockTransactionVotes {
                                block_ref: target,
                                rejects: vec![0],
                            }]);
                        }
                        VerifiedBlock::new_for_test(block.build())
                    })
                    .collect();
                if round == 1 {
                    target = Some(previous[0].reference());
                }
                previous.clone()
            })
            .collect()
    }

    fn certificate_line(rounds: &[Vec<VerifiedBlock>]) -> (String, Vec<String>) {
        let mut observation = Observation::new(context(), registrar());
        let mut lines = Vec::new();
        for (index, blocks) in rounds.iter().enumerate() {
            lines.extend(observation.commit(commit_id(index as u32 + 1, blocks), blocks));
        }
        let certificate = matching(&lines, "event=certificate")[0].clone();
        (certificate, lines)
    }

    #[test]
    fn certificate_without_rejects_is_supported() {
        let (certificate, lines) = certificate_line(&dag(&context(), 4, native(1)));
        assert!(
            certificate
                .contains("status=supported proposer=0 implicit_accept=1,2,3 reject= unknown= "),
            "{certificate}"
        );
        assert!(matching(&lines, "event=reject").is_empty());
    }

    #[test]
    fn certificate_counting_a_rejecting_validator_is_flagged() {
        let (certificate, lines) = certificate_line(&dag_with_rejects(&context(), 4, &[2]));
        assert!(
            certificate.contains(
                "status=rejecting-supporter proposer=0 implicit_accept=1,3 reject=2 unknown= "
            ),
            "{certificate}"
        );
        assert!(certificate.contains("quorum_without_rejecters_or_unknown=true"));
        assert_eq!(matching(&lines, "event=reject voter=2 ").len(), 1);
    }

    #[test]
    fn evidence_with_a_missing_history_is_unknown() {
        let context = context();
        let rounds = dag(&context, 3, native(1));
        let transaction = SnapperTransactionId::from_transaction_bytes(native(1).data());
        let mut evidence = EvidenceIndex::new(context.protocol_config.gc_depth());
        let supporters = [AuthorityIndex::new_for_test(1)];
        // Round 1 is never inserted, so the votes on it cannot be established.
        for block in rounds[1..].iter().flatten() {
            evidence.insert(block, 1, &[]);
        }
        let votes = evidence.qualify(&rounds[2][0].reference(), transaction, &supporters);
        assert_eq!(votes.status(), "incomplete");
        assert_eq!(votes.unknown, supporters);
        assert!(votes.implicit_accept.is_empty());
    }

    #[test]
    fn a_full_queue_stops_observation_without_blocking() {
        let (sender, receiver) = mpsc::sync_channel(1);
        let observer = SnapperObserver {
            context: context(),
            sender,
            pending: Arc::new(AtomicUsize::new(0)),
            stopped: AtomicBool::new(false),
        };
        observer.gc(1);
        assert!(!observer.stopped.load(Ordering::Relaxed));
        observer.gc(2);
        assert!(observer.stopped.load(Ordering::Relaxed));
        // The message that was refused is not counted as pending.
        assert_eq!(observer.pending.load(Ordering::Relaxed), 1);
        // Nothing more is queued once observation has stopped.
        assert!(receiver.try_recv().is_ok());
        observer.gc(3);
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn a_lost_thread_stops_observation() {
        let (sender, receiver) = mpsc::sync_channel(1);
        let observer = SnapperObserver {
            context: context(),
            sender,
            pending: Arc::new(AtomicUsize::new(0)),
            stopped: AtomicBool::new(false),
        };
        drop(receiver);
        observer.gc(1);
        assert!(observer.stopped.load(Ordering::Relaxed));
    }

    #[test]
    fn tracker_without_registrar_ignores_native_payloads() {
        let context = context();
        let rounds = dag(&context, 4, native(1));
        let mut tracker = SnapperTracker::new(context);
        for block in rounds.iter().flatten() {
            tracker.add_block(block);
        }
        for block in rounds.iter().flatten() {
            assert!(tracker.tx_certs_of(&block.reference()).unwrap().is_empty());
        }
    }
}
