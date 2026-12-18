use wasm_bindgen_test::*;

use super::test_bfa::utils::*;
use super::test_bfa::*;
use super::test_burn::*;
use super::test_send::{consignment, inspect_schema_rules};
use crate::database::enums::RecipientTypeFull;
use crate::no_wallet::recipient_id_from_script_buf;
use crate::wallet::offline::MOCK_IFA_LINK_RIGHT;
use crate::wallet::offline::test_wallet::assert_no_partial_change;
use crate::wallet::online::assert_abort_restores;
use crate::wallet::{
    AssetFilter, Invoice, Online, Outpoint, Recipient, RgbAllocation, TransactionType,
    TransferScope, TransportEndpoint, Unspent, Wallet,
};
use crate::{
    AssetSchema, Assignment, BitcoinNetwork, Error, OS_LINK, TS_LINK, TransferKind, TransferStatus,
    TypeOfTransition,
};
use bdk_wallet::bitcoin::psbt::Psbt;
use bdk_wallet::bitcoin::{OutPoint, Txid};
use rgbstd::{ContractId, Opout};
use schemata::{GS_LINKED_TO_CONTRACT, TS_TRANSFER, TS_TRANSFER_LINK};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::str::FromStr;

fn nia_ifa() -> (crate::wallet::WalletData, crate::wallet::SinglesigKeys) {
    wallet_data(vec![AssetSchema::Nia, AssetSchema::Ifa])
}

async fn link_rights(wallet: &mut Wallet, asset_id: &str) -> usize {
    assignments(wallet, asset_id)
        .await
        .iter()
        .filter(|a| **a == Assignment::LinkRight)
        .count()
}

/// A contract ID only parsed by the wallet.
fn contract(byte: u8) -> String {
    ContractId::copy_from_slice([byte; 32]).unwrap().to_string()
}

fn txid_of(psbt: &str) -> String {
    Psbt::from_str(psbt)
        .unwrap()
        .unsigned_tx
        .compute_txid()
        .to_string()
}

fn metadata_links(wallet: &Wallet, asset_id: &str) -> (Option<String>, Option<String>) {
    let metadata = wallet.get_asset_metadata(asset_id.to_string()).unwrap();
    (metadata.linked_from_contract, metadata.linked_to_contract)
}

fn receive_assignments(wallet: &Wallet, asset_id: &str, kind: TransferKind) -> Vec<Assignment> {
    wallet
        .list_transfers(AssetFilter::Id(asset_id.to_string()), TransferScope::All)
        .unwrap()
        .into_iter()
        .find(|t| t.kind == kind)
        .unwrap()
        .assignments
}

async fn link_recipient(receiver: &mut Wallet, receiver_online: &Online) -> Recipient {
    let receive = blind_rcv(
        receiver,
        receiver_online,
        None,
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap();
    Recipient {
        assignment: Assignment::LinkRight,
        ..recipient(&receive.recipient_id, 0, None, PROXY_URL)
    }
}

async fn send_begin(
    sender: &mut Wallet,
    sender_online: &Online,
    asset_id: &str,
    recipients: Vec<Recipient>,
) -> Result<String, Error> {
    sender
        .send_begin(
            sender_online.clone(),
            HashMap::from([(asset_id.to_string(), recipients)]),
            false,
            1,
            1,
            default_send_expiration(),
            Some(transport_endpoint(PROXY_URL)),
            None,
            false,
        )
        .await
        .map(|begin| begin.psbt)
}

async fn send_all(
    sender: &mut Wallet,
    sender_online: &Online,
    asset_id: &str,
    recipients: Vec<Recipient>,
) -> String {
    let psbt = send_begin(sender, sender_online, asset_id, recipients)
        .await
        .unwrap();
    let signed = sender.sign_psbt(psbt, None).unwrap();
    sender
        .send_end(sender_online.clone(), signed)
        .await
        .unwrap()
        .txid
}

/// Send the link right of `asset_id` to a blinded UTXO of `receiver`. Return the TX ID.
async fn send_link_right(
    sender: &mut Wallet,
    sender_online: &Online,
    receiver: &mut Wallet,
    receiver_online: &Online,
    asset_id: &str,
) -> String {
    let recipient = link_recipient(receiver, receiver_online).await;
    send_all(sender, sender_online, asset_id, vec![recipient]).await
}

/// Check that the link consignment of `txid` spends the link right and commits `linked_to`.
fn assert_link_transition(wallet: &Wallet, asset_id: &str, txid: &str, linked_to: &str) {
    let consignment = consignment(wallet, asset_id, txid);
    let link = known_transitions(&consignment, txid)
        .into_iter()
        .find(|kt| kt.transition.transition_type == TS_LINK)
        .unwrap();
    let inputs: Vec<_> = link.transition.inputs.iter().collect();
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].ty, OS_LINK);
    assert!(link.transition.assignments.is_empty());
    let values: Vec<&[u8]> = link.transition.globals[&GS_LINKED_TO_CONTRACT]
        .iter()
        .map(|v| v.as_slice())
        .collect();
    let linked_to = ContractId::from_str(linked_to).unwrap();
    assert_eq!(values, vec![linked_to.as_slice()]);
}

