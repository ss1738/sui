// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Submits conflict-free owned-object transfers to a running network through the validator
//! gRPC API (the calls the transaction driver makes) and records each stage per transaction.
//! Client times are microseconds on this process's monotonic clock; `unix_us` anchors them.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, anyhow, bail, ensure};
use async_trait::async_trait;
use clap::Parser;
use futures::future::join_all;
use move_core_types::ident_str;
use mysten_common::ZipDebugEqIteratorExt as _;
use prometheus::Registry;
use rand::{Rng, SeedableRng, rngs::StdRng, seq::SliceRandom};
use serde_json::{Value, json};
use sui_config::genesis::Genesis;
use sui_core::authority_aggregator::AuthorityAggregatorBuilder;
use sui_core::authority_client::{AuthorityAPI, NetworkAuthorityClient};
use sui_core::transaction_driver::{
    AuthorityAggregatorUpdatable, ReconfigObserver, SubmitTransactionOptions, TransactionDriver,
    TransactionDriverMetrics,
};
use sui_core::validator_client_monitor::ValidatorClientMetrics;
use sui_keys::keystore::{AccountKeystore, FileBasedKeystore};
use sui_test_transaction_builder::TestTransactionBuilder;
use sui_types::base_types::{
    AuthorityName, FullObjectRef, ObjectID, ObjectRef, SequenceNumber, SuiAddress,
};
use sui_types::committee::{Committee, CommitteeTrait as _};
use sui_types::digests::TransactionDigest;
use sui_types::effects::TransactionEffectsAPI;
use sui_types::message_envelope::Message as _;
use sui_types::messages_checkpoint::{CheckpointRequestV2, CheckpointSummaryResponse};
use sui_types::messages_grpc::{
    LayoutGenerationOption, ObjectInfoRequest, SubmitTxRequest, SubmitTxResult,
    TransactionInfoRequest, WaitForEffectsRequest, WaitForEffectsResponse,
};
use sui_types::object::Owner;
use sui_types::programmable_transaction_builder::ProgrammableTransactionBuilder;
use sui_types::transaction::{
    ObjectArg, SharedObjectMutability, Transaction, TransactionData, TransactionDataAPI as _,
    TransactionKind,
};

const BUDGET: u64 = 10_000_000;
/// A `pay_sui` command takes a limited number of arguments.
const SETUP_BATCH: usize = 200;

#[derive(Parser)]
struct Args {
    #[clap(long)]
    genesis: PathBuf,
    #[clap(long)]
    keystore: PathBuf,
    #[clap(long)]
    out: PathBuf,
    #[clap(long, default_value_t = 100)]
    transfers: usize,
    #[clap(long)]
    seed: u64,
    /// Mean gap between submissions.
    #[clap(long, default_value_t = 50)]
    gap_ms: u64,
    #[clap(long, default_value_t = 30)]
    drain_secs: u64,
    /// Send the transfers through the transaction driver in place of direct validator calls.
    #[clap(long)]
    driver: bool,
    /// Which genesis coin of a keystore address funds the run. A second run on
    /// the same network needs one that the first did not spend.
    #[clap(long, default_value_t = 0)]
    coin: usize,
    /// Submission offsets in microseconds, one JSON line per transfer with `i` and `t_us`.
    /// It replaces the random gaps and sets the number of transfers.
    #[clap(long)]
    schedule: Option<PathBuf>,
    /// Skips the per-transaction object reads after the drain. They take two requests per
    /// transaction and are only needed to check object versions in small runs.
    #[clap(long)]
    no_object_views: bool,
    /// Number of shared counters for a schedule written by `c2_schedule.py`. With it, a row of
    /// class `shared` increments counter `object` and a row of class `owned` is an owned
    /// transfer. A row of class `mixed` is one transaction that moves its own coin and
    /// increments counter `object`, so it has owned and shared inputs. Without the option, every
    /// row must be an owned transfer.
    #[clap(long)]
    shared_objects: Option<usize>,
}

