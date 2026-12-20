// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Research-only: tells the consensus Snapper observer which owned objects a
//! native user transaction spends. Enabled by `SNAPPER_OBSERVE=1`, off by
//! default. It reads transaction bytes and changes nothing the node does.

use std::{
    collections::HashSet,
    sync::{Arc, OnceLock},
};

use consensus_core::{
    SnapperRegistration, register_snapper_observation, snapper::SnapperObjectKey,
};
use sui_types::{
    base_types::{ObjectID, ObjectRef},
    messages_consensus::{ConsensusTransaction, ConsensusTransactionKind},
    transaction::{InputObjectKind, PlainTransactionWithClaims, TransactionDataAPI},
};

const SNAPPER_OBSERVE_ENV: &str = "SNAPPER_OBSERVE";

/// Also registers transactions that have shared inputs, by their owned inputs, so that the
/// observer times their certificate and ordering. Off unless it is `1`. It changes what is
/// logged and nothing the node does.
const SNAPPER_OBSERVE_SHARED_ENV: &str = "SNAPPER_OBSERVE_SHARED";

fn observe_shared() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED
        .get_or_init(|| std::env::var(SNAPPER_OBSERVE_SHARED_ENV).is_ok_and(|value| value == "1"))
}

pub(crate) fn enable_snapper_observation_from_env() {
    if std::env::var(SNAPPER_OBSERVE_ENV).is_ok_and(|value| value == "1") {
        register_snapper_observation(Arc::new(registration));
    }
}

fn key((id, version, _): ObjectRef) -> SnapperObjectKey {
    SnapperObjectKey {
        object_id: id.into_bytes(),
        version: version.value(),
    }
}

/// `None` unless `data` is a user transaction whose mutable inputs are all
/// owned objects.
fn registration(data: &[u8]) -> Option<SnapperRegistration> {
    let consensus_transaction: ConsensusTransaction = bcs::from_bytes(data).ok()?;
    let ConsensusTransactionKind::UserTransactionV2(with_claims) = &consensus_transaction.kind
    else {
        return None;
    };
    registration_of(with_claims, observe_shared())
}

/// With `shared` false, `None` for any transaction that has a shared input. With it true, such a
/// transaction is registered by its owned inputs and marked as needing consensus.
fn registration_of(
    with_claims: &PlainTransactionWithClaims,
    shared: bool,
) -> Option<SnapperRegistration> {
    let immutable = with_claims
        .get_immutable_objects()
        .into_iter()
        .collect::<HashSet<ObjectID>>();
    let transaction = with_claims.tx();
    let transaction_data = transaction.data().transaction_data();
    if !transaction_data.receiving_objects().is_empty() {
        return None;
    }
    let mut owned_inputs = Vec::new();
    let mut requires_consensus = false;
    for input in transaction_data.input_objects().ok()? {
        match input {
            InputObjectKind::MovePackage(_) => {}
            InputObjectKind::ImmOrOwnedMoveObject(reference) => {
                if !immutable.contains(&reference.0) {
                    owned_inputs.push(key(reference));
                }
            }
            InputObjectKind::SharedMoveObject { .. } => {
                if !shared {
                    return None;
                }
                requires_consensus = true;
            }
        }
    }
    if owned_inputs.is_empty() {
        return None;
    }
    let gas_inputs = transaction_data
        .gas()
        .iter()
        .map(|reference| key(*reference))
        .filter(|gas| owned_inputs.contains(gas))
        .collect();
    Some(SnapperRegistration {
        label: transaction.digest().to_string(),
        owned_inputs,
        gas_inputs,
        requires_consensus,
    })
}

#[cfg(test)]
mod tests {
    use sui_test_transaction_builder::TestTransactionBuilder;
    use sui_types::{
        base_types::{FullObjectRef, SequenceNumber, SuiAddress, random_object_ref},
        crypto::{AccountKeyPair, get_key_pair},
        messages_consensus::ConsensusTransaction,
        programmable_transaction_builder::ProgrammableTransactionBuilder,
        transaction::{
            ObjectArg, PlainTransactionWithClaims, SharedObjectMutability, Transaction,
            TransactionData,
        },
    };

    use super::*;

    fn owned_transfer() -> TransactionData {
        let (sender, _): (SuiAddress, AccountKeyPair) = get_key_pair();
        TransactionData::new_transfer(
            SuiAddress::random_for_testing_only(),
            FullObjectRef::from_fastpath_ref(random_object_ref()),
            sender,
            random_object_ref(),
            10_000_000,
            1_000,
        )
    }