/// Link `asset_id` to `linked_to`, then settle. Return the batch transfer idx and TX ID.
async fn link_and_settle(
    wallet: &mut Wallet,
    online: &Online,
    asset_id: &str,
    linked_to: &str,
) -> (i32, String) {
    let res = wallet
        .link(
            online.clone(),
            asset_id.to_string(),
            linked_to.to_string(),
            1,
            1,
            false,
        )
        .await
        .unwrap();
    mine_and_refresh(wallet, online).await;
    let linked = transfer(wallet, asset_id, res.batch_transfer_idx);
    assert_eq!(linked.kind, TransferKind::Link);
    assert_eq!(linked.status, TransferStatus::Settled);
    assert_eq!(linked.requested_assignment, Some(Assignment::LinkRight));
    assert_eq!(link_rights(wallet, asset_id).await, 0);
    (res.batch_transfer_idx, res.txid)
}

fn issue_ifa_link(wallet: &Wallet, linked_from: Option<String>) -> String {
    wallet
        .issue_asset_ifa(
            Some(s("IFA")),
            s("Inflatable"),
            0,
            vec![100],
            vec![],
            None,
            true,
            linked_from,
            false,
        )
        .unwrap()
        .asset_id
}

/// The checks on the linked contracts can be skipped, to link contracts the wallet cannot check.
#[wasm_bindgen_test]
async fn skip_contract_checks() {
    let (mut wallet, online) = funded_wallet(nia_ifa(), 5).await;
    let asset_id = wallet
        .issue_asset_ifa(
            Some(s("IFA")),
            s("Inflatable"),
            0,
            vec![100],
            vec![],
            None,
            true,
            Some(contract(1)),
            true,
        )
        .unwrap()
        .asset_id;
    assert_eq!(
        metadata_links(&wallet, &asset_id),
        (Some(contract(1)), None)
    );

    // the NIA asset is not issued linked from the IFA asset: only skip_contract_checks links it
    let nia = wallet
        .issue_asset_nia(s("NIA"), s("Fixed"), 0, vec![10])
        .unwrap()
        .asset_id;
    let res = wallet
        .link(online.clone(), asset_id.clone(), nia.clone(), 1, 1, true)
        .await
        .unwrap();
    mine_and_refresh(&mut wallet, &online).await;
    let linked = transfer(&wallet, &asset_id, res.batch_transfer_idx);
    assert_eq!(linked.kind, TransferKind::Link);
    assert_eq!(linked.status, TransferStatus::Settled);
    assert_eq!(
        metadata_links(&wallet, &asset_id),
        (Some(contract(1)), Some(nia))
    );
}

#[wasm_bindgen_test]
async fn ifa_link_right_sent_and_linked() {
    let (mut a, a_online) = funded_wallet(nia_ifa(), 5).await;
    let (mut b, b_online) = funded_wallet(nia_ifa(), 3).await;
    let linked_from = issue_ifa_link(&a, None);

    // issue with the link right
    let asset_id = issue_ifa_link(&a, Some(linked_from.clone()));
    assert_eq!(
        metadata_links(&a, &asset_id),
        (Some(linked_from.clone()), None)
    );
    assert_eq!(link_rights(&mut a, &asset_id).await, 1);
    assert!(
        receive_assignments(&a, &asset_id, TransferKind::Issuance).contains(&Assignment::LinkRight)
    );

    // the receiver sees the contract the asset is linked from
    send_link_right(&mut a, &a_online, &mut b, &b_online, &asset_id).await;
    settle_both(&mut a, &a_online, &mut b, &b_online).await;
    assert_eq!(link_rights(&mut a, &asset_id).await, 0);
    assert_eq!(link_rights(&mut b, &asset_id).await, 1);
    assert_eq!(
        receive_assignments(&b, &asset_id, TransferKind::ReceiveBlind),
        vec![Assignment::LinkRight]
    );
    assert_eq!(
        metadata_links(&b, &asset_id),
        (Some(linked_from.clone()), None)
    );

    // the receiver links the asset, spending the link right
    let linked_to = issue_ifa_link(&b, Some(asset_id.clone()));
    let (_, txid) = link_and_settle(&mut b, &b_online, &asset_id, &linked_to).await;
    assert_link_transition(&b, &asset_id, &txid, &linked_to);
    assert_eq!(
        metadata_links(&b, &asset_id),
        (Some(linked_from), Some(linked_to))
    );
}

