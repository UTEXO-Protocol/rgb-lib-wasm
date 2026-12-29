use wasm_bindgen_test::*;

use super::offline::MOCK_MAX_UTXO_ASSET_ALLOCATIONS;
use super::test_bfa::utils::*;
use super::test_bfa::*;
use super::test_send::{
    ResetMocks, begin_map, consignment as saved_consignment, esplora_config, inspect_schema_rules,
    invoice, issue, proven, witness_ord, witness_ords,
};
use crate::database::memory_db::{ActiveValue, DbAssetActMod};
use crate::no_wallet::inspect_fascia;
use crate::no_wallet::inspection::tests::{conceal_split, tampered_fascia};
use crate::utils::INDEXER_SYNCS;
use crate::wallet::offline::test_wallet::assert_no_partial_change;
use crate::wallet::online::assert_abort_restores;
use crate::wallet::{
    AssetFilter, Online, Outpoint, Recipient, RejectedAllocation, SinglesigKeys, Transfer,
    TransferScope, Wallet, WalletData,
};
use crate::{
    AssetSchema, Assignment, AssignmentsCollection, BitcoinNetwork, Encryption, Error, Fascia,
    FileContent, OS_ASSET, OS_INFLATION, ReceiveAmountPolicy, RgbTransfer, TS_BURN, TransferKind,
    TransferStatus, TypeOfTransition,
    no_wallet::{ValidationOptions, validate_consignment},
};
use amplify::confinement::{Confined, U32};
use bdk_wallet::bitcoin::psbt::{Input as PsbtInput, Psbt};
use bdk_wallet::bitcoin::{OutPoint, TxIn};
use rgbstd::{KnownTransition, Opout, schema::TransitionType};
use schemata::{TS_TRANSFER, TS_TRANSFER_INFLATION};
use std::collections::{BTreeSet, HashMap};
use std::str::FromStr;
use strict_encoding::{StrictDeserialize, StrictSerialize};

fn reason() -> String {
    "ab".repeat(32)
}

/// Mine and refresh up to three times, until no transfer is pending.
pub(super) async fn mine_and_refresh(wallet: &mut Wallet, online: &Online) {
    for _ in 0..3 {
        mine_blocks(1).await;
        wait_for_esplora_sync().await;
        wallet.full_sync(online.clone()).await.unwrap();
        wallet
            .refresh(online.clone(), None, vec![], false)
            .await
            .unwrap();
        if none_pending(wallet) {
            break;
        }
    }
}

fn balance(wallet: &Wallet, asset_id: &str) -> (u64, u64, u64) {
    let b = wallet.get_asset_balance(asset_id.to_string()).unwrap();
    (b.settled, b.future, b.spendable)
}

pub(super) fn transfer(wallet: &Wallet, asset_id: &str, batch_transfer_idx: i32) -> Transfer {
    wallet
        .list_transfers(AssetFilter::Id(asset_id.to_string()), TransferScope::All)
        .unwrap()
        .into_iter()
        .find(|t| t.batch_transfer_idx == batch_transfer_idx)
        .unwrap()
}

fn burns(wallet: &Wallet, asset_id: &str) -> Vec<(TransferKind, Option<String>)> {
    wallet
        .list_transfers(AssetFilter::Id(asset_id.to_string()), TransferScope::All)
        .unwrap()
        .into_iter()
        .filter(|t| t.kind == TransferKind::Burn)
        .map(|t| (t.kind, t.burn_reason))
        .collect()
}

/// The known transitions of the bundle of `txid` in `consignment`.
pub(super) fn known_transitions<'c>(
    consignment: &'c RgbTransfer,
    txid: &str,
) -> Vec<&'c KnownTransition> {
    consignment
        .bundles
        .iter()
        .find(|wb| wb.tx.compute_txid().to_string() == txid)
        .unwrap()
        .bundle
        .known_transitions
        .iter()
        .collect()
}

/// Check that the burn of `txid` spends only the split of a transfer in its bundle.
fn assert_burn_split(consignment: &RgbTransfer, txid: &str) {
    let transitions = known_transitions(consignment, txid);
    let of_type = |ty: TransitionType| {
        transitions
            .iter()
            .filter(|kt| kt.transition.transition_type == ty)
            .collect::<Vec<_>>()
    };
    let (burns, transfers) = (of_type(TS_BURN), of_type(TS_TRANSFER));
    assert_eq!((burns.len(), transfers.len()), (1, 1));
    assert!(
        burns[0]
            .transition
            .inputs
            .iter()
            .all(|i| i.op == transfers[0].opid)
    );
    assert_eq!(consignment.terminal_ops(), BTreeSet::from([burns[0].opid]));
}

pub(super) async fn assignments(wallet: &mut Wallet, asset_id: &str) -> Vec<Assignment> {
    wallet
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .into_iter()
        .flat_map(|u| u.rgb_allocations)
        .filter(|a| a.asset_id.as_deref() == Some(asset_id))
        .map(|a| a.assignment)
        .collect()
}

async fn ifa(
    wallet_utxos: u8,
    reject_list_url: Option<String>,
) -> (Wallet, Online, String, (WalletData, SinglesigKeys)) {
    let wd = wallet_data(vec![AssetSchema::Nia, AssetSchema::Ifa]);
    let (wallet, online) = funded_wallet(wd.clone(), wallet_utxos).await;
    let asset = wallet
        .issue_asset_ifa(
            Some(s("IFA")),
            s("Inflatable"),
            0,
            vec![600, 400],
            vec![100],
            reject_list_url,
            false,
            None,
            false,
        )
        .unwrap();
    (wallet, online, asset.asset_id, wd)
}

#[wasm_bindgen_test]
async fn ifa_no_ticker_sent() {
    let (mut a, a_online) =
        funded_wallet(wallet_data(vec![AssetSchema::Nia, AssetSchema::Ifa]), 3).await;
    let (mut b, b_online) = funded_wallet(wallet_data(vec![AssetSchema::Ifa]), 1).await;
    let asset_id = a
        .issue_asset_ifa(
            None,
            s("Inflatable"),
            0,
            vec![600],
            vec![],
            None,
            false,
            None,
            false,
        )
        .unwrap()
        .asset_id;

    send_and_settle(&mut a, &a_online, &mut b, &b_online, &asset_id, 100).await;
    for (wallet, units) in [(&a, 500), (&b, 100)] {
        let balance = wallet.get_asset_balance(asset_id.clone()).unwrap();
        assert_eq!((balance.settled, balance.spendable), (units, units));
        let ifa = wallet.list_assets(vec![]).unwrap().ifa.unwrap().remove(0);
        assert_eq!(ifa.ticker, None);
        let metadata = wallet.get_asset_metadata(asset_id.clone()).unwrap();
        assert_eq!(metadata.ticker, None);
    }
}