    fn mixed_shared_and_owned() -> TransactionData {
        let (sender, _): (SuiAddress, AccountKeyPair) = get_key_pair();
        let mut builder = ProgrammableTransactionBuilder::new();
        builder
            .obj(ObjectArg::SharedObject {
                id: ObjectID::random(),
                initial_shared_version: SequenceNumber::from_u64(1),
                mutability: SharedObjectMutability::Mutable,
            })
            .unwrap();
        builder
            .obj(ObjectArg::ImmOrOwnedObject(random_object_ref()))
            .unwrap();
        TransactionData::new_programmable(
            sender,
            vec![random_object_ref()],
            builder.finish(),
            10_000_000,
            1_000,
        )
    }

    fn with_claims(data: TransactionData) -> PlainTransactionWithClaims {
        let (_, key_pair): (SuiAddress, AccountKeyPair) = get_key_pair();
        PlainTransactionWithClaims::no_aliases(Transaction::from_data_and_signer(
            data,
            vec![&key_pair],
        ))
    }

    #[test]
    fn a_transaction_with_a_shared_input_is_registered_by_its_owned_inputs_only_when_asked() {
        let mixed = with_claims(mixed_shared_and_owned());
        let transfer = with_claims(owned_transfer());

        assert!(registration_of(&mixed, false).is_none());
        let registered = registration_of(&mixed, true).unwrap();
        assert!(registered.requires_consensus);
        assert_eq!(registered.owned_inputs.len(), 2);
        assert_eq!(registered.gas_inputs.len(), 1);
        assert!(
            registered
                .gas_inputs
                .iter()
                .all(|gas| registered.owned_inputs.contains(gas))
        );

        for shared in [false, true] {
            let registered = registration_of(&transfer, shared).unwrap();
            assert!(!registered.requires_consensus);
            assert_eq!(registered.owned_inputs.len(), 2);
        }
    }

    #[test]
    fn a_transaction_with_only_a_shared_input_and_gas_is_registered_by_its_gas() {
        let (sender, _): (SuiAddress, AccountKeyPair) = get_key_pair();
        let mut builder = ProgrammableTransactionBuilder::new();
        builder
            .obj(ObjectArg::SharedObject {
                id: ObjectID::random(),
                initial_shared_version: SequenceNumber::from_u64(1),
                mutability: SharedObjectMutability::Mutable,
            })
            .unwrap();
        let gas = random_object_ref();
        let data = TransactionData::new_programmable(
            sender,
            vec![gas],
            builder.finish(),
            10_000_000,
            1_000,
        );

        let registered = registration_of(&with_claims(data), true).unwrap();

        assert!(registered.requires_consensus);
        assert_eq!(registered.owned_inputs, vec![key(gas)]);
    }

    #[test]
    fn owned_transfer_registers_object_and_gas() {
        let (sender, key_pair): (SuiAddress, AccountKeyPair) = get_key_pair();
        let object = random_object_ref();
        let gas = random_object_ref();
        let data = TransactionData::new_transfer(
            SuiAddress::random_for_testing_only(),
            FullObjectRef::from_fastpath_ref(object),
            sender,
            gas,
            10_000_000,
            1_000,
        );
        let transaction = Transaction::from_data_and_signer(data, vec![&key_pair]);
        let digest = *transaction.digest();
        let message = ConsensusTransaction::new_user_transaction_v2_message(
            &Default::default(),
            PlainTransactionWithClaims::no_aliases(transaction),
        );

        let registration = registration(&bcs::to_bytes(&message).unwrap()).unwrap();

        assert_eq!(registration.label, digest.to_string());
        assert_eq!(registration.gas_inputs, vec![key(gas)]);
        assert_eq!(registration.owned_inputs.len(), 2);
        assert!(registration.owned_inputs.contains(&key(object)));
        assert!(registration.owned_inputs.contains(&key(gas)));
    }

    #[test]
    fn shared_object_call_is_not_registered() {
        let (sender, key_pair): (SuiAddress, AccountKeyPair) = get_key_pair();
        let transaction = TestTransactionBuilder::new(sender, random_object_ref(), 1_000)
            .call_counter_increment(ObjectID::random(), ObjectID::random(), Default::default())
            .build_and_sign(&key_pair);
        let message = ConsensusTransaction::new_user_transaction_v2_message(
            &Default::default(),
            PlainTransactionWithClaims::no_aliases(transaction),
        );

        assert!(registration(&bcs::to_bytes(&message).unwrap()).is_none());
    }
}