#[wasm_bindgen_test]
async fn bfa_link_keeps_mint_rights() {
    let (mut wallet, online) =
        funded_wallet(wallet_data(vec![AssetSchema::Bfa, AssetSchema::Ifa]), 7).await;
    let bridge = new_evm_address();
    deploy_bridge(&bridge).await;
    let linked_from = issue_ifa_link(&wallet, None);
    let asset_id = wallet
        .issue_asset_bfa(
            Some(s("BFA")),
            s("Bridged"),
            0,
            1,
            CHAIN_ID,
            bridge,
            None,
            true,
            Some(linked_from.clone()),
            false,
        )
        .unwrap()
        .asset_id;
    assert_eq!(
        metadata_links(&wallet, &asset_id),
        (Some(linked_from.clone()), None)
    );
    let issued = receive_assignments(&wallet, &asset_id, TransferKind::Issuance);
    assert!(issued.contains(&Assignment::LinkRight));
    assert!(issued.contains(&Assignment::MintRight));

    let replacement = issue_ifa_link(&wallet, Some(asset_id.clone()));
    link_and_settle(&mut wallet, &online, &asset_id, &replacement).await;
    assert_eq!(mint_rights(&mut wallet, &asset_id).await, 1);
    assert_eq!(
        metadata_links(&wallet, &asset_id),
        (Some(linked_from), Some(replacement))
    );
}