/// Reads a schedule written by `c1_schedule.py`.
fn read_schedule(path: &PathBuf) -> anyhow::Result<Vec<u64>> {
    let mut offsets: Vec<u64> = vec![];
    for (line_number, line) in std::fs::read_to_string(path)?.lines().enumerate() {
        let row: Value = serde_json::from_str(line)?;
        ensure!(
            row["i"].as_u64() == Some(line_number as u64),
            "schedule line {line_number}: index out of order"
        );
        let offset = row["t_us"]
            .as_u64()
            .ok_or_else(|| anyhow!("schedule line {line_number}: no t_us"))?;
        ensure!(
            offsets.last().is_none_or(|last| offset > *last),
            "schedule line {line_number}: offsets must increase"
        );
        offsets.push(offset);
    }
    ensure!(!offsets.is_empty(), "the schedule is empty");
    Ok(offsets)
}

/// The shared counter that each schedule row increments, or `None` for an owned transfer. A row
/// without a `class` is an owned transfer, which is how a C1 schedule reads.
fn read_classes(
    path: &PathBuf,
    shared_objects: Option<usize>,
) -> anyhow::Result<(Vec<Option<usize>>, Vec<bool>)> {
    let mut classes = vec![];
    let mut mixed = vec![];
    for (line_number, line) in std::fs::read_to_string(path)?.lines().enumerate() {
        let row: Value = serde_json::from_str(line)?;
        let class = match row.get("class") {
            None => "owned",
            Some(value) => value
                .as_str()
                .ok_or_else(|| anyhow!("schedule line {line_number}: class is not a string"))?,
        };
        match class {
            "owned" => {
                classes.push(None);
                mixed.push(false);
            }
            "shared" | "mixed" => {
                let limit = shared_objects.ok_or_else(|| {
                    anyhow!("schedule line {line_number}: shared row without --shared-objects")
                })?;
                let object = row["object"]
                    .as_u64()
                    .ok_or_else(|| anyhow!("schedule line {line_number}: shared row has no object"))?
                    as usize;
                ensure!(
                    object < limit,
                    "schedule line {line_number}: object {object} is not below {limit}"
                );
                classes.push(Some(object));
                mixed.push(class == "mixed");
            }
            other => bail!("schedule line {line_number}: unknown class {other}"),
        }
    }
    Ok((classes, mixed))
}

/// The committee does not change during a run.
struct FixedCommittee;

#[async_trait]
impl ReconfigObserver<NetworkAuthorityClient> for FixedCommittee {
    async fn run(&mut self, _: Arc<dyn AuthorityAggregatorUpdatable<NetworkAuthorityClient>>) {}

    fn clone_boxed(&self) -> Box<dyn ReconfigObserver<NetworkAuthorityClient> + Send + Sync> {
        Box::new(FixedCommittee)
    }
}

fn transaction_driver(genesis: &Genesis) -> Arc<TransactionDriver<NetworkAuthorityClient>> {
    let registry = Registry::new();
    let (aggregator, _) = AuthorityAggregatorBuilder::from_genesis(genesis).build_network_clients();
    TransactionDriver::new(
        Arc::new(aggregator),
        Arc::new(FixedCommittee),
        Arc::new(TransactionDriverMetrics::new(&registry)),
        None,
        Arc::new(ValidatorClientMetrics::new(&registry)),
    )
}

struct Net {
    clients: Vec<(AuthorityName, NetworkAuthorityClient)>,
    committee: Committee,
    start: Instant,
}

impl Net {
    fn now(&self) -> u64 {
        self.start.elapsed().as_micros() as u64
    }

    /// Client-visible completion through the transaction driver, which chooses
    /// the validator, retries and collects the quorum itself.
    async fn drive_with_driver(
        &self,
        driver: &TransactionDriver<NetworkAuthorityClient>,
        tx: Transaction,
    ) -> Value {
        let digest = *tx.digest();
        let t_submit = self.now();
        let reply = driver
            .drive_transaction(
                SubmitTxRequest::new_transaction(tx),
                SubmitTransactionOptions::default(),
                Some(Duration::from_secs(60)),
            )
            .await;
        let t_done = self.now();
        let mut record =
            json!({"digest": digest.to_string(), "path": "driver", "t_submit_us": t_submit});
        match reply {
            Ok(response) => {
                let effects = response.effects.effects;
                record["t_quorum_us"] = json!(t_done);
                record["status_ok"] = json!(effects.status().is_ok());
                record["quorum_effects_digest"] = json!(effects.digest().to_string());
            }
            Err(error) => {
                record["error"] = json!(error.to_string());
                record["t_end_us"] = json!(t_done);
            }
        }
        record
    }