#[wasm_bindgen_test]
async fn ifa_burn_with_and_without_reason_settles() {
    let url = format!("{REGTEST_HELPER_URL}/reject-list/test/burn");
    serve_reject_list(&url, "");
    let (mut wallet, online, asset_id, (wd, keys)) = ifa(5, Some(url.clone())).await;

    // a burn only the rejected allocation could cover fails
    let rejected = opouts_holding(&mut wallet, &asset_id, &Assignment::Fungible(600))
        .await
        .concat();
    assert_eq!(rejected.len(), 1);
    serve_reject_list(&url, &rejected[0].to_string());
    let result = wallet
        .burn(online.clone(), asset_id.clone(), 401, Some(reason()), 1, 1)
        .await;
    assert!(
        matches!(result, Err(Error::InsufficientAssignments { asset_id: ref id, .. }) if id == &asset_id),
        "{result:?}"
    );

    // one-step burn with a reason, which leaves the rejected allocation out
    let res = wallet
        .burn(online.clone(), asset_id.clone(), 150, Some(reason()), 1, 1)
        .await
        .unwrap();
    mine_and_refresh(&mut wallet, &online).await;
    assert_eq!(balance(&wallet, &asset_id), (850, 850, 850));
    let burned = transfer(&wallet, &asset_id, res.batch_transfer_idx);
    assert_eq!(burned.kind, TransferKind::Burn);
    assert_eq!(burned.status, TransferStatus::Settled);
    assert_eq!(burned.burn_reason, Some(reason()));
    assert_eq!(burned.requested_assignment, Some(Assignment::Fungible(150)));
    assert_eq!(burned.assignments, vec![Assignment::Fungible(250)]);
    assert_eq!(burned.recipient_id, None);
    assert_eq!(burned.change_utxos.len(), 1);
    // the stored PSBT is the unsigned PSBT of this burn
    let unsigned = Psbt::deserialize(burned.psbt.as_ref().unwrap()).unwrap();
    assert_eq!(unsigned.unsigned_tx.compute_txid().to_string(), res.txid);
    assert!(
        unsigned
            .inputs
            .iter()
            .all(|i| i.final_script_witness.is_none())
    );
    let held = assignments(&mut wallet, &asset_id).await;
    assert!(held.contains(&Assignment::Fungible(600)) && held.contains(&Assignment::Fungible(250)));
    serve_reject_list(&url, "");

    // the kept consignment proves the burn with the signed transaction
    let first_burn = burned.idx;
    let bytes = wallet.get_consignment(first_burn).unwrap().unwrap();
    let validation = validate_consignment(
        &bytes,
        &esplora_config(),
        &HashMap::new(),
        None,
        &ValidationOptions {
            bitcoin_network: BitcoinNetwork::Regtest,
            offchain_txid: Some(res.txid.clone()),
            expected_asset_id: None,
            inspect: None,
        },
    )
    .await
    .unwrap();
    assert!(
        validation
            .witnesses
            .iter()
            .any(|w| w.txid == res.txid && w.from_consignment)
    );
    let consignment = RgbTransfer::load(&bytes[..]).unwrap();
    assert_burn_split(&consignment, &res.txid);
    let witness_bundle = consignment
        .bundles
        .iter()
        .find(|wb| wb.tx.compute_txid().to_string() == res.txid)
        .unwrap();
    assert!(
        witness_bundle
            .tx
            .input
            .iter()
            .all(|i| !i.witness.is_empty())
    );
    assert!(bytes.windows(32).any(|w| w == [0xab; 32]));
    let unspents = wallet.list_unspents(None, false, true).await.unwrap();
    assert!(
        unspents
            .iter()
            .flat_map(|u| &u.rgb_allocations)
            .all(|a| a.assignment != Assignment::Fungible(0))
    );

    // begin without dry run, then end
    let begin = wallet
        .burn_begin(online.clone(), asset_id.clone(), 700, None, 1, 1, false)
        .await
        .unwrap();
    let idx = begin.batch_transfer_idx.unwrap();
    // refresh skips the initiated burn and its inputs are not spendable
    wallet
        .refresh(online.clone(), None, vec![], false)
        .await
        .unwrap();
    assert_eq!(
        transfer(&wallet, &asset_id, idx).status,
        TransferStatus::Initiated
    );
    assert!(matches!(
        wallet
            .burn_begin(online.clone(), asset_id.clone(), 1, None, 1, 1, true)
            .await,
        Err(Error::InsufficientAssignments { .. })
    ));
    assert_eq!(begin.details.burn_reason, None);
    let psbt = Psbt::from_str(&begin.psbt).unwrap();
    // a begun burn has no consignment yet
    assert_eq!(
        wallet.get_consignment(transfer(&wallet, &asset_id, idx).idx),
        Ok(None)
    );
    // a burn has no recipient and no output other than the OP_RETURN and the BTC change
    let artifacts = &wallet.transfer_artifacts[&psbt.unsigned_tx.compute_txid().to_string()];
    let change_vout =
        serde_json::to_value(artifacts.batch_info.as_ref().unwrap()).unwrap()["btc_change"]["vout"]
            .as_u64();
    for (vout, output) in psbt.unsigned_tx.output.iter().enumerate() {
        assert!(
            output.script_pubkey.is_op_return() || Some(vout as u64) == change_vout,
            "a burn pays a new address"
        );
    }
    assert_eq!(
        serde_json::to_value(&artifacts.asset_infos[&asset_id]).unwrap()["recipients"],
        serde_json::json!([]),
        "a burn records a recipient"
    );
    let fascia = Fascia::from_strict_serialized::<U32>(
        Confined::try_from(begin.details.fascia.clone()).unwrap(),
    )
    .unwrap();
    assert_eq!(
        fascia.witness_id().to_string(),
        psbt.unsigned_tx.compute_txid().to_string()
    );
    let inspection = wallet
        .inspect_fascia(
            begin.psbt.clone(),
            &begin.details.fascia,
            Some(begin.details.entropy),
            u64::MAX,
            u32::MAX,
        )
        .unwrap();
    let mut types: Vec<_> = inspection.operations[0]
        .transitions
        .iter()
        .map(|t| t.r#type as u8)
        .collect();
    types.sort();
    assert_eq!(
        types,
        vec![
            TypeOfTransition::Transfer as u8,
            TypeOfTransition::Burn as u8
        ]
    );
    let types = inspect_schema_rules(
        &wallet,
        &begin.psbt,
        &begin.details.fascia,
        begin.details.entropy,
        &asset_id,
        AssetSchema::Ifa,
    );
    assert_eq!(
        types,
        vec![TypeOfTransition::Transfer, TypeOfTransition::Burn]
    );
    // the burn spends the outpoint of the split output, so only the change is ours
    let split = inspection.operations[0]
        .transitions
        .iter()
        .find(|t| t.r#type == TypeOfTransition::Transfer)
        .unwrap();
    let mut outputs: Vec<_> = split
        .outputs
        .iter()
        .map(|o| (o.assignment.clone(), o.is_ours))
        .collect();
    outputs.sort();
    assert_eq!(
        outputs,
        vec![
            (Assignment::Fungible(150), Some(true)),
            (Assignment::Fungible(700), Some(false)),
        ]
    );
    let spent = psbt.unsigned_tx.input[0].previous_output;
    let on_spent = split
        .outputs
        .iter()
        .find(|o| o.assignment == Assignment::Fungible(700))
        .unwrap();
    assert_eq!(
        (on_spent.txid.clone(), on_spent.vout),
        (Some(spent.txid.to_string()), Some(spent.vout))
    );
    let result = wallet.inspect_fascia(
        begin.psbt.clone(),
        &conceal_split(&begin.details.fascia),
        Some(begin.details.entropy),
        u64::MAX,
        u32::MAX,
    );
    assert!(
        matches!(&result, Err(Error::RgbInspection { details }) if details.contains("isn't assigned by the bundle")),
        "{result:?}"
    );
    // a wallet UTXO, not spent by the burn, holding the asset
    let unspent = wallet
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .into_iter()
        .find(|u| {
            u.rgb_allocations
                .iter()
                .any(|a| a.settled && a.asset_id.as_deref() == Some(&asset_id))
                && psbt
                    .unsigned_tx
                    .input
                    .iter()
                    .all(|i| i.previous_output != OutPoint::from(u.utxo.outpoint.clone()))
        })
        .unwrap();
    let outpoint = OutPoint::from(unspent.utxo.outpoint);
    let mut unspent_psbt = psbt.clone();
    unspent_psbt.unsigned_tx.input.push(TxIn {
        previous_output: outpoint,
        ..Default::default()
    });
    unspent_psbt.inputs.push(PsbtInput {
        witness_utxo: Some(wallet.bdk_wallet.get_utxo(outpoint).unwrap().txout),
        ..Default::default()
    });
    let mut unspent_fascia = fascia.clone();
    unspent_fascia.update_witness_tx(unspent_psbt.unsigned_tx.clone());
    let unspent_fascia = unspent_fascia
        .to_strict_serialized::<U32>()
        .unwrap()
        .release();
    // a fascia has to disclose every transition its bundles commit to
    let inspect_refused = |psbt: &str, fascia: &[u8], text: &str| {
        let result = wallet.inspect_fascia(
            psbt.to_string(),
            fascia,
            Some(begin.details.entropy),
            u64::MAX,
            u32::MAX,
        );
        assert!(
            matches!(&result, Err(Error::RgbInspection { details }) if details.contains(text)),
            "{result:?}"
        );
    };
    for dropped in fascia
        .bundles()
        .values()
        .next()
        .unwrap()
        .known_transitions
        .iter()
    {
        let opid = serde_json::to_value(dropped.opid).unwrap();
        let tampered = tampered_fascia(&begin.details.fascia, |json| {
            json["bundles"]
                .as_object_mut()
                .unwrap()
                .values_mut()
                .next()
                .unwrap()["knownTransitions"]
                .as_array_mut()
                .unwrap()
                .retain(|kt| kt["opid"] != opid);
        });
        let text = format!(
            "input {}, committed to transition {}, is not spent by a disclosed transition",
            dropped.transition.inputs().iter().next().unwrap(),
            dropped.opid
        );
        inspect_refused(&begin.psbt, &tampered, &text);
    }
    // the bundle must spend all the inputs of the asset in the stock
    inspect_refused(
        &unspent_psbt.to_string(),
        &unspent_fascia,
        "input(s) not declared in bundle",
    );
    let signed = wallet.sign_psbt(begin.psbt, None).unwrap();
    let ended = wallet.burn_end(online.clone(), signed).await.unwrap();
    assert_eq!(ended.batch_transfer_idx, idx);
    assert_eq!(ended.entropy, begin.details.entropy);
    // the second burn spends the change of the mined first burn and carries its proof
    let consignment = wallet
        .get_consignment(transfer(&wallet, &asset_id, idx).idx)
        .unwrap()
        .unwrap();
    assert!(proven(&RgbTransfer::load(&consignment[..]).unwrap())[&res.txid]);
    mine_and_refresh(&mut wallet, &online).await;
    let burned = transfer(&wallet, &asset_id, idx);
    assert_eq!(burned.status, TransferStatus::Settled);
    assert_eq!(burned.burn_reason, None);
    assert_eq!(balance(&wallet, &asset_id), (150, 150, 150));

    // a reload and a restore keep the burns
    wallet.flush().await.unwrap();
    drop(wallet);
    let wallet = Wallet::new(wd.clone(), keys.clone()).await.unwrap();
    let backup = wallet.backup("password").unwrap();
    let restored = restore_and_load(
        &backup,
        "password",
        &format!("{}-restored", wd.data_dir),
        &keys,
    )
    .await;
    let expected = vec![
        (TransferKind::Burn, Some(reason())),
        (TransferKind::Burn, None),
    ];
    assert_eq!(burns(&wallet, &asset_id), expected);
    assert_eq!(burns(&restored, &asset_id), expected);
    assert_eq!(balance(&restored, &asset_id), (150, 150, 150));
    for w in [&wallet, &restored] {
        assert_eq!(w.get_consignment(first_burn).unwrap(), Some(bytes.clone()));
    }
}

#[wasm_bindgen_test]
async fn bfa_burn_settles_and_keeps_send_receive() {
    let (mut a, a_online) = funded_wallet(wallet_data(vec![AssetSchema::Bfa]), 3).await;
    let (mut b, b_online) = funded_wallet(wallet_data(vec![AssetSchema::Bfa]), 1).await;
    let bridge = new_evm_address();
    let reject_list = new_evm_address();
    deploy_bridge(&bridge).await;
    deploy_reject_list(&reject_list, &[]).await;
    let (asset_id, _, lock_id) = bfa_with_units(
        Some(s("₿FA")),
        &mut a,
        &a_online,
        &bridge,
        Some(reject_list),
    )
    .await;

    let res = a
        .burn(a_online.clone(), asset_id.clone(), 30, Some(reason()), 1, 1)
        .await
        .unwrap();
    mine_and_refresh(&mut a, &a_online).await;
    assert_eq!(balance(&a, &asset_id), (70, 70, 70));
    let burned = transfer(&a, &asset_id, res.batch_transfer_idx);
    assert_eq!(burned.status, TransferStatus::Settled);
    assert_eq!(burned.burn_reason, Some(reason()));

    let bytes = &a.transfer_artifacts[&res.txid].consignment_bytes.borrow()[&asset_id].clone();
    assert_burn_split(&RgbTransfer::load(&bytes[..]).unwrap(), &res.txid);

    let begin = a
        .burn_begin(a_online.clone(), asset_id.clone(), 20, None, 1, 1, false)
        .await
        .unwrap();
    let begun = begin.batch_transfer_idx.unwrap();
    let signed = a.sign_psbt(begin.psbt, None).unwrap();
    let ended = a.burn_end(a_online.clone(), signed).await.unwrap();
    assert_eq!(ended.batch_transfer_idx, begun);
    // the second burn spends the change of the mined first burn and carries its proof
    assert!(proven(&saved_consignment(&a, &asset_id, &ended.txid))[&res.txid]);
    mine_and_refresh(&mut a, &a_online).await;
    assert_eq!(balance(&a, &asset_id), (50, 50, 50));
    assert_eq!(
        transfer(&a, &asset_id, ended.batch_transfer_idx).burn_reason,
        None
    );
    assert_eq!(mint_rights(&mut a, &asset_id).await, 1);

    record_lock(&bridge, &lock_id, 100, evm_block_number().await).await;
    finalize_evm().await;
    send(
        &mut a,
        &a_online,
        &mut b,
        &b_online,
        &asset_id,
        Assignment::Fungible(10),
    )
    .await;
    let statuses = settle_both(&mut a, &a_online, &mut b, &b_online).await;
    assert_eq!(statuses.last(), Some(&TransferStatus::Settled));
    assert_eq!(balance(&b, &asset_id), (10, 10, 10));
    assert_eq!(balance(&a, &asset_id), (40, 40, 40));
}

#[wasm_bindgen_test]
async fn burn_end_refuses_failed_ended_and_other_operations() {
    let (mut wallet, online, asset_id, _) = ifa(5, None).await;
    let before = balance(&wallet, &asset_id);

    // a failed burn
    let begin = wallet
        .burn_begin(online.clone(), asset_id.clone(), 700, None, 1, 1, false)
        .await
        .unwrap();
    let idx = begin.batch_transfer_idx.unwrap();
    let txid = Psbt::from_str(&begin.psbt)
        .unwrap()
        .unsigned_tx
        .compute_txid()
        .to_string();
    assert!(
        wallet
            .fail_transfers(online.clone(), Some(idx), false, false)
            .await
            .unwrap()
    );
    assert_eq!(balance(&wallet, &asset_id), before);
    let signed = wallet.sign_psbt(begin.psbt, None).unwrap();
    assert!(matches!(
        wallet.burn_end(online.clone(), signed).await,
        Err(Error::CannotEndTransfer { .. })
    ));
    // run all three rounds: nothing may broadcast the failed burn later
    for _ in 0..3 {
        mine_blocks(1).await;
        wallet.full_sync(online.clone()).await.unwrap();
        wallet
            .refresh(online.clone(), None, vec![], false)
            .await
            .unwrap();
    }
    assert_eq!(
        transfer(&wallet, &asset_id, idx).status,
        TransferStatus::Failed
    );
    assert_eq!(
        wallet.indexer().get_tx_confirmations(&txid).await.unwrap(),
        None
    );

    // a burn PSBT in the end method of another operation
    let begin = wallet
        .burn_begin(online.clone(), asset_id.clone(), 100, None, 1, 1, false)
        .await
        .unwrap();
    let idx = begin.batch_transfer_idx.unwrap();
    let txid = Psbt::from_str(&begin.psbt)
        .unwrap()
        .unsigned_tx
        .compute_txid()
        .to_string();

    let signed = wallet.sign_psbt(begin.psbt.clone(), None).unwrap();
    let wrong = |r: &Result<(), Error>| matches!(r, Err(Error::WrongOperation { .. }));
    let results = [
        wallet
            .send_end(online.clone(), signed.clone())
            .await
            .map(|_| ()),
        wallet
            .inflate_end(online.clone(), signed.clone())
            .await
            .map(|_| ()),
        wallet
            .create_utxos_end(online.clone(), signed.clone())
            .await
            .map(|_| ()),
        wallet
            .drain_to_end(online.clone(), signed.clone())
            .await
            .map(|_| ()),
        wallet
            .send_btc_end(online.clone(), signed.clone())
            .await
            .map(|_| ()),
        wallet
            .mint_end(online.clone(), signed.clone())
            .await
            .map(|_| ()),
    ];
    assert!(results.iter().all(wrong), "{results:?}");

    // a failed broadcast keeps the burn to end again
    assert!(wallet.burn_end(online.clone(), begin.psbt).await.is_err());
    assert_eq!(
        transfer(&wallet, &asset_id, idx).status,
        TransferStatus::Initiated
    );
    assert!(wallet.transfer_artifacts[&txid].fascia.is_some());
    wallet
        .burn_end(online.clone(), signed.clone())
        .await
        .unwrap();

    // an ended burn
    assert!(matches!(
        wallet.burn_end(online.clone(), signed.clone()).await,
        Err(Error::CannotEndTransfer { .. })
    ));
    assert!(wrong(
        &wallet
            .create_utxos_end(online.clone(), signed.clone())
            .await
            .map(|_| ())
    ));

    // an inflate PSBT in burn_end
    let unsigned = wallet
        .inflate_begin(online.clone(), asset_id.clone(), vec![50], 1, 1, false)
        .await
        .unwrap()
        .psbt;
    let inflate = wallet.sign_psbt(unsigned, None).unwrap();
    assert!(wrong(
        &wallet
            .burn_end(online.clone(), inflate.clone())
            .await
            .map(|_| ())
    ));
    wallet.inflate_end(online.clone(), inflate).await.unwrap();

    // a burn of another wallet
    let (other_wd, other_keys) = wallet_data(vec![AssetSchema::Ifa]);
    let mut other = Wallet::new(other_wd, other_keys).await.unwrap();
    let other_online = other.go_online(go_online_options(false)).await.unwrap();
    assert!(matches!(
        other.burn_end(other_online, signed).await,
        Err(Error::UnknownTransfer { .. })
    ));
}

#[wasm_bindgen_test]
async fn burn_end_refuses_deleted_burn() {
    // the burn spends the two UTXOs of the 600 and 400 units. Failing the burn releases their
    // reservations and deletion removes only the burn's colorings, so the UTXOs keep their IFA
    // allocations. The next issuance takes one of them.
    let (mut wallet, online, asset_id, _) = ifa(3, None).await;
    let begin = wallet
        .burn_begin(online.clone(), asset_id.clone(), 700, None, 1, 1, false)
        .await
        .unwrap();
    let idx = begin.batch_transfer_idx.unwrap();
    let signed = wallet.sign_psbt(begin.psbt, None).unwrap();
    let tx = Psbt::from_str(&signed).unwrap().extract_tx().unwrap();
    let txid = tx.compute_txid().to_string();
    let inputs: Vec<Outpoint> = tx.input.iter().map(|i| i.previous_output.into()).collect();
    assert!(
        wallet
            .fail_transfers(online.clone(), Some(idx), false, false)
            .await
            .unwrap()
    );
    assert!(wallet.delete_transfers(Some(idx), false).unwrap());

    let other = wallet
        .issue_asset_ifa(
            Some(s("OTH")),
            s("Other"),
            0,
            vec![75],
            vec![],
            None,
            false,
            None,
            false,
        )
        .unwrap()
        .asset_id;
    let unspents = wallet.list_unspents(None, false, true).await.unwrap();
    assert!(unspents.iter().any(|u| {
        inputs.contains(&u.utxo.outpoint)
            && u.rgb_allocations
                .iter()
                .any(|a| a.asset_id.as_deref() == Some(&other))
    }));

    assert!(matches!(
        wallet.burn_end(online.clone(), signed).await,
        Err(Error::UnknownTransfer { txid: t }) if t == txid
    ));
    assert!(wallet.broadcast_txs.is_empty());
    assert_eq!(
        wallet.indexer().get_tx_confirmations(&txid).await.unwrap(),
        None
    );
    assert_eq!(balance(&wallet, &other), (75, 75, 75));
}

#[wasm_bindgen_test]
async fn burn_begin_reserves_inputs_until_end_or_fail() {
    let (mut wallet, online, asset_id, _) = ifa(5, None).await;
    let inputs = |psbt: &str| -> Vec<Outpoint> {
        Psbt::from_str(psbt)
            .unwrap()
            .unsigned_tx
            .input
            .iter()
            .map(|i| i.previous_output.into())
            .collect()
    };

    // a dry run reserves nothing
    wallet
        .burn_begin(online.clone(), asset_id.clone(), 100, None, 1, 1, true)
        .await
        .unwrap();
    assert!(wallet.get_reserved_outpoints().unwrap().is_empty());

    // a failed burn releases its inputs
    let begin = wallet
        .burn_begin(online.clone(), asset_id.clone(), 100, None, 1, 1, false)
        .await
        .unwrap();
    let reserved = wallet.get_reserved_outpoints().unwrap();
    assert!(inputs(&begin.psbt).iter().all(|i| reserved.contains(i)));
    wallet
        .fail_transfers(
            online.clone(),
            Some(begin.batch_transfer_idx.unwrap()),
            false,
            false,
        )
        .await
        .unwrap();
    assert!(wallet.get_reserved_outpoints().unwrap().is_empty());

    // an ended burn releases its inputs
    let begin = wallet
        .burn_begin(online.clone(), asset_id.clone(), 100, None, 1, 1, false)
        .await
        .unwrap();
    let reserved = wallet.get_reserved_outpoints().unwrap();
    assert!(inputs(&begin.psbt).iter().all(|i| reserved.contains(i)));
    let signed = wallet.sign_psbt(begin.psbt, None).unwrap();
    wallet.burn_end(online.clone(), signed).await.unwrap();
    assert!(wallet.get_reserved_outpoints().unwrap().is_empty());
}

/// A rejected opout makes a burn consignment invalid: the input of a full burn, the burned part of
/// a split, or a common ancestor of both. The burns themselves settle.
#[wasm_bindgen_test]
async fn ifa_reject_list_burn() {
    let url = format!("{REGTEST_HELPER_URL}/reject-list/test/burn-ancestor");
    serve_reject_list(&url, "");
    let schemas = || wallet_data(vec![AssetSchema::Nia, AssetSchema::Ifa]);
    let (mut issuer, issuer_online) = funded_wallet(schemas(), 5).await;
    let (mut a, a_online) = funded_wallet(schemas(), 5).await;
    let (mut b, b_online) = funded_wallet(schemas(), 5).await;
    let asset_id = issuer
        .issue_asset_ifa(
            Some(s("IFA")),
            s("Inflatable"),
            0,
            vec![1000],
            vec![],
            Some(url.clone()),
            false,
            None,
            false,
        )
        .unwrap()
        .asset_id;
    // the single issuance allocation is an ancestor of both parties' allocations
    let issuance_opout = opouts_holding(&mut issuer, &asset_id, &Assignment::Fungible(1000))
        .await
        .concat()[0];
    for (party, online) in [(&mut a, &a_online), (&mut b, &b_online)] {
        send_and_settle(&mut issuer, &issuer_online, party, online, &asset_id, 60).await;
    }
    let opout_a = opouts_holding(&mut a, &asset_id, &Assignment::Fungible(60))
        .await
        .concat()[0];
    let opout_b = opouts_holding(&mut b, &asset_id, &Assignment::Fungible(60))
        .await
        .concat()[0];
    assert_ne!(opout_b, issuance_opout);

    // A burns its allocation in full, B burns part of its allocation
    let burn_a = a
        .burn(a_online.clone(), asset_id.clone(), 60, Some(reason()), 1, 1)
        .await
        .unwrap();
    let burn_b = b
        .burn(b_online.clone(), asset_id.clone(), 30, Some(reason()), 1, 1)
        .await
        .unwrap();
    mine_and_refresh(&mut a, &a_online).await;
    mine_and_refresh(&mut b, &b_online).await;
    let mut burns = vec![];
    for (w, res) in [(&a, &burn_a), (&b, &burn_b)] {
        let t = transfer(w, &asset_id, res.batch_transfer_idx);
        assert_eq!(t.status, TransferStatus::Settled);
        let bytes = w.get_consignment(t.idx).unwrap().unwrap();
        let consignment = RgbTransfer::load(&bytes[..]).unwrap();
        let burn_ops: Vec<_> = known_transitions(&consignment, &res.txid)
            .into_iter()
            .filter(|kt| kt.transition.transition_type == TS_BURN)
            .collect();
        assert_eq!(burn_ops.len(), 1);
        assert_eq!(
            consignment.terminal_ops(),
            BTreeSet::from([burn_ops[0].opid])
        );
        let inputs: Vec<_> = burn_ops[0].transition.inputs().into_iter().collect();
        burns.push((bytes, res.txid.clone(), consignment, inputs));
    }
    assert_eq!(burns[0].3, vec![opout_a]);
    // the burn of B spends the burned part of a split of its allocation
    assert_eq!(burns[1].3.len(), 1);
    let burned_b = burns[1].3[0];
    let split_b = known_transitions(&burns[1].2, &burns[1].1)
        .into_iter()
        .find(|kt| kt.opid == burned_b.op)
        .unwrap();
    assert_eq!(split_b.transition.transition_type, TS_TRANSFER);
    assert_eq!(
        split_b.transition.inputs().into_iter().collect::<Vec<_>>(),
        vec![opout_b]
    );
    assert_eq!(
        split_b
            .transition
            .assignments
            .get(&OS_ASSET)
            .unwrap()
            .len_u16(),
        2
    );

    let validate = async |i: usize| {
        validate_consignment(
            &burns[i].0,
            &esplora_config(),
            &HashMap::new(),
            None,
            &ValidationOptions {
                bitcoin_network: BitcoinNetwork::Regtest,
                offchain_txid: None,
                expected_asset_id: None,
                inspect: None,
            },
        )
        .await
        .err()
    };
    let rejected = |opout: Opout| {
        Some(Error::ConsignmentRejected {
            opouts: vec![opout.to_string()],
        })
    };
    assert_eq!(validate(0).await, None);
    assert_eq!(validate(1).await, None);

    // the reject list holds the allocation A burned
    serve_reject_list(&url, &opout_a.to_string());
    assert_eq!(validate(0).await, rejected(opout_a));
    assert_eq!(validate(1).await, None);

    // the reject list holds the issuance allocation: both histories are tainted, and each burn
    // reports its own input
    serve_reject_list(&url, &issuance_opout.to_string());
    assert_eq!(validate(0).await, rejected(opout_a));
    assert_eq!(validate(1).await, rejected(burned_b));
}

#[wasm_bindgen_test]
async fn ifa_send_moves_inflation_rights() {
    let url = format!("{REGTEST_HELPER_URL}/reject-list/test/send");
    serve_reject_list(&url, "");
    let (mut a, a_online, asset_id, _) = ifa(3, Some(url.clone())).await;
    let (mut b, b_online) =
        funded_wallet(wallet_data(vec![AssetSchema::Nia, AssetSchema::Ifa]), 3).await;
    let send_to_b = async |a: &mut Wallet, b: &mut Wallet, assignments: Vec<Assignment>| {
        let mut recipients = vec![];
        for assignment in assignments {
            let receive = blind_rcv(
                b,
                &b_online,
                None,
                Assignment::Any,
                default_rcv_expiration(),
                vec![transport_endpoint(PROXY_URL)],
            )
            .await
            .unwrap();
            recipients.push(Recipient {
                assignment: assignment.clone(),
                ..recipient(
                    &receive.recipient_id,
                    assignment.main_amount(),
                    None,
                    PROXY_URL,
                )
            });
        }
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
        inspect_schema_rules(
            a,
            &begin.psbt,
            &begin.details.fascia,
            begin.details.entropy,
            &asset_id,
            AssetSchema::Ifa,
        );
        let signed = a.sign_psbt(begin.psbt, None).unwrap();
        let txid = a.send_end(a_online.clone(), signed).await.unwrap().txid;
        let bytes = &a.transfer_artifacts[&txid].consignment_bytes.borrow()[&asset_id].clone();
        let consignment = RgbTransfer::load(&bytes[..]).unwrap();
        let mut types: Vec<_> = known_transitions(&consignment, &txid)
            .iter()
            .map(|kt| kt.transition.transition_type)
            .collect();
        types.sort();
        settle_both(a, &a_online, b, &b_online).await;
        (types, inspection)
    };

    // the transfer moves the asset, a transfer of inflation rights moves the rights
    let (types, _) = send_to_b(
        &mut a,
        &mut b,
        vec![Assignment::Fungible(66), Assignment::InflationRight(30)],
    )
    .await;
    assert_eq!(types, vec![TS_TRANSFER_INFLATION, TS_TRANSFER]);
    let b_assignments = assignments(&mut b, &asset_id).await;
    assert!(b_assignments.contains(&Assignment::Fungible(66)));
    assert!(b_assignments.contains(&Assignment::InflationRight(30)));
    assert_eq!(balance(&a, &asset_id).0, 934);
    assert!(
        assignments(&mut a, &asset_id)
            .await
            .contains(&Assignment::InflationRight(70))
    );

    let r70 = opouts_holding(&mut a, &asset_id, &Assignment::InflationRight(70))
        .await
        .concat()
        .into_iter()
        .find(|o| o.ty == OS_INFLATION)
        .unwrap();

    // a send of rights only has no main transfer
    let (types, inspection) = send_to_b(&mut a, &mut b, vec![Assignment::InflationRight(20)]).await;
    assert_eq!(types, vec![TS_TRANSFER_INFLATION]);
    assert_eq!(inspection.operations.len(), 1);
    // the rights share a UTXO with the asset, so the asset moves too
    let transitions = &inspection.operations[0].transitions;
    assert_eq!(transitions.len(), 2);
    let rights = transitions
        .iter()
        .find(|t| t.r#type == TypeOfTransition::TransferInflation)
        .unwrap();
    let inputs: Vec<_> = rights.inputs.iter().map(|i| i.assignment.clone()).collect();
    assert_eq!(inputs, vec![Some(Assignment::InflationRight(70))]);
    let mut outputs: Vec<_> = rights
        .outputs
        .iter()
        .map(|o| (o.assignment.clone(), o.is_ours))
        .collect();
    outputs.sort();
    assert_eq!(
        outputs,
        vec![
            (Assignment::InflationRight(20), Some(false)),
            (Assignment::InflationRight(50), Some(true)),
        ]
    );
    assert_eq!(balance(&a, &asset_id).0, 934);
    assert!(
        assignments(&mut b, &asset_id)
            .await
            .contains(&Assignment::InflationRight(20))
    );

    // a send that selects a rejected right retries with the other one and gets the list once
    let r20 = opouts_holding(&mut b, &asset_id, &Assignment::InflationRight(20))
        .await
        .concat();
    assert_eq!(r20.len(), 1);

    // a listed ancestor rejects only the right that comes from it
    let r20_unspent = b
        .list_unspents(None, true, true)
        .await
        .unwrap()
        .into_iter()
        .find(|u| {
            u.rgb_allocations
                .iter()
                .any(|a| a.assignment == Assignment::InflationRight(20))
        })
        .unwrap();
    let r20_rejected = vec![RejectedAllocation {
        outpoint: r20_unspent.utxo.outpoint,
        assignment: Assignment::InflationRight(20),
    }];
    let shielded = format!("{r70}\n!{}", r20[0]);
    for (list, expected) in [
        (r70.to_string(), r20_rejected),
        (s(""), vec![]),
        (shielded, vec![]),
    ] {
        serve_reject_list(&url, &list);
        let rejected = b
            .list_rejected_allocations(b_online.clone(), asset_id.clone())
            .await
            .unwrap();
        assert_eq!(rejected, expected, "{list}");
    }
    // a list that cannot be read is an error
    serve_reject_list(&url, &"a".repeat(7_900_001));
    assert!(matches!(
        b.list_rejected_allocations(b_online.clone(), asset_id.clone())
            .await,
        Err(Error::RejectListService { .. })
    ));

    serve_reject_list(&url, &r20[0].to_string());
    forget_reject_list_url(&a, &asset_id);
    forget_reject_list_url(&b, &asset_id);
    let fetches = reject_list_fetches(&url);
    let right = Assignment::InflationRight(10);
    send(&mut b, &b_online, &mut a, &a_online, &asset_id, right).await;
    assert_eq!(reject_list_fetches(&url) - fetches, 1);
    settle_both(&mut b, &b_online, &mut a, &a_online).await;
    // The recipient also reads the list from the genesis.
    assert_eq!(reject_list_fetches(&url) - fetches, 2);
    assert_eq!(inflation_rights(&mut b, &asset_id).await, vec![20, 20]);

    // One UTXO of C gets two settled receives, a pending receive and a pending change, all of 8.
    // A UTXO of 400 sat leaves no BTC change, so the RGB change goes to the other UTXO.
    let wd = wallet_data(vec![AssetSchema::Nia, AssetSchema::Ifa]);
    let (mut c, c_online) = funded_wallet_with(wd, 2, Some(400), 2, 1_000_000).await;
    let mut recipients = vec![];
    // the receives alternate between the two UTXOs
    for (amount, min_confirmations) in [(10, 1), (8, 1), (1, 1), (8, 1), (1, 1), (8, 6)] {
        let receive = c
            .blind_receive(
                Some(c_online.clone()),
                None,
                Assignment::Any,
                ReceiveAmountPolicy::Whatever,
                default_rcv_expiration(),
                vec![transport_endpoint(PROXY_URL)],
                min_confirmations,
                None,
                None,
            )
            .await
            .unwrap();
        register_receive(&receive, Encryption::Required);
        recipients.push(recipient(&receive.recipient_id, amount, None, PROXY_URL));
    }
    serve_reject_list(&url, "");
    a.send(
        a_online.clone(),
        HashMap::from([(asset_id.clone(), recipients)]),
        false,
        1,
        1,
        default_send_expiration(),
        Some(transport_endpoint(PROXY_URL)),
    )
    .await
    .unwrap();
    settle_both(&mut a, &a_online, &mut c, &c_online).await;
    let opouts = async |c: &mut Wallet, amount| {
        let amount = Assignment::Fungible(amount);
        let mut holding = opouts_holding(c, &asset_id, &amount).await;
        assert_eq!(holding.len(), 1);
        holding.remove(0)
    };
    let spent = opouts(&mut c, 10).await;
    let kept = opouts(&mut c, 8).await;
    assert_eq!((spent.len(), kept.len()), (3, 3));
    let four = Assignment::Fungible(4);
    send(&mut c, &c_online, &mut a, &a_online, &asset_id, four).await;
    // A gets the consignment, C broadcasts
    for (wallet, online) in [(&mut a, &a_online), (&mut c, &c_online)] {
        wallet
            .refresh(online.clone(), None, vec![], false)
            .await
            .unwrap();
    }
    assert_eq!(opouts(&mut c, 8).await.len(), 4);
    let listed = async |list: String| {
        serve_reject_list(&url, &list);
        c.list_rejected_allocations(c_online.clone(), asset_id.clone())
            .await
            .unwrap()
            .len()
    };
    // the ancestors of the change reject no settled allocation
    let spent: Vec<_> = spent.iter().map(|o| o.to_string()).collect();
    assert_eq!(listed(spent.join("\n")).await, 0);
    // each settled receive is listed, the pending one is not
    let mut counts = vec![];
    for opout in kept {
        counts.push(listed(opout.to_string()).await);
    }
    counts.sort();
    assert_eq!(counts, vec![0, 1, 1]);
}

#[wasm_bindgen_test]
async fn ifa_send_recipient_amount_overflow() {
    let (mut a, a_online, asset_ifa, _) = ifa(3, None).await;
    let asset_nia = issue(&a, vec![1000]);
    let (mut b, b_online) =
        funded_wallet(wallet_data(vec![AssetSchema::Nia, AssetSchema::Ifa]), 3).await;
    // out-of-band receives: the sender contacts no proxy
    let mut rids = vec![];
    for _ in 0..3 {
        rids.push(invoice(&mut b, &b_online, Assignment::Any, &[]).await);
    }
    let rcp = |rid: &str, assignment: Assignment| Recipient {
        assignment,
        transport_endpoints: vec![],
        ..recipient(rid, 0, None, PROXY_URL)
    };

    for (first, second, overflow) in [
        (
            Assignment::Fungible(u64::MAX),
            Assignment::Fungible(1),
            true,
        ),
        (
            Assignment::InflationRight(u64::MAX),
            Assignment::InflationRight(1),
            true,
        ),
        (
            Assignment::Fungible(u64::MAX),
            Assignment::InflationRight(1),
            true,
        ),
        // the total is per asset: u64::MAX of IFA and one unit of NIA reach input selection
        (
            Assignment::Fungible(u64::MAX - 1),
            Assignment::InflationRight(1),
            false,
        ),
    ] {
        let map = HashMap::from([
            (
                asset_ifa.clone(),
                vec![rcp(&rids[0], first), rcp(&rids[1], second)],
            ),
            (
                asset_nia.clone(),
                vec![rcp(&rids[2], Assignment::Fungible(1))],
            ),
        ]);
        let begin = begin_map(&mut a, &a_online, map.clone(), false).await;
        let exp = default_send_expiration();
        let send = a.send(a_online.clone(), map, false, 1, 1, exp, None).await;
        for result in [begin.map(|_| ()), send.map(|_| ())] {
            match result {
                Err(Error::InvalidRecipientData { details }) if overflow => {
                    assert_eq!(details, "total recipient amount exceeds u64::MAX")
                }
                Err(Error::InsufficientAssignments { asset_id, .. }) if !overflow => {
                    assert_eq!(asset_id, asset_ifa)
                }
                r => panic!("overflow {overflow}: {r:?}"),
            }
        }
    }
}

// Erase the reject list URL from the DB. Only the genesis has it.
fn forget_reject_list_url(wallet: &Wallet, asset_id: &str) {
    let mut asset: DbAssetActMod = wallet
        .database
        .check_asset_exists(asset_id.to_string())
        .unwrap()
        .into();
    asset.reject_list = ActiveValue::Set(None);
    wallet.database.update_asset(&mut asset).unwrap();
}

async fn inflation_rights(wallet: &mut Wallet, asset_id: &str) -> Vec<u64> {
    let mut rights: Vec<u64> = assignments(wallet, asset_id)
        .await
        .into_iter()
        .filter_map(|a| match a {
            Assignment::InflationRight(amount) => Some(amount),
            _ => None,
        })
        .collect();
    rights.sort();
    rights
}

pub(super) async fn inflate_and_settle(
    b: &mut Wallet,
    b_online: &Online,
    asset_id: &str,
    amount: u64,
) -> String {
    let ords = witness_ords(b);
    let unsigned = b
        .inflate_begin(
            b_online.clone(),
            asset_id.to_string(),
            vec![amount],
            1,
            1,
            false,
        )
        .await
        .unwrap()
        .psbt;
    // an inflation builds no consignment and enters the stock at its end
    let txid = Psbt::from_str(&unsigned)
        .unwrap()
        .unsigned_tx
        .compute_txid()
        .to_string();
    assert_eq!(witness_ords(b), ords);
    assert!(
        b.transfer_artifacts[&txid]
            .consignment_bytes
            .borrow()
            .is_empty()
    );
    let signed = b.sign_psbt(unsigned, None).unwrap();
    let res = b.inflate_end(b_online.clone(), signed).await.unwrap();
    assert!(witness_ord(b, &txid).is_some());
    mine_and_refresh(b, b_online).await;
    assert_eq!(
        transfer(b, asset_id, res.batch_transfer_idx).status,
        TransferStatus::Settled
    );
    txid
}

#[wasm_bindgen_test]
async fn ifa_inflate_reject_list() {
    let url = format!("{REGTEST_HELPER_URL}/reject-list/test/inflate");
    serve_reject_list(&url, "");
    let (mut a, a_online, asset_id, _) = ifa(3, Some(url.clone())).await;
    let (mut b, b_online) =
        funded_wallet(wallet_data(vec![AssetSchema::Nia, AssetSchema::Ifa]), 4).await;
    for amount in [60, 40] {
        let right = Assignment::InflationRight(amount);
        send(&mut a, &a_online, &mut b, &b_online, &asset_id, right).await;
        settle_both(&mut a, &a_online, &mut b, &b_online).await;
    }
    let r60 = opouts_holding(&mut b, &asset_id, &Assignment::InflationRight(60))
        .await
        .concat();
    let r40 = opouts_holding(&mut b, &asset_id, &Assignment::InflationRight(40))
        .await
        .concat();
    assert_eq!((r60.len(), r40.len()), (1, 1));

    // an inflation only the rejected right could cover fails
    serve_reject_list(&url, &r60[0].to_string());
    let result = b
        .inflate_begin(b_online.clone(), asset_id.clone(), vec![41], 1, 1, false)
        .await;
    assert!(
        matches!(result, Err(Error::InsufficientAssignments { asset_id: ref id, .. }) if id == &asset_id),
        "{result:?}"
    );

    // an inflation the allowed right covers spends it and leaves the rejected one out
    inflate_and_settle(&mut b, &b_online, &asset_id, 30).await;
    assert_eq!(inflation_rights(&mut b, &asset_id).await, vec![10, 60]);
    assert!(
        assignments(&mut b, &asset_id)
            .await
            .contains(&Assignment::Fungible(30))
    );

    // an inflation that selects a rejected right retries with the other one and gets the list once
    serve_reject_list(&url, &r40[0].to_string());
    let fetches = reject_list_fetches(&url);
    let ords = witness_ords(&b);
    inflate_and_settle(&mut b, &b_online, &asset_id, 5).await;
    assert_eq!(witness_ords(&b).len(), ords.len() + 1);
    assert_eq!(reject_list_fetches(&url) - fetches, 1);
    assert_eq!(inflation_rights(&mut b, &asset_id).await, vec![10, 55]);
    assert!(
        assignments(&mut b, &asset_id)
            .await
            .contains(&Assignment::Fungible(5))
    );

    // a right with a rejected allocation in its history is refused
    serve_reject_list(&url, &format!("{}\n{}", r60[0], r40[0]));
    let ords = witness_ords(&b);
    let result = b
        .inflate_begin(b_online.clone(), asset_id.clone(), vec![5], 1, 1, false)
        .await;
    assert!(
        matches!(result, Err(Error::InsufficientAssignments { asset_id: ref id, .. }) if id == &asset_id),
        "{result:?}"
    );
    assert_eq!(witness_ords(&b), ords);
}

#[wasm_bindgen_test]
async fn ifa_send_retry_keeps_only_final_artifacts() {
    let url = format!("{REGTEST_HELPER_URL}/reject-list/test/retry-artifacts");
    serve_reject_list(&url, "");
    let (mut a, a_online, first, _) = ifa(6, Some(url.clone())).await;
    let second = a
        .issue_asset_ifa(
            Some(s("IFB")),
            s("Inflatable B"),
            0,
            vec![600, 400],
            vec![100],
            Some(url.clone()),
            false,
            None,
            false,
        )
        .unwrap()
        .asset_id;
    // the send handles `later` last
    let later = first.clone().max(second.clone());
    let (mut b, b_online) =
        funded_wallet(wallet_data(vec![AssetSchema::Nia, AssetSchema::Ifa]), 4).await;
    let rid1 = invoice(&mut b, &b_online, Assignment::Any, &[PROXY_URL]).await;
    let rid2 = invoice(&mut b, &b_online, Assignment::Any, &[PROXY_URL]).await;
    let rejected_outpoint = a
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .into_iter()
        .find(|u| {
            u.rgb_allocations.iter().any(|al| {
                al.asset_id.as_deref() == Some(later.as_str())
                    && al.assignment == Assignment::Fungible(400)
            })
        })
        .unwrap()
        .utxo
        .outpoint
        .to_string();
    let rejected = opouts_holding(&mut a, &later, &Assignment::Fungible(400))
        .await
        .concat();
    assert_eq!(rejected.len(), 1);
    serve_reject_list(&url, &rejected[0].to_string());
    let keys_before: BTreeSet<String> = a.transfer_artifacts.keys().cloned().collect();

    let map = HashMap::from([
        (first, vec![recipient(&rid1, 50, None, PROXY_URL)]),
        (second, vec![recipient(&rid2, 50, None, PROXY_URL)]),
    ]);
    let psbt = begin_map(&mut a, &a_online, map, false).await.unwrap();
    let final_txid = Psbt::from_str(&psbt)
        .unwrap()
        .unsigned_tx
        .compute_txid()
        .to_string();
    let mut expected = keys_before;
    expected.insert(final_txid.clone());
    let keys: BTreeSet<String> = a.transfer_artifacts.keys().cloned().collect();
    assert_eq!(keys, expected);
    // the retry spends no rejected allocation of `later`
    let info = &a.transfer_artifacts[&final_txid].asset_infos[&later];
    let info = serde_json::to_value(info).unwrap();
    let spent = info["assignments_spent"].as_object().unwrap();
    assert!(!spent.is_empty());
    assert!(!spent.contains_key(&rejected_outpoint));
}

#[wasm_bindgen_test]
async fn ifa_reject_list_insufficient_assignments_near_maximum() {
    let (mut b, b_online) =
        funded_wallet(wallet_data(vec![AssetSchema::Nia, AssetSchema::Ifa]), 3).await;
    for (assignment, inflation, name) in [
        (
            Assignment::Fungible as fn(u64) -> Assignment,
            false,
            "near-max-fungible",
        ),
        (Assignment::InflationRight, true, "near-max-inflation"),
    ] {
        let url = format!("{REGTEST_HELPER_URL}/reject-list/test/{name}");
        serve_reject_list(&url, "");
        let (mut a, a_online) =
            funded_wallet(wallet_data(vec![AssetSchema::Nia, AssetSchema::Ifa]), 5).await;
        let amounts = vec![10, u64::MAX - 11];
        let (fungible, inflation_amounts) = if inflation {
            (vec![1], amounts)
        } else {
            (amounts, vec![1])
        };
        let asset_id = a
            .issue_asset_ifa(
                Some(s("IFA")),
                s("Inflatable"),
                0,
                fungible,
                inflation_amounts,
                Some(url.clone()),
                false,
                None,
                false,
            )
            .unwrap()
            .asset_id;
        let rejected = opouts_holding(&mut a, &asset_id, &assignment(10))
            .await
            .concat();
        assert_eq!(rejected.len(), 1);
        serve_reject_list(&url, &rejected[0].to_string());
        let rid = invoice(&mut b, &b_online, Assignment::Any, &[PROXY_URL]).await;
        let map = |amount: u64| {
            HashMap::from([(
                asset_id.clone(),
                vec![Recipient {
                    assignment: assignment(amount),
                    ..recipient(&rid, 0, None, PROXY_URL)
                }],
            )])
        };
        let available = AssignmentsCollection {
            fungible: if inflation { 1 } else { u64::MAX - 11 },
            inflation: if inflation { u64::MAX - 11 } else { 1 },
            ..Default::default()
        };
        let send = async |w: &mut Wallet, amount: u64| {
            w.send(
                a_online.clone(),
                map(amount),
                false,
                1,
                1,
                default_send_expiration(),
                Some(transport_endpoint(PROXY_URL)),
            )
            .await
            .map(|_| ())
        };
        // Adding the rejected 10 to u64::MAX - 5 overflows.
        let begin = begin_map(&mut a, &a_online, map(u64::MAX - 5), false)
            .await
            .map(|_| ());
        let sent = send(&mut a, u64::MAX - 5).await;
        for result in [begin, sent] {
            assert!(
                matches!(&result, Err(Error::InsufficientAssignments { asset_id: id, available: av })
                    if *id == asset_id && *av == available),
                "{result:?}"
            );
        }

        // The other holdings cover this amount, so the retry succeeds.
        a.send_begin(
            a_online.clone(),
            map(u64::MAX - 11),
            false,
            1,
            1,
            default_send_expiration(),
            Some(transport_endpoint(PROXY_URL)),
            None,
            true,
        )
        .await
        .unwrap();
        send(&mut a, u64::MAX - 11).await.unwrap();
    }
}

#[wasm_bindgen_test]
async fn ifa_reject_list_retry_skips_earlier_rejections() {
    let url = format!("{REGTEST_HELPER_URL}/reject-list/test/earlier-rejections");
    serve_reject_list(&url, "");
    let (mut a, a_online) =
        funded_wallet(wallet_data(vec![AssetSchema::Nia, AssetSchema::Ifa]), 6).await;
    let (mut b, b_online) =
        funded_wallet(wallet_data(vec![AssetSchema::Nia, AssetSchema::Ifa]), 1).await;
    let asset_id = a
        .issue_asset_ifa(
            Some(s("IFA")),
            s("Inflatable"),
            0,
            vec![5, 6, 10, 20],
            vec![1],
            Some(url.clone()),
            false,
            None,
            false,
        )
        .unwrap()
        .asset_id;
    let mut list = vec![];
    for amount in [10, 20] {
        let opouts = opouts_holding(&mut a, &asset_id, &Assignment::Fungible(amount))
            .await
            .concat();
        assert_eq!(opouts.len(), 1);
        list.push(opouts[0].to_string());
    }
    serve_reject_list(&url, &list.join("\n"));
    let rid = invoice(&mut b, &b_online, Assignment::Any, &[PROXY_URL]).await;
    let map = HashMap::from([(asset_id.clone(), vec![recipient(&rid, 12, None, PROXY_URL)])]);

    // This retry rejects the 20. The 10 rejected earlier does not count.
    let result = begin_map(&mut a, &a_online, map, false).await;
    let available = AssignmentsCollection {
        fungible: 11,
        inflation: 1,
        ..Default::default()
    };
    assert!(
        matches!(&result, Err(Error::InsufficientAssignments { asset_id: id, available: av })
            if *id == asset_id && *av == available),
        "{result:?}"
    );
}

#[wasm_bindgen_test]
async fn inflate_and_burn_are_atomic() {
    let (mut wallet, online, asset_id, _) = ifa(6, None).await;
    assert_no_partial_change(&mut wallet, "issue_asset_ifa", 0, async |w| {
        w.issue_asset_ifa(
            Some(s("IFA")),
            s("Inflatable"),
            0,
            vec![600, 400],
            vec![100],
            None,
            false,
            None,
            false,
        )
    })
    .await;

    assert_no_partial_change(&mut wallet, "inflate_begin", 0, async |w| {
        w.inflate_begin(online.clone(), asset_id.clone(), vec![50], 1, 1, false)
            .await
    })
    .await;
    let unsigned = assert_abort_restores(&mut wallet, "inflate_begin", async |w| {
        w.inflate_begin(online.clone(), asset_id.clone(), vec![50], 1, 1, false)
            .await
    })
    .await
    .psbt;
    let signed = wallet.sign_psbt(unsigned, None).unwrap();
    assert_no_partial_change(&mut wallet, "inflate_end", 1, async |w| {
        w.inflate_end(online.clone(), signed.clone()).await
    })
    .await;
    wallet.inflate_end(online.clone(), signed).await.unwrap();
    mine_and_refresh(&mut wallet, &online).await;

    assert_no_partial_change(&mut wallet, "burn_begin", 0, async |w| {
        w.burn_begin(online.clone(), asset_id.clone(), 10, None, 1, 1, false)
            .await
    })
    .await;
    let begin = assert_abort_restores(&mut wallet, "burn_begin", async |w| {
        w.burn_begin(online.clone(), asset_id.clone(), 10, None, 1, 1, false)
            .await
    })
    .await;
    let signed = wallet.sign_psbt(begin.psbt, None).unwrap();
    assert_no_partial_change(&mut wallet, "burn_end", 1, async |w| {
        w.burn_end(online.clone(), signed.clone()).await
    })
    .await;
    wallet.burn_end(online.clone(), signed).await.unwrap();
    mine_and_refresh(&mut wallet, &online).await;

    assert_no_partial_change(&mut wallet, "burn", 1, async |w| {
        w.burn(online.clone(), asset_id.clone(), 10, None, 1, 1)
            .await
    })
    .await;
}

// an operation moving two assets is inspected without a wallet with the schemas of none, of either
// and of both, and with a wrong one
#[wasm_bindgen_test]
async fn inspect_fascia_partial_schemas() {
    let (mut a, a_online, asset_ifa, _) = ifa(3, None).await;
    let asset_nia = a
        .issue_asset_nia(s("NIA"), s("Non inflatable"), 0, vec![1000])
        .unwrap()
        .asset_id;
    let (mut b, b_online) =
        funded_wallet(wallet_data(vec![AssetSchema::Nia, AssetSchema::Ifa]), 3).await;
    let mut recipient_for = async |assignment: Assignment| {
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
        Recipient {
            assignment: assignment.clone(),
            ..recipient(
                &receive.recipient_id,
                assignment.main_amount(),
                None,
                PROXY_URL,
            )
        }
    };
    // the NIA asset and the inflation rights of the IFA one, which the NIA schema does not define
    let recipients = HashMap::from([
        (
            asset_nia.clone(),
            vec![recipient_for(Assignment::Fungible(66)).await],
        ),
        (
            asset_ifa.clone(),
            vec![recipient_for(Assignment::InflationRight(30)).await],
        ),
    ]);
    let begin = a
        .send_begin(
            a_online.clone(),
            recipients,
            false,
            1,
            1,
            default_send_expiration(),
            Some(transport_endpoint(PROXY_URL)),
            None,
            true,
        )
        .await
        .unwrap();
    let entropy = begin.details.entropy;
    let inspect = |schemas: Option<&[(&str, AssetSchema)]>| {
        inspect_fascia(
            begin.psbt.clone(),
            &begin.details.fascia,
            Some(entropy),
            u64::MAX,
            u32::MAX,
            BitcoinNetwork::Regtest,
            schemas.map(|schemas| {
                schemas
                    .iter()
                    .map(|(asset_id, schema)| (asset_id.to_string(), *schema))
                    .collect()
            }),
        )
    };
    // the schema each asset was checked against
    let checked_schemas = |inspection: &crate::no_wallet::RgbInspection| {
        assert_eq!(inspection.operations.len(), 2);
        let checked = |asset_id: &str| {
            let mut operations = inspection
                .operations
                .iter()
                .filter(|o| o.asset_id == asset_id);
            let operation = operations.next().unwrap();
            assert!(operations.next().is_none());
            operation.checked_schema
        };
        (checked(&asset_nia), checked(&asset_ifa))
    };
    let nia = (asset_nia.as_str(), AssetSchema::Nia);
    let ifa = (asset_ifa.as_str(), AssetSchema::Ifa);

    // no schema: nothing is checked
    let unchecked = inspect(None).unwrap();
    assert_eq!(checked_schemas(&unchecked), (None, None));
    assert!(unchecked.has_unchecked_operations());

    // the schema of one asset: the other one is reported as not checked, and nothing else changes
    for (schemas, expected) in [
        (vec![nia], (Some(AssetSchema::Nia), None)),
        (vec![ifa], (None, Some(AssetSchema::Ifa))),
    ] {
        let partial = inspect(Some(&schemas)).unwrap();
        assert_eq!(checked_schemas(&partial), expected);
        assert!(partial.has_unchecked_operations());
        let mut cleared = partial;
        for operation in &mut cleared.operations {
            operation.checked_schema = None;
        }
        assert_eq!(cleared, unchecked);
    }

    // the schemas of both
    let both = inspect(Some(&[nia, ifa])).unwrap();
    assert_eq!(
        checked_schemas(&both),
        (Some(AssetSchema::Nia), Some(AssetSchema::Ifa))
    );
    assert!(!both.has_unchecked_operations());

    // a wrong schema is checked whether the one of the other asset is given or not: the NIA
    // schema does not define the inflation rights the transfer assigns
    let ifa_as_nia = (asset_ifa.as_str(), AssetSchema::Nia);
    for schemas in [vec![ifa_as_nia], vec![nia, ifa_as_nia]] {
        let result = inspect(Some(&schemas));
        let text = format!("bundle for contract {asset_ifa}: unknown assignment type: ");
        assert!(
            matches!(&result, Err(Error::RgbInspection { details }) if details.starts_with(&text)),
            "{result:?}"
        );
    }

    // the wallet knows the schemas of its assets and checks them all
    let wallet_inspection = a
        .inspect_fascia(
            begin.psbt.clone(),
            &begin.details.fascia,
            Some(entropy),
            u64::MAX,
            u32::MAX,
        )
        .unwrap();
    assert_eq!(
        checked_schemas(&wallet_inspection),
        (Some(AssetSchema::Nia), Some(AssetSchema::Ifa))
    );
    assert!(!wallet_inspection.has_unchecked_operations());
}

#[wasm_bindgen_test]
async fn inflate_begin_end() {
    let (mut wallet, online, asset_id, _) = ifa(5, None).await;
    let last_operation = |wallet: &Wallet| {
        wallet
            .database
            .get_backup_info()
            .unwrap()
            .map(|b| b.last_operation_timestamp)
    };
    let transfers = |wallet: &Wallet| {
        wallet
            .list_transfers(AssetFilter::Id(asset_id.clone()), TransferScope::All)
            .unwrap()
            .len()
    };

    // a dry run saves and reserves nothing
    let before = last_operation(&wallet);
    let count = transfers(&wallet);
    let res = wallet
        .inflate_begin(online.clone(), asset_id.clone(), vec![50], 1, 1, true)
        .await
        .unwrap();
    assert_eq!(res.batch_transfer_idx, None);
    assert_eq!(last_operation(&wallet), before);
    assert_eq!(transfers(&wallet), count);
    assert!(wallet.get_reserved_outpoints().unwrap().is_empty());

    // begin saves the inflation as initiated
    let before = last_operation(&wallet);
    let begin = wallet
        .inflate_begin(online.clone(), asset_id.clone(), vec![50], 1, 1, false)
        .await
        .unwrap();
    assert_ne!(last_operation(&wallet), before);
    let idx = begin.batch_transfer_idx.unwrap();
    let initiated = transfer(&wallet, &asset_id, idx);
    assert_eq!(initiated.status, TransferStatus::Initiated);
    assert_eq!(initiated.kind, TransferKind::Inflation);
    let psbt = Psbt::from_str(&begin.psbt).unwrap();
    let reserved = wallet.get_reserved_outpoints().unwrap();
    assert!(
        psbt.unsigned_tx
            .input
            .iter()
            .all(|i| reserved.contains(&i.previous_output.into()))
    );
    assert_eq!(begin.details.min_confirmations, 1);
    let fascia = Fascia::from_strict_serialized::<U32>(
        Confined::try_from(begin.details.fascia.clone()).unwrap(),
    )
    .unwrap();
    assert_eq!(fascia.bundles().len(), 1);
    let types = inspect_schema_rules(
        &wallet,
        &begin.psbt,
        &begin.details.fascia,
        begin.details.entropy,
        &asset_id,
        AssetSchema::Ifa,
    );
    assert_eq!(types, vec![TypeOfTransition::Inflate]);

    // end moves the saved inflation on
    let before = last_operation(&wallet);
    let signed = wallet.sign_psbt(begin.psbt, None).unwrap();
    let res = wallet.inflate_end(online.clone(), signed).await.unwrap();
    assert_ne!(last_operation(&wallet), before);
    assert_eq!(res.batch_transfer_idx, idx);
    assert_eq!(res.entropy, begin.details.entropy);
    assert_eq!(
        transfer(&wallet, &asset_id, idx).status,
        TransferStatus::WaitingConfirmations
    );
    let inflations: Vec<Transfer> = wallet
        .list_transfers(AssetFilter::Id(asset_id.clone()), TransferScope::All)
        .unwrap()
        .into_iter()
        .filter(|t| t.kind == TransferKind::Inflation)
        .collect();
    assert_eq!(inflations.len(), 1);
    assert_eq!(inflations[0].txid.as_ref(), Some(&res.txid));
    assert!(wallet.get_reserved_outpoints().unwrap().is_empty());

    mine_and_refresh(&mut wallet, &online).await;
    assert_eq!(
        transfer(&wallet, &asset_id, idx).status,
        TransferStatus::Settled
    );
    assert_eq!(balance(&wallet, &asset_id), (1050, 1050, 1050));
}

// The app drops `inflate_end` while it broadcasts. After a save and a reload the end runs again,
// whether or not the TX reached the network.
#[wasm_bindgen_test]
async fn dropped_inflate_end_runs_again_after_a_reload() {
    for sent in [false, true] {
        let (mut wallet, online, asset_id, _) = ifa(5, None).await;
        let begin = wallet
            .inflate_begin(online.clone(), asset_id.clone(), vec![50], 1, 1, false)
            .await
            .unwrap();
        let idx = begin.batch_transfer_idx.unwrap();
        let signed = wallet.sign_psbt(begin.psbt, None).unwrap();
        let tx = Psbt::from_str(&signed).unwrap().extract_tx().unwrap();
        let txid = tx.compute_txid().to_string();
        let indexer = cut_indexer(&mut wallet);
        drop_at_broadcast(wallet.inflate_end(online, signed.clone())).await;
        assert_eq!(indexer.get_tx_confirmations(&txid).await, Ok(None));
        if sent {
            indexer.broadcast(&tx).await.unwrap();
        }
        let (mut wallet, online) = reopened_checked(wallet).await;
        assert_eq!(
            transfer(&wallet, &asset_id, idx).status,
            TransferStatus::Initiated
        );
        if sent {
            let res = wallet
                .fail_transfers(online.clone(), Some(idx), false, false)
                .await;
            assert_eq!(res, Err(Error::CannotFailBatchTransfer));
        }
        let res = wallet.inflate_end(online.clone(), signed).await.unwrap();
        assert_eq!(res.batch_transfer_idx, idx);
        mine_and_refresh(&mut wallet, &online).await;
        assert_eq!(
            transfer(&wallet, &asset_id, idx).status,
            TransferStatus::Settled
        );
        assert_eq!(balance(&wallet, &asset_id), (1050, 1050, 1050));
    }
}

#[wasm_bindgen_test]
async fn inflate_end_has_no_expiration() {
    let (mut wallet, online, asset_id, _) = ifa(5, None).await;
    let begin = wallet
        .inflate_begin(online.clone(), asset_id.clone(), vec![50], 1, 1, false)
        .await
        .unwrap();
    let signed = wallet.sign_psbt(begin.psbt, None).unwrap();

    // an inflation has no expiration
    js_sys::eval("globalThis.realDateNow = Date.now; Date.now = () => realDateNow() + 7200000")
        .unwrap();
    let res = wallet.inflate_end(online.clone(), signed).await;
    js_sys::eval("Date.now = realDateNow").unwrap();
    let res = res.unwrap();
    let saved = transfer(&wallet, &asset_id, res.batch_transfer_idx);
    assert_eq!(saved.status, TransferStatus::WaitingConfirmations);
    assert_eq!(saved.kind, TransferKind::Inflation);
}

#[wasm_bindgen_test]
async fn inflate_one_step() {
    let (mut wallet, online, asset_id, _) = ifa(5, None).await;
    let last_operation = |wallet: &Wallet| {
        wallet
            .database
            .get_backup_info()
            .unwrap()
            .map(|b| b.last_operation_timestamp)
    };
    let inflations = |wallet: &Wallet| -> Vec<Transfer> {
        wallet
            .list_transfers(AssetFilter::Id(asset_id.clone()), TransferScope::All)
            .unwrap()
            .into_iter()
            .filter(|t| t.kind == TransferKind::Inflation)
            .collect()
    };

    let before = last_operation(&wallet);
    INDEXER_SYNCS.set(0);
    let res = wallet
        .inflate(online.clone(), asset_id.clone(), vec![30, 20], 1, 1)
        .await
        .unwrap();
    // the broadcast is applied locally, with no sync
    assert_eq!(INDEXER_SYNCS.get(), 0);
    assert!(
        wallet
            .database
            .iter_txos()
            .unwrap()
            .iter()
            .any(|t| t.txid == res.txid && t.exists && !t.spent)
    );
    assert_ne!(last_operation(&wallet), before);
    let saved = inflations(&wallet);
    assert_eq!(saved.len(), 2);
    for t in &saved {
        assert_eq!(t.batch_transfer_idx, res.batch_transfer_idx);
        assert_eq!(t.txid.as_ref(), Some(&res.txid));
        assert_eq!(t.status, TransferStatus::WaitingConfirmations);
    }
    assert_eq!(balance(&wallet, &asset_id), (1000, 1050, 1000));
    assert!(wallet.get_reserved_outpoints().unwrap().is_empty());

    mine_and_refresh(&mut wallet, &online).await;
    assert!(
        inflations(&wallet)
            .iter()
            .all(|t| t.status == TransferStatus::Settled)
    );
    assert_eq!(balance(&wallet, &asset_id), (1050, 1050, 1050));

    assert_no_partial_change(&mut wallet, "inflate", 1, async |w| {
        w.inflate(online.clone(), asset_id.clone(), vec![10], 1, 1)
            .await
    })
    .await;
}

// the inputs of a burn hold one allocation less than a bundle can spend
#[wasm_bindgen_test]
async fn burn_inputs_leave_one_bundle_slot() {
    let _reset = ResetMocks;
    let (mut wallet, online, asset_id, _) = ifa(5, None).await;
    let colored: Vec<usize> = wallet
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .iter()
        .map(|u| {
            u.rgb_allocations
                .iter()
                .filter(|a| a.asset_id.as_deref() == Some(asset_id.as_str()))
                .count()
        })
        .filter(|n| *n > 0)
        .collect();
    assert_eq!(colored, vec![1, 1, 1]);
    let (mut rcv, rcv_online) =
        funded_wallet(wallet_data(vec![AssetSchema::Nia, AssetSchema::Ifa]), 1).await;
    let rid = blind_rcv(
        &mut rcv,
        &rcv_online,
        None,
        Assignment::Fungible(100),
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap()
    .recipient_id;

    MOCK_MAX_UTXO_ASSET_ALLOCATIONS.set(Some(1));
    assert!(matches!(
        wallet
            .burn_begin(online.clone(), asset_id.clone(), 100, None, 1, 1, true)
            .await,
        Err(Error::InsufficientAssignments { .. })
    ));
    // a transfer keeps the whole limit
    wallet
        .send_begin(
            online.clone(),
            HashMap::from([(
                asset_id.clone(),
                vec![recipient(&rid, 100, None, PROXY_URL)],
            )]),
            false,
            1,
            1,
            default_send_expiration(),
            Some(transport_endpoint(PROXY_URL)),
            None,
            true,
        )
        .await
        .unwrap();

    MOCK_MAX_UTXO_ASSET_ALLOCATIONS.set(Some(2));
    wallet
        .burn_begin(online.clone(), asset_id.clone(), 100, None, 1, 1, true)
        .await
        .unwrap();
}