#[wasm_bindgen_test]
async fn link_right_sent_beside_fungible() {
    let (mut a, a_online) = funded_wallet(nia_ifa(), 3).await;
    let (mut b, b_online) = funded_wallet(nia_ifa(), 2).await;
    let asset_id = issue_ifa_link(&a, None);

    let blind = blind_rcv(
        &mut b,
        &b_online,
        None,
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap();
    let witness = witness_rcv(
        &mut b,
        &b_online,
        None,
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap();
    let recipients = vec![
        recipient(&blind.recipient_id, 66, None, PROXY_URL),
        Recipient {
            assignment: Assignment::LinkRight,
            ..recipient(&witness.recipient_id, 0, Some(1000), PROXY_URL)
        },
    ];
    let begin = a
        .send_begin(
            a_online.clone(),
            HashMap::from([(asset_id.clone(), recipients)]),
            false,
            1,
            1,
            default_send_expiration(),
            Some(transport_endpoint(PROXY_URL)),
            None,
            false,
        )
        .await
        .unwrap();
    let inspection = a
        .inspect_fascia(
            begin.psbt.clone(),
            &begin.details.fascia,
            Some(begin.details.entropy),
            u64::MAX,
            u32::MAX,
        )
        .unwrap();
    let transitions = &inspection.operations[0].transitions;
    let mut inspected_types: Vec<_> = transitions.iter().map(|t| t.r#type as u8).collect();
    inspected_types.sort();
    assert_eq!(
        inspected_types,
        vec![
            TypeOfTransition::Transfer as u8,
            TypeOfTransition::TransferLink as u8
        ]
    );
    let types = inspect_schema_rules(
        &a,
        &begin.psbt,
        &begin.details.fascia,
        begin.details.entropy,
        &asset_id,
        AssetSchema::Ifa,
    );
    assert_eq!(
        types,
        vec![TypeOfTransition::Transfer, TypeOfTransition::TransferLink]
    );
    let link = transitions
        .iter()
        .find(|t| t.r#type == TypeOfTransition::TransferLink)
        .unwrap();
    let inputs: Vec<_> = link.inputs.iter().map(|i| i.assignment.clone()).collect();
    assert_eq!(inputs, vec![Some(Assignment::LinkRight)]);
    let outputs: Vec<_> = link
        .outputs
        .iter()
        .map(|o| (o.assignment.clone(), o.is_ours))
        .collect();
    assert_eq!(outputs, vec![(Assignment::LinkRight, Some(false))]);
    let signed = a.sign_psbt(begin.psbt, None).unwrap();
    let txid = a.send_end(a_online.clone(), signed).await.unwrap().txid;

    // a transfer moves the amount, a transfer of link rights moves the link right
    let consignment = consignment(&a, &asset_id, &txid);
    let mut types: Vec<_> = known_transitions(&consignment, &txid)
        .iter()
        .map(|kt| kt.transition.transition_type)
        .collect();
    types.sort();
    let mut expected = vec![TS_TRANSFER, TS_TRANSFER_LINK];
    expected.sort();
    assert_eq!(types, expected);

    settle_both(&mut a, &a_online, &mut b, &b_online).await;
    assert_eq!(link_rights(&mut a, &asset_id).await, 0);
    assert_eq!(link_rights(&mut b, &asset_id).await, 1);
    assert_eq!(b.get_asset_balance(asset_id.clone()).unwrap().settled, 66);
    assert_eq!(
        receive_assignments(&b, &asset_id, TransferKind::ReceiveBlind),
        vec![Assignment::Fungible(66)]
    );
    assert_eq!(
        receive_assignments(&b, &asset_id, TransferKind::ReceiveWitness),
        vec![Assignment::LinkRight]
    );
}

#[wasm_bindgen_test]
async fn link_fails() {
    let (mut a, a_online) = funded_wallet(nia_ifa(), 9).await;
    let (mut b, b_online) = funded_wallet(nia_ifa(), 2).await;
    let nia = a
        .issue_asset_nia(s("NIA"), s("Fixed"), 0, vec![10])
        .unwrap()
        .asset_id;
    let no_link = a
        .issue_asset_ifa(
            Some(s("IFA")),
            s("Inflatable"),
            0,
            vec![100],
            vec![],
            None,
            false,
            None,
            false,
        )
        .unwrap()
        .asset_id;
    let asset_id = issue_ifa_link(&a, None);
    let replacement = issue_ifa_link(&a, Some(asset_id.clone()));
    let no_link_replacement = issue_ifa_link(&a, Some(no_link.clone()));

    // no link right
    let res = a
        .link_begin(
            a_online.clone(),
            no_link,
            no_link_replacement,
            1,
            1,
            false,
            true,
        )
        .await;
    assert!(matches!(res, Err(Error::InsufficientAssignments { .. })));

    // invalid PSBT
    let res = a.link_end(a_online.clone(), s("")).await;
    assert!(matches!(res, Err(Error::InvalidPsbt { .. })));

    // a link the wallet doesn't know
    let begin = a
        .link_begin(
            a_online.clone(),
            asset_id.clone(),
            replacement.clone(),
            1,
            1,
            false,
            true,
        )
        .await
        .unwrap();
    let signed_link = a.sign_psbt(begin.psbt, None).unwrap();
    let link_txid = txid_of(&signed_link);
    let res = b.link_end(b_online.clone(), signed_link.clone()).await;
    assert!(matches!(res, Err(Error::UnknownTransfer { txid }) if txid == link_txid));

    // a link begun as a dry run
    let res = a.link_end(a_online.clone(), signed_link).await;
    assert!(matches!(res, Err(Error::UnknownTransfer { txid }) if txid == link_txid));

    // the link right to more than one recipient
    let recipients = vec![
        link_recipient(&mut b, &b_online).await,
        link_recipient(&mut b, &b_online).await,
    ];
    let res = send_begin(&mut a, &a_online, &asset_id, recipients).await;
    assert!(matches!(res, Err(Error::InvalidRecipientData { .. })));

    // invoices requesting the link right
    let receive = blind_rcv(
        &mut a,
        &a_online,
        Some(asset_id.clone()),
        Assignment::LinkRight,
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap();
    let invoice = Invoice::new(receive.invoice).unwrap();
    assert_eq!(invoice.invoice_data().assignment, Assignment::LinkRight);
    let res = blind_rcv(
        &mut a,
        &a_online,
        Some(nia.clone()),
        Assignment::LinkRight,
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await;
    assert!(matches!(res, Err(Error::InvalidAssignment)));

    // an asset already linked
    link_and_settle(&mut a, &a_online, &asset_id, &replacement).await;
    let res = a
        .link_begin(
            a_online.clone(),
            asset_id.clone(),
            replacement,
            1,
            1,
            false,
            true,
        )
        .await;
    assert!(matches!(res, Err(Error::InsufficientAssignments { .. })));
}

#[derive(Debug, PartialEq)]
struct Saved {
    artifacts: BTreeSet<String>,
    batches: usize,
    reserved: Vec<Outpoint>,
    last_operation_timestamp: Option<String>,
}

fn saved(wallet: &Wallet) -> Saved {
    Saved {
        artifacts: wallet.transfer_artifacts.keys().cloned().collect(),
        batches: wallet.database.iter_batch_transfers().unwrap().len(),
        reserved: wallet.get_reserved_outpoints().unwrap(),
        last_operation_timestamp: wallet
            .database
            .get_backup_info()
            .unwrap()
            .map(|b| b.last_operation_timestamp),
    }
}

#[wasm_bindgen_test]
async fn dry_run_saves_nothing() {
    let (mut a, a_online) = funded_wallet(nia_ifa(), 9).await;
    let (mut b, b_online) = funded_wallet(nia_ifa(), 2).await;
    let asset_id = a
        .issue_asset_ifa(
            Some(s("IFA")),
            s("Inflatable"),
            0,
            vec![600],
            vec![100],
            None,
            true,
            None,
            false,
        )
        .unwrap()
        .asset_id;
    let replacement = issue_ifa_link(&a, Some(asset_id.clone()));
    let r = Recipient {
        assignment: Assignment::Fungible(10),
        ..link_recipient(&mut b, &b_online).await
    };
    for op in ["send", "inflate", "burn", "link"] {
        let before = saved(&a);
        let mut inputs = BTreeSet::new();
        for dry_run in [true, false] {
            let (psbt, fascia, idx) = match op {
                "send" => a
                    .send_begin(
                        a_online.clone(),
                        HashMap::from([(asset_id.clone(), vec![r.clone()])]),
                        false,
                        1,
                        1,
                        default_send_expiration(),
                        Some(transport_endpoint(PROXY_URL)),
                        None,
                        dry_run,
                    )
                    .await
                    .map(|b| (b.psbt, b.details.fascia, b.batch_transfer_idx)),
                "inflate" => a
                    .inflate_begin(a_online.clone(), asset_id.clone(), vec![10], 1, 1, dry_run)
                    .await
                    .map(|b| (b.psbt, b.details.fascia, b.batch_transfer_idx)),
                "burn" => a
                    .burn_begin(a_online.clone(), asset_id.clone(), 10, None, 1, 1, dry_run)
                    .await
                    .map(|b| (b.psbt, b.details.fascia, b.batch_transfer_idx)),
                _ => a
                    .link_begin(
                        a_online.clone(),
                        asset_id.clone(),
                        replacement.clone(),
                        1,
                        1,
                        false,
                        dry_run,
                    )
                    .await
                    .map(|b| (b.psbt, b.details.fascia, b.batch_transfer_idx)),
            }
            .unwrap();
            let unsigned_inputs: BTreeSet<OutPoint> = Psbt::from_str(&psbt)
                .unwrap()
                .unsigned_tx
                .input
                .iter()
                .map(|i| i.previous_output)
                .collect();
            if !dry_run {
                // a real begin selects the inputs of the preview
                assert_eq!(unsigned_inputs, inputs);
                assert!(
                    a.fail_transfers(a_online.clone(), idx, false, true)
                        .await
                        .unwrap()
                );
                continue;
            }
            inputs = unsigned_inputs;
            assert!(idx.is_none(), "{op}");
            assert!(!fascia.is_empty(), "{op}");
            assert_eq!(saved(&a), before, "{op}");
            let signed = a.sign_psbt(psbt, None).unwrap();
            let txid = txid_of(&signed);
            let data = a.get_wallet_data();
            let reloaded = Wallet::load(&data.data_dir, &a.get_keys().master_fingerprint, None)
                .await
                .unwrap();
            assert!(!reloaded.transfer_artifacts.contains_key(&txid), "{op}");
            drop(reloaded);
            let res = match op {
                "send" => a.send_end(a_online.clone(), signed).await.map(|_| ()),
                "inflate" => a.inflate_end(a_online.clone(), signed).await.map(|_| ()),
                "burn" => a.burn_end(a_online.clone(), signed).await.map(|_| ()),
                _ => a.link_end(a_online.clone(), signed).await.map(|_| ()),
            };
            assert_eq!(res, Err(Error::UnknownTransfer { txid }), "{op}");
            assert_eq!(saved(&a), before, "{op}");
        }
    }
}

#[wasm_bindgen_test]
async fn link_begin_end() {
    let (mut wallet, online) = funded_wallet(nia_ifa(), 5).await;
    let asset_id = issue_ifa_link(&wallet, None);
    let replacement = issue_ifa_link(&wallet, Some(asset_id.clone()));
    let last_operation = |wallet: &Wallet| {
        wallet
            .database
            .get_backup_info()
            .unwrap()
            .map(|b| b.last_operation_timestamp)
    };

    // a dry run records no operation
    let before = last_operation(&wallet);
    wallet
        .link_begin(
            online.clone(),
            asset_id.clone(),
            replacement.clone(),
            1,
            1,
            false,
            true,
        )
        .await
        .unwrap();
    assert_eq!(last_operation(&wallet), before);

    // begin saves the link, end records it
    let begin = wallet
        .link_begin(
            online.clone(),
            asset_id.clone(),
            replacement.clone(),
            1,
            1,
            false,
            false,
        )
        .await
        .unwrap();
    let idx = begin.batch_transfer_idx.unwrap();
    assert_ne!(last_operation(&wallet), before);
    assert_eq!(
        transfer(&wallet, &asset_id, idx).status,
        TransferStatus::Initiated
    );
    assert_eq!(metadata_links(&wallet, &asset_id), (None, None));
    let types = inspect_schema_rules(
        &wallet,
        &begin.psbt,
        &begin.details.fascia,
        begin.details.entropy,
        &asset_id,
        AssetSchema::Ifa,
    );
    assert_eq!(types, vec![TypeOfTransition::Link]);
    let before = last_operation(&wallet);
    let signed = wallet.sign_psbt(begin.psbt, None).unwrap();
    let res = wallet.link_end(online.clone(), signed).await.unwrap();
    assert_eq!(res.batch_transfer_idx, idx);
    assert_ne!(last_operation(&wallet), before);
    assert_eq!(
        metadata_links(&wallet, &asset_id),
        (None, Some(replacement))
    );

    mine_and_refresh(&mut wallet, &online).await;
    let linked = transfer(&wallet, &asset_id, idx);
    assert_eq!(linked.status, TransferStatus::Settled);
    assert_eq!(linked.kind, TransferKind::Link);
    assert_eq!(link_rights(&mut wallet, &asset_id).await, 0);
}

#[wasm_bindgen_test]
async fn bfa_link_right_received_rejected_and_linked() {
    let (mut a, a_online) = funded_wallet(wallet_data(vec![AssetSchema::Bfa]), 3).await;
    let (mut b, b_online) =
        funded_wallet(wallet_data(vec![AssetSchema::Bfa, AssetSchema::Ifa]), 3).await;
    let bridge = new_evm_address();
    let reject_list = new_evm_address();
    deploy_bridge(&bridge).await;
    deploy_reject_list(&reject_list, &[]).await;
    let asset_id = a
        .issue_asset_bfa(
            Some(s("BFA")),
            s("Bridged"),
            0,
            1,
            CHAIN_ID,
            bridge,
            Some(reject_list.clone()),
            true,
            Some(contract(1)),
            true,
        )
        .unwrap()
        .asset_id;

    // the receiver sees the contract the asset is linked from
    let txid = send_link_right(&mut a, &a_online, &mut b, &b_online, &asset_id).await;
    let consignment = consignment(&a, &asset_id, &txid);
    let opid = known_transitions(&consignment, &txid)
        .into_iter()
        .find(|kt| kt.transition.transition_type == TS_TRANSFER_LINK)
        .unwrap()
        .opid;
    let opout = Opout::new(opid, OS_LINK, 0);
    let statuses = settle_both(&mut a, &a_online, &mut b, &b_online).await;
    assert_eq!(statuses.last(), Some(&TransferStatus::Settled));
    assert_eq!(link_rights(&mut b, &asset_id).await, 1);
    assert_eq!(
        receive_assignments(&b, &asset_id, TransferKind::ReceiveBlind),
        vec![Assignment::LinkRight]
    );
    assert_eq!(metadata_links(&b, &asset_id), (Some(contract(1)), None));
    let replacement = issue_ifa_link(&b, Some(asset_id.clone()));

    // a rejected link right is not spent
    deploy_reject_list_opouts(&reject_list, &[opout]).await;
    let res = b
        .link(
            b_online.clone(),
            asset_id.clone(),
            replacement.clone(),
            1,
            1,
            false,
        )
        .await;
    assert!(
        matches!(res, Err(Error::InsufficientAssignments { asset_id: ref id, .. }) if *id == asset_id),
        "{res:?}"
    );
    assert_eq!(link_rights(&mut b, &asset_id).await, 1);

    // once allowed, the link right is spent
    deploy_reject_list_opouts(&reject_list, &[]).await;
    let (_, txid) = link_and_settle(&mut b, &b_online, &asset_id, &replacement).await;
    assert_eq!(
        metadata_links(&b, &asset_id),
        (Some(contract(1)), Some(replacement.clone()))
    );
    assert_link_transition(&b, &asset_id, &txid, &replacement);
}

#[wasm_bindgen_test]
async fn link_right_moves_with_spent_utxo() {
    let (mut a, a_online) = funded_wallet(nia_ifa(), 3).await;
    let (mut b, b_online) = funded_wallet(nia_ifa(), 2).await;
    let link_right_outpoints = async |wallet: &mut Wallet, asset_id: &str| {
        let unspents: Vec<OutPoint> = wallet
            .list_unspents(None, false, true)
            .await
            .unwrap()
            .into_iter()
            .map(|u| OutPoint::from(u.utxo.outpoint))
            .collect();
        let contract_id = ContractId::from_str(asset_id).unwrap();
        wallet
            .rgb_runtime()
            .unwrap()
            .contract_assignments_for(contract_id, unspents)
            .unwrap()
            .into_iter()
            .filter(|(_, state)| state.keys().any(|o| o.ty == OS_LINK))
            .map(|(seal, _)| seal.to_outpoint())
            .collect::<Vec<_>>()
    };

    // the genesis assigns the link right to the UTXO of a blind receive
    let receive = blind_rcv(
        &mut b,
        &b_online,
        None,
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap();
    let receive_outpoint = b
        .database
        .iter_transfers()
        .unwrap()
        .into_iter()
        .find_map(|t| match t.recipient_type {
            Some(RecipientTypeFull::Blind { unblinded_utxo }) => {
                Some(OutPoint::from(unblinded_utxo))
            }
            _ => None,
        })
        .unwrap();
    MOCK_IFA_LINK_RIGHT.replace(Some(a.get_builder_seal(receive_outpoint)));
    let asset_id = a
        .issue_asset_ifa(
            Some(s("IFA")),
            s("Inflatable"),
            0,
            vec![100],
            vec![],
            None,
            false,
            None,
            false,
        )
        .unwrap()
        .asset_id;
    let recipients = vec![recipient(&receive.recipient_id, 66, None, PROXY_URL)];
    send_all(&mut a, &a_online, &asset_id, recipients).await;
    settle_both(&mut a, &a_online, &mut b, &b_online).await;
    assert_eq!(
        link_right_outpoints(&mut b, &asset_id).await,
        vec![receive_outpoint]
    );

    // spending the UTXO moves the link right along
    send_and_settle(&mut b, &b_online, &mut a, &a_online, &asset_id, 66).await;
    let moved = link_right_outpoints(&mut b, &asset_id).await;
    assert_eq!(moved.len(), 1);
    assert_ne!(moved[0], receive_outpoint);
    let unspent = b
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .into_iter()
        .find(|u| OutPoint::from(u.utxo.outpoint.clone()) == moved[0])
        .unwrap();
    assert!(unspent.rgb_allocations.iter().any(|a| {
        a.asset_id.as_deref() == Some(asset_id.as_str()) && a.assignment == Assignment::LinkRight
    }));
}

#[wasm_bindgen_test]
async fn link_is_atomic() {
    let (mut wallet, online) = funded_wallet(nia_ifa(), 8).await;
    let asset_id = issue_ifa_link(&wallet, None);
    let replacement = issue_ifa_link(&wallet, Some(asset_id.clone()));
    let other = issue_ifa_link(&wallet, None);
    let other_replacement = issue_ifa_link(&wallet, Some(other.clone()));

    assert_no_partial_change(&mut wallet, "link_begin", 0, async |w| {
        w.link_begin(
            online.clone(),
            asset_id.clone(),
            replacement.clone(),
            1,
            1,
            false,
            false,
        )
        .await
    })
    .await;
    let begin = assert_abort_restores(&mut wallet, "link_begin", async |w| {
        w.link_begin(
            online.clone(),
            asset_id.clone(),
            replacement.clone(),
            1,
            1,
            false,
            false,
        )
        .await
    })
    .await;
    let signed = wallet.sign_psbt(begin.psbt, None).unwrap();
    assert_no_partial_change(&mut wallet, "link_end", 1, async |w| {
        w.link_end(online.clone(), signed.clone()).await
    })
    .await;
    wallet.link_end(online.clone(), signed).await.unwrap();
    mine_and_refresh(&mut wallet, &online).await;

    assert_no_partial_change(&mut wallet, "link", 1, async |w| {
        w.link(
            online.clone(),
            other.clone(),
            other_replacement.clone(),
            1,
            1,
            false,
        )
        .await
    })
    .await;
}

/// The history has an issue, a send, a receive, an inflation, a burn and a link.
#[wasm_bindgen_test]
async fn history_lists_as_rgb_lib() {
    let (mut a, a_on) = funded_wallet(nia_ifa(), 8).await;
    let (mut b, b_on) = funded_wallet(nia_ifa(), 3).await;
    let mut snaps: Vec<Vec<Unspent>> = vec![];

    let asset = a
        .issue_asset_ifa(
            Some(s("IFA")),
            s("Inflatable"),
            0,
            vec![100],
            vec![50],
            None,
            true,
            None,
            false,
        )
        .unwrap()
        .asset_id;
    snaps.push(a.list_unspents(None, false, true).await.unwrap());

    let receive = blind_rcv(
        &mut b,
        &b_on,
        None,
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap();
    let send_recipient = recipient(&receive.recipient_id, 10, None, PROXY_URL);
    let send_txid = send_recipients(&mut a, &a_on, &asset, vec![send_recipient]).await;
    settle_both(&mut a, &a_on, &mut b, &b_on).await;
    snaps.push(a.list_unspents(None, false, true).await.unwrap());

    let infl_txid = inflate_and_settle(&mut a, &a_on, &asset, 20).await;
    snaps.push(a.list_unspents(None, false, true).await.unwrap());

    let burn = a
        .burn(a_on.clone(), asset.clone(), 5, None, 1, 1)
        .await
        .unwrap();
    mine_and_refresh(&mut a, &a_on).await;
    snaps.push(a.list_unspents(None, false, true).await.unwrap());

    let linked_to = issue_ifa_link(&a, Some(asset.clone()));
    let (_, link_txid) = link_and_settle(&mut a, &a_on, &asset, &linked_to).await;
    snaps.push(a.list_unspents(None, false, true).await.unwrap());

    // the allocations of the asset in `snap`, on the outputs of `txid` when given
    let allocations = |snap: &[Unspent], txid: Option<&str>| -> (Vec<String>, Vec<Outpoint>) {
        let mut assignments = vec![];
        let mut outpoints = vec![];
        for u in snap {
            if txid.is_some_and(|t| u.utxo.outpoint.txid != t) {
                continue;
            }
            let held: Vec<&RgbAllocation> = u
                .rgb_allocations
                .iter()
                .filter(|al| al.asset_id.as_deref() == Some(asset.as_str()))
                .collect();
            if !held.is_empty() {
                outpoints.push(u.utxo.outpoint.clone());
            }
            assignments.extend(held.iter().map(|al| format!("{:?}", al.assignment)));
        }
        assignments.sort();
        (assignments, outpoints)
    };

    let transfers = a
        .list_transfers(AssetFilter::Id(asset.clone()), TransferScope::All)
        .unwrap();
    assert_eq!(transfers.len(), 5);
    let inflation_tx = a
        .bdk_wallet
        .get_tx(Txid::from_str(&infl_txid).unwrap())
        .unwrap()
        .tx_node
        .tx
        .clone();
    let infl_receive = Outpoint {
        txid: infl_txid.clone(),
        vout: 1,
    };
    let expected = [
        (TransferKind::Issuance, None, None),
        (
            TransferKind::Send,
            Some(send_txid.clone()),
            Some(Assignment::Fungible(10)),
        ),
        (
            TransferKind::Inflation,
            Some(infl_txid.clone()),
            Some(Assignment::Fungible(20)),
        ),
        (
            TransferKind::Burn,
            Some(burn.txid.clone()),
            Some(Assignment::Fungible(5)),
        ),
        (
            TransferKind::Link,
            Some(link_txid.clone()),
            Some(Assignment::LinkRight),
        ),
    ];
    for (k, (t, (kind, txid, requested))) in transfers.iter().zip(expected).enumerate() {
        let name = format!("{kind:?}");
        assert_eq!(t.kind, kind);
        assert_eq!(t.status, TransferStatus::Settled, "{name}");
        assert_eq!(t.txid, txid, "{name}");
        assert_eq!(t.requested_assignment, requested, "{name}");
        let (recipient_id, receive_utxo) = match kind {
            TransferKind::Send => (Some(receive.recipient_id.clone()), None),
            TransferKind::Inflation => (
                Some(recipient_id_from_script_buf(
                    inflation_tx.output[1].script_pubkey.clone(),
                    BitcoinNetwork::Regtest,
                )),
                Some(infl_receive.clone()),
            ),
            _ => (None, None),
        };
        assert_eq!(t.recipient_id, recipient_id, "{name}");
        assert_eq!(t.receive_utxo, receive_utxo, "{name}");
        assert_eq!(
            t.expiration_timestamp.is_some(),
            kind == TransferKind::Send,
            "{name}"
        );
        assert_eq!(t.invoice_string, None, "{name}");
        let endpoints_ok = if kind == TransferKind::Send {
            let endpoint = TransportEndpoint::new(transport_endpoint(PROXY_URL)).unwrap();
            t.transport_endpoints.len() == 1
                && t.transport_endpoints[0].endpoint == endpoint.endpoint
                && t.transport_endpoints[0].transport_type == endpoint.transport_type
                && t.transport_endpoints[0].used
        } else {
            t.transport_endpoints.is_empty()
        };
        assert!(endpoints_ok, "{name}: {:?}", t.transport_endpoints);
        assert_eq!(t.psbt.is_some(), kind != TransferKind::Issuance, "{name}");
        let (assignments, outpoints) = allocations(&snaps[k], txid.as_deref());
        let mut listed: Vec<String> = t.assignments.iter().map(|x| format!("{x:?}")).collect();
        listed.sort();
        assert_eq!(listed, assignments, "{name}");
        let change: HashSet<Outpoint> = match kind {
            TransferKind::Issuance => HashSet::new(),
            TransferKind::Inflation => outpoints
                .into_iter()
                .filter(|o| *o != infl_receive)
                .collect(),
            _ => outpoints.into_iter().collect(),
        };
        assert_eq!(t.change_utxos.len(), change.len(), "{name}");
        assert_eq!(
            t.change_utxos.iter().cloned().collect::<HashSet<_>>(),
            change,
            "{name}"
        );
        if k > 0 {
            let prev = &transfers[k - 1];
            assert!(
                t.idx > prev.idx && t.created_at >= prev.created_at,
                "{name}"
            );
        }
        assert!(t.updated_at >= t.created_at, "{name}");
    }

    let b_transfers = b
        .list_transfers(AssetFilter::Id(asset.clone()), TransferScope::All)
        .unwrap();
    let b_utxos: Vec<Outpoint> = b
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .into_iter()
        .filter(|u| {
            u.rgb_allocations
                .iter()
                .any(|al| al.asset_id.as_deref() == Some(asset.as_str()))
        })
        .map(|u| u.utxo.outpoint)
        .collect();
    let endpoint = TransportEndpoint::new(transport_endpoint(PROXY_URL)).unwrap();
    let b_ok = matches!(b_transfers.as_slice(), [t] if t.kind == TransferKind::ReceiveBlind
        && t.status == TransferStatus::Settled
        && t.txid.as_deref() == Some(send_txid.as_str())
        && t.recipient_id.as_deref() == Some(receive.recipient_id.as_str())
        && t.requested_assignment == Some(Assignment::Any)
        && t.assignments == vec![Assignment::Fungible(10)]
        && b_utxos.len() == 1
        && t.receive_utxo.as_ref() == b_utxos.first()
        && t.change_utxos.is_empty()
        && t.invoice_string.as_deref() == Some(receive.invoice.as_str())
        && t.expiration_timestamp == Some(receive.expiration_timestamp)
        && t.transport_endpoints.len() == 1
        && t.transport_endpoints[0].endpoint == endpoint.endpoint
        && t.transport_endpoints[0].transport_type == endpoint.transport_type
        && t.transport_endpoints[0].used);
    assert!(b_ok, "b transfers {b_transfers:#?}");

    for (w, name, rgb_txids) in [
        (
            &mut a,
            "a",
            vec![
                link_txid.clone(),
                burn.txid.clone(),
                infl_txid.clone(),
                send_txid.clone(),
            ],
        ),
        // the TX of a blind receive pays no script of the receiver
        // so the receiver does not list it
        (&mut b, "b", vec![]),
    ] {
        let txs = w.list_transactions(None, true).await.unwrap();
        let heights: Vec<Option<u32>> = txs
            .iter()
            .map(|t| t.confirmation_time.as_ref().map(|c| c.height))
            .collect();
        let ordered = heights.windows(2).all(|p| match (p[0], p[1]) {
            (Some(h0), Some(h1)) => h0 >= h1,
            (Some(_), None) => false,
            _ => true,
        });
        assert!(ordered, "{name}: order {heights:?}");
        let listed: Vec<String> = txs
            .iter()
            .filter(|t| matches!(t.transaction_type, TransactionType::RgbSend))
            .map(|t| t.txid.clone())
            .collect();
        assert_eq!(listed, rgb_txids, "{name}");
        let unique: HashSet<&String> = txs.iter().map(|t| &t.txid).collect();
        assert_eq!(unique.len(), txs.len(), "{name}: repeated TX");
    }
}