    /// Submits to one validator, then asks every validator for the effects.
    async fn drive(
        &self,
        tx: Transaction,
        at: usize,
    ) -> (Value, Option<sui_types::effects::TransactionEffects>) {
        let digest = *tx.digest();
        let t_submit = self.now();
        let reply = self.clients[at]
            .1
            .submit_transaction(SubmitTxRequest::new_transaction(tx), None)
            .await;
        let t_ack = self.now();
        let mut record = json!({"digest": digest.to_string(), "submitted_to": at, "t_submit_us": t_submit, "t_ack_us": t_ack});
        let position = match reply.map(|r| r.results.into_iter().next()) {
            Ok(Some(SubmitTxResult::Submitted { consensus_position })) => {
                record["ack"] = json!("submitted");
                record["consensus_position"] = json!(format!("{consensus_position:?}"));
                Some(consensus_position)
            }
            Ok(Some(SubmitTxResult::Executed { .. })) => {
                record["ack"] = json!("already_executed");
                None
            }
            Ok(Some(SubmitTxResult::Rejected { error })) => {
                record["ack"] = json!("rejected");
                record["error"] = json!(error.to_string());
                return (record, None);
            }
            Ok(None) => {
                record["error"] = json!("empty submit response");
                return (record, None);
            }
            Err(error) => {
                record["ack"] = json!("error");
                record["error"] = json!(error.to_string());
                return (record, None);
            }
        };

        let waits = self
            .clients
            .iter()
            .enumerate()
            .map(|(v, (_, client))| async move {
                let request = WaitForEffectsRequest {
                    transaction_digest: Some(digest),
                    consensus_position: position,
                    include_details: true,
                    ping_type: None,
                };
                let reply = tokio::time::timeout(
                    Duration::from_secs(60),
                    client.wait_for_effects(request, None),
                )
                .await;
                (v, self.now(), reply)
            });
        let mut replies = join_all(waits).await;
        replies.sort_by_key(|(_, t, _)| *t);

        let mut stake: HashMap<String, u64> = HashMap::new();
        let mut effects = None;
        let mut per_validator = vec![];
        for (v, t, reply) in replies {
            let entry = match reply {
                Ok(Ok(WaitForEffectsResponse::Executed {
                    effects_digest,
                    details,
                })) => {
                    let total = stake.entry(effects_digest.to_string()).or_default();
                    *total += self.committee.weight(&self.clients[v].0);
                    if *total >= self.committee.quorum_threshold()
                        && record.get("t_quorum_us").is_none()
                    {
                        record["t_quorum_us"] = json!(t);
                        record["quorum_effects_digest"] = json!(effects_digest.to_string());
                    }
                    if effects.is_none() {
                        effects = details.map(|d| d.effects);
                    }
                    json!({"validator": v, "t_us": t, "executed": effects_digest.to_string()})
                }
                Ok(Ok(other)) => {
                    let kind = match other {
                        WaitForEffectsResponse::Rejected { .. } => "rejected",
                        WaitForEffectsResponse::Expired { .. } => "expired",
                        _ => "other",
                    };
                    json!({"validator": v, "t_us": t, "status": kind})
                }
                Ok(Err(error)) => json!({"validator": v, "t_us": t, "error": error.to_string()}),
                Err(_) => json!({"validator": v, "t_us": t, "error": "timeout"}),
            };
            per_validator.push(entry);
        }
        record["validators"] = json!(per_validator);
        if let Some(effects) = &effects {
            record["status_ok"] = json!(effects.status().is_ok());
        }
        (record, effects)
    }

    /// The object as each validator holds it: (version, digest, owner, contents digest).
    async fn object_views(&self, id: ObjectID) -> Value {
        let views = join_all(self.clients.iter().map(|(_, client)| async move {
            let request =
                ObjectInfoRequest::latest_object_info_request(id, LayoutGenerationOption::None);
            match client.handle_object_info_request(request).await {
                Ok(r) => {
                    let o = r.object;
                    let reference = o.compute_object_reference();
                    json!({
                        "version": reference.1.value(),
                        "digest": reference.2.to_string(),
                        "owner": format!("{:?}", o.owner),
                        "balance": o.data.try_as_move().map(|m| m.get_coin_value_unsafe()),
                    })
                }
                Err(error) => json!({"error": error.to_string()}),
            }
        }))
        .await;
        json!(views)
    }
}

/// Polls one validator for certified checkpoints and records when the client first saw each.
async fn watch_checkpoints(net: Arc<Net>, stop: Arc<AtomicBool>) -> Vec<Value> {
    let mut seen = vec![];
    let mut next = 0u64;
    loop {
        let request = CheckpointRequestV2 {
            sequence_number: Some(next),
            request_content: true,
            certified: true,
        };
        let response = net.clients[0].1.handle_checkpoint_v2(request).await;
        if let Ok(response) = response
            && let Some(CheckpointSummaryResponse::Certified(summary)) = response.checkpoint
            && let Some(contents) = response.contents
        {
            let txs: Vec<Value> = contents
                .iter()
                .map(|d| json!([d.transaction.to_string(), d.effects.to_string()]))
                .collect();
            seen.push(json!({"sequence": next, "t_observed_us": net.now(), "commit_timestamp_ms": summary.timestamp_ms,
                             "content_digest": summary.content_digest.to_string(), "transactions": txs}));
            next += 1;
            continue;
        }
        if stop.load(Ordering::Relaxed) {
            return seen;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Adds to each checkpoint the consensus commits whose prologue transaction it
/// contains, which identifies them by round and commit digest. Runs after the
/// workload so that the lookups do not load the validator during it.
async fn add_commit_prologues(net: &Net, checkpoints: &mut [Value]) -> anyhow::Result<()> {
    for checkpoint in checkpoints {
        let mut prologues = vec![];
        for entry in checkpoint["transactions"]
            .as_array()
            .context("checkpoint transactions")?
        {
            let digest: TransactionDigest =
                entry[0].as_str().context("transaction digest")?.parse()?;
            let info = net.clients[0]
                .1
                .handle_transaction_info_request(TransactionInfoRequest {
                    transaction_digest: digest,
                })
                .await?;
            if let TransactionKind::ConsensusCommitPrologueV4(prologue) =
                info.transaction.transaction_data().kind()
            {
                prologues.push(json!({
                    "transaction": digest.to_string(),
                    "round": prologue.round,
                    "commit_digest": prologue.consensus_commit_digest.to_string(),
                    "commit_timestamp_ms": prologue.commit_timestamp_ms,
                }));
            }
        }
        checkpoint["prologues"] = json!(prologues);
    }
    Ok(())
}

fn write_lines(path: PathBuf, rows: &[Value]) -> anyhow::Result<()> {
    let mut file = std::fs::File::create(path)?;
    for row in rows {
        writeln!(file, "{row}")?;
    }
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    std::fs::create_dir_all(&args.out)?;
    let genesis = Genesis::load(&args.genesis).context("genesis")?;
    let (_, clients) = AuthorityAggregatorBuilder::from_genesis(&genesis).build_network_clients();
    let committee = genesis.committee();
    let net = Arc::new(Net {
        clients: clients.into_iter().collect(),
        committee: committee.clone(),
        start: Instant::now(),
    });
    let unix_us = SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros() as u64;
    let n = net.clients.len();
    let rgp = genesis.reference_gas_price();
    let mut rng = StdRng::seed_from_u64(args.seed);

    let keystore = FileBasedKeystore::load_or_create(&args.keystore)?;
    let gas_object = genesis
        .objects()
        .iter()
        .filter(|o| o.is_gas_coin())
        .filter(|o| {
            o.owner
                .get_address_owner_address()
                .is_ok_and(|a| keystore.export(&a).is_ok())
        })
        .nth(args.coin)
        .ok_or_else(|| anyhow!("no genesis coin for a keystore address"))?;
    let sender = gas_object.owner.get_address_owner_address()?;
    let key = keystore.export(&sender)?;

    let checkpoints_stop = Arc::new(AtomicBool::new(false));
    let watcher = tokio::spawn(watch_checkpoints(net.clone(), checkpoints_stop.clone()));

    // A signature from the wrong key must be refused.
    let (_, wrong_key): (SuiAddress, sui_types::crypto::AccountKeyPair) =
        sui_types::crypto::get_key_pair_from_rng(&mut rng);
    let mut builder = ProgrammableTransactionBuilder::new();
    builder.pay_sui(vec![sender], vec![1])?;
    let data = TransactionData::new_programmable(
        sender,
        vec![gas_object.compute_object_reference()],
        builder.finish(),
        BUDGET,
        rgp,
    );
    let forged = Transaction::from_data_and_signer(data, vec![&wrong_key]);
    let (forged_record, _) = net.drive(forged, 0).await;
    std::fs::write(args.out.join("forged.json"), forged_record.to_string())?;
    ensure!(
        forged_record.get("t_quorum_us").is_none(),
        "forged signature was executed"
    );

    // One coin to move and one gas coin per transfer.
    let scheduled = args.schedule.as_ref().map(read_schedule).transpose()?;
    let count = scheduled.as_ref().map_or(args.transfers, Vec::len);
    let (classes, mixed): (Vec<Option<usize>>, Vec<bool>) = match &args.schedule {
        Some(path) => read_classes(path, args.shared_objects)?,
        None => {
            ensure!(
                args.shared_objects.is_none(),
                "--shared-objects needs --schedule"
            );
            (vec![None; count], vec![false; count])
        }
    };
    ensure!(classes.len() == count, "class list and schedule differ");
    let owned_count = classes.iter().filter(|c| c.is_none()).count();
    let mixed_count = mixed.iter().filter(|m| **m).count();
    // A coin is moved by every owned row and every mixed row.
    let coin_count = owned_count + mixed_count;
    let mut funding = gas_object.compute_object_reference();
    let mut created: Vec<ObjectRef> = vec![];
    let mut setup_records = vec![];
    for start in (0..count).step_by(SETUP_BATCH) {
        let batch = SETUP_BATCH.min(count - start);
        let moved_batch = SETUP_BATCH.min(coin_count.saturating_sub(start));
        let mut builder = ProgrammableTransactionBuilder::new();
        let mut amounts = vec![1_000; moved_batch];
        amounts.extend(vec![2 * BUDGET; batch]);
        builder.pay_sui(vec![sender; moved_batch + batch], amounts)?;
        let data = TransactionData::new_programmable(
            sender,
            vec![funding],
            builder.finish(),
            1_000_000_000,
            rgp,
        );
        let split = Transaction::from_data_and_signer(data, vec![key]);
        let (split_record, effects) = net.drive(split, 0).await;
        let effects = effects
            .ok_or_else(|| anyhow!("setup transaction produced no effects: {split_record}"))?;
        ensure!(
            effects.status().is_ok(),
            "setup failed: {:?}",
            effects.status()
        );
        funding = effects.gas_object().context("setup gas object")?.0;
        created.extend(effects.created().into_iter().map(|(r, _)| r));
        setup_records.push(split_record);
    }
    std::fs::write(
        args.out.join("setup.json"),
        setup_records.first().context("no transfers")?.to_string(),
    )?;
    // Shared counters for the shared rows: the basics package, then one counter per object index.
    let mut package: Option<ObjectID> = None;
    let mut counters: Vec<(ObjectID, SequenceNumber)> = vec![];
    if let Some(k) = args.shared_objects {
        let publish = TestTransactionBuilder::new(sender, funding, rgp)
            .publish_examples("basics")
            .await
            .build();
        let (record, effects) = net
            .drive(Transaction::from_data_and_signer(publish, vec![key]), 0)
            .await;
        let effects =
            effects.ok_or_else(|| anyhow!("publish produced no effects: {record}"))?;
        ensure!(effects.status().is_ok(), "publish failed: {:?}", effects.status());
        funding = effects.gas_object().context("publish gas object")?.0;
        let package_id = effects
            .created()
            .into_iter()
            .find(|(_, owner)| matches!(owner, Owner::Immutable))
            .map(|(reference, _)| reference.0)
            .ok_or_else(|| anyhow!("publish created no package"))?;
        package = Some(package_id);
        setup_records.push(record);
        for _ in 0..k {
            let create = TestTransactionBuilder::new(sender, funding, rgp)
                .call_counter_create(package_id)
                .build();
            let (record, effects) = net
                .drive(Transaction::from_data_and_signer(create, vec![key]), 0)
                .await;
            let effects =
                effects.ok_or_else(|| anyhow!("counter creation produced no effects: {record}"))?;
            ensure!(
                effects.status().is_ok(),
                "counter creation failed: {:?}",
                effects.status()
            );
            funding = effects.gas_object().context("counter gas object")?.0;
            let shared = effects
                .created()
                .into_iter()
                .find_map(|(reference, owner)| match owner {
                    Owner::Shared {
                        initial_shared_version,
                    } => Some((reference.0, initial_shared_version)),
                    _ => None,
                })
                .ok_or_else(|| anyhow!("counter creation made no shared object"))?;
            counters.push(shared);
            setup_records.push(record);
        }
    }
    write_lines(args.out.join("setup_batches.jsonl"), &setup_records)?;
    let mut values = BTreeMap::new();
    for reference in &created {
        let request = ObjectInfoRequest::latest_object_info_request(
            reference.0,
            LayoutGenerationOption::None,
        );
        let object = net.clients[0]
            .1
            .handle_object_info_request(request)
            .await?
            .object;
        let value = object
            .data
            .try_as_move()
            .map(|m| m.get_coin_value_unsafe())
            .ok_or_else(|| anyhow!("not a coin"))?;
        values.insert(*reference, value);
    }
    let mut moved: Vec<ObjectRef> = values
        .iter()
        .filter(|(_, v)| **v == 1_000)
        .map(|(r, _)| *r)
        .collect();
    let gas: Vec<ObjectRef> = values
        .iter()
        .filter(|(_, v)| **v == 2 * BUDGET)
        .map(|(r, _)| *r)
        .collect();
    if moved.len() != coin_count || gas.len() != count {
        bail!(
            "expected {coin_count} coins to move and {count} gas coins, got {} and {}",
            moved.len(),
            gas.len()
        );
    }
    moved.shuffle(&mut rng);

    let mut transfers = vec![];
    let mut moved_coins = moved.iter();
    for ((gas, class), is_mixed) in gas.iter().zip_debug_eq(&classes).zip_debug_eq(&mixed) {
        let (tx, object, recipient) = match class {
            Some(index) if *is_mixed => {
                let object = *moved_coins.next().context("fewer coins than moving rows")?;
                let (recipient, _): (SuiAddress, sui_types::crypto::AccountKeyPair) =
                    sui_types::crypto::get_key_pair_from_rng(&mut rng);
                let (counter, version) = counters[*index];
                let mut builder = ProgrammableTransactionBuilder::new();
                builder.transfer_object(recipient, FullObjectRef::from_fastpath_ref(object))?;
                let counter_arg = builder.obj(ObjectArg::SharedObject {
                    id: counter,
                    initial_shared_version: version,
                    mutability: SharedObjectMutability::Mutable,
                })?;
                builder.programmable_move_call(
                    package.context("no package")?,
                    ident_str!("counter").to_owned(),
                    ident_str!("increment").to_owned(),
                    vec![],
                    vec![counter_arg],
                );
                let data = TransactionData::new_programmable(
                    sender,
                    vec![*gas],
                    builder.finish(),
                    BUDGET,
                    rgp,
                );
                (
                    Transaction::from_data_and_signer(data, vec![key]),
                    Some(object),
                    Some(recipient),
                )
            }
            None => {
                let object = *moved_coins.next().context("fewer coins than owned rows")?;
                let (recipient, _): (SuiAddress, sui_types::crypto::AccountKeyPair) =
                    sui_types::crypto::get_key_pair_from_rng(&mut rng);
                let data = TransactionData::new_transfer(
                    recipient,
                    FullObjectRef::from_fastpath_ref(object),
                    sender,
                    *gas,
                    BUDGET,
                    rgp,
                );
                (
                    Transaction::from_data_and_signer(data, vec![key]),
                    Some(object),
                    Some(recipient),
                )
            }
            Some(index) => {
                let (counter, version) = counters[*index];
                let data = TestTransactionBuilder::new(sender, *gas, rgp)
                    .with_gas_budget(BUDGET)
                    .call_counter_increment(package.context("no package")?, counter, version)
                    .build();
                (Transaction::from_data_and_signer(data, vec![key]), None, None)
            }
        };
        let at = rng.gen_range(0..n);
        let gap = rng.gen_range(args.gap_ms / 2..=args.gap_ms * 3 / 2);
        transfers.push((tx, at, gap, object, *gas, recipient, *class, *is_mixed));
    }

    // Submission times are fixed before the run, so that a slow system does not
    // lower the offered load.
    let mut offsets_ms = vec![];
    let mut offset_ms = 0;
    for (_, _, gap, ..) in &transfers {
        offsets_ms.push(offset_ms);
        offset_ms += gap;
    }
    let shared_rows = classes.iter().filter(|c| c.is_some()).count() - mixed_count;
    let offsets_us: Vec<u64> = match &scheduled {
        Some(offsets) => offsets.clone(),
        None => offsets_ms.iter().map(|ms| ms * 1000).collect(),
    };
    let kind = if args.shared_objects.is_some() {
        "owned_transfer_and_shared_counter_increment"
    } else {
        "owned_transfer"
    };
    let workload = json!({"kind": kind, "seed": args.seed, "transfers": count,
        "owned": owned_count, "shared": shared_rows, "mixed": mixed_count,
        "shared_objects": args.shared_objects,
        "mean_gap_ms": args.gap_ms, "offsets_ms": offsets_ms});
    std::fs::write(args.out.join("workload.json"), workload.to_string())?;

    let driver = args.driver.then(|| transaction_driver(&genesis));
    let mut running = vec![];
    let start = tokio::time::Instant::now();
    let start_us = net.now();
    for (index, ((tx, at, _, object, gas, recipient, class, is_mixed), offset_us)) in
        transfers.into_iter().zip_debug_eq(offsets_us).enumerate()
    {
        let counter = class.map(|i| counters[i].0);
        tokio::time::sleep_until(start + Duration::from_micros(offset_us)).await;
        let net = net.clone();
        let driver = driver.clone();
        running.push(tokio::spawn(async move {
            let mut record = match driver {
                Some(driver) => net.drive_with_driver(&driver, tx).await,
                None => net.drive(tx, at).await.0,
            };
            record["index"] = json!(index);
            record["class"] = json!(match (class.is_some(), is_mixed) {
                (false, _) => "owned",
                (true, false) => "shared",
                (true, true) => "mixed",
            });
            if let (Some(object), Some(recipient)) = (object, recipient) {
                record["object"] = json!(object.0.to_string());
                record["recipient"] = json!(recipient.to_string());
                record["object_version_before"] = json!(object.1.value());
            }
            if let (Some(index), Some(counter)) = (class, counter) {
                record["shared_object"] = json!(index);
                record["shared_object_id"] = json!(counter.to_string());
            }
            record["gas"] = json!(gas.0.to_string());
            record["gas_version_before"] = json!(gas.1.value());
            record["t_scheduled_us"] = json!(start_us + offset_us);
            record
        }));
    }
    let mut records = vec![];
    for task in running {
        records.push(task.await?);
    }

    // Keep observing until every transaction is in a checkpoint or the drain time passes.
    tokio::time::sleep(Duration::from_secs(args.drain_secs)).await;
    checkpoints_stop.store(true, Ordering::Relaxed);
    let mut checkpoints = watcher.await?;
    add_commit_prologues(&net, &mut checkpoints).await?;

    if !args.no_object_views {
        for record in &mut records {
            if let Some(object) = record["object"].as_str() {
                let object: ObjectID = object.parse()?;
                record["object_views"] = net.object_views(object).await;
            }
            let gas: ObjectID = record["gas"].as_str().unwrap().parse()?;
            record["gas_views"] = net.object_views(gas).await;
        }
    }

    // The final value of each shared counter on every validator, next to the number of increments
    // that the client saw succeed. The value is the last field of the counter object.
    let mut counter_checks = vec![];
    for (index, (id, _)) in counters.iter().enumerate() {
        let succeeded = records
            .iter()
            .filter(|r| r["shared_object"].as_u64() == Some(index as u64))
            .filter(|r| r["status_ok"].as_bool() == Some(true))
            .count();
        let offered = records
            .iter()
            .filter(|r| r["shared_object"].as_u64() == Some(index as u64))
            .count();
        let mut values = vec![];
        for (_, client) in &net.clients {
            let request = ObjectInfoRequest::latest_object_info_request(
                *id,
                LayoutGenerationOption::None,
            );
            let value = client
                .handle_object_info_request(request)
                .await
                .ok()
                .and_then(|reply| {
                    let contents = reply.object.data.try_as_move()?.contents().to_vec();
                    let tail: [u8; 8] = contents.get(contents.len().checked_sub(8)?..)?.try_into().ok()?;
                    Some(u64::from_le_bytes(tail))
                });
            values.push(value);
        }
        counter_checks.push(json!({"object": index, "id": id.to_string(), "offered": offered,
            "succeeded": succeeded, "final_values": values}));
    }

    // Every validator must serve the same contents for every observed checkpoint.
    let mut per_validator_checkpoints = vec![];
    for (v, (_, client)) in net.clients.iter().enumerate() {
        for c in &checkpoints {
            let request = CheckpointRequestV2 {
                sequence_number: c["sequence"].as_u64(),
                request_content: true,
                certified: true,
            };
            let response = client.handle_checkpoint_v2(request).await?;
            let digest = response.checkpoint.map(|s| s.content_digest().to_string());
            per_validator_checkpoints
                .push(json!({"validator": v, "sequence": c["sequence"], "content_digest": digest}));
        }
    }

    let members: Vec<Value> = net
        .clients
        .iter()
        .map(|(name, _)| json!({"name": format!("{name:?}"), "stake": net.committee.weight(name)}))
        .collect();
    let mut meta = json!({"driver": args.driver, "seed": args.seed, "transfers": count, "gap_ms": args.gap_ms, "drain_secs": args.drain_secs,
        "unix_us_at_start": unix_us, "finished_us": net.now(), "sender": sender.to_string(), "members": members,
        "quorum": net.committee.quorum_threshold(), "reference_gas_price": rgp, "split_digest": setup_records[0]["digest"],
        "forged_digest": forged_record["digest"]});
    meta["object_views"] = json!(!args.no_object_views);
    if let Some(path) = &args.schedule {
        meta["schedule"] = json!(path.display().to_string());
    }
    if let Some(package) = package {
        meta["shared"] = json!({"package": package.to_string(), "counters": counters.iter()
            .map(|(id, version)| json!({"id": id.to_string(), "initial_shared_version": version.value()}))
            .collect::<Vec<_>>()});
        meta["shared_counters_final"] = json!(counter_checks);
    }
    std::fs::write(args.out.join("meta.json"), meta.to_string())?;
    write_lines(args.out.join("transactions.jsonl"), &records)?;
    write_lines(args.out.join("checkpoints.jsonl"), &checkpoints)?;
    write_lines(
        args.out.join("validator_checkpoints.jsonl"),
        &per_validator_checkpoints,
    )?;
    let done = records
        .iter()
        .filter(|r| r.get("t_quorum_us").is_some())
        .count();
    println!(
        "transfers {count}, with quorum effects {done}, checkpoints observed {}",
        checkpoints.len()
    );
    Ok(())
}
