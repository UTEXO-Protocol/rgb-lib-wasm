use std::collections::{HashMap, HashSet};
use wasm_bindgen_test::*;

use super::test_bfa::utils::*;
use super::test_bfa::*;
use super::test_send::{
    ResetMocks, esplora_config, inspect_schema_rules, serve_media, test_media, validations,
    witness_ord,
};
use crate::api::evm::CIRCULATING_SUPPLY_SELECTOR;
use crate::database::memory_db::{ActiveValue, DbTransferActMod};
use crate::no_wallet::validation::pending_claims;
use crate::no_wallet::{
    BundleFilter, Invoice, RgbBridgeLocationInfo, RgbEvmContractInfo, TransitionGlobal,
    TransitionMetadata, inspect_consignment,
};
use crate::no_wallet::{
    ValidatedWitness, ValidationOptions, WitnessValidationStatus, validate_consignment,
};
use crate::wallet::idb_store::load_snapshot;
use crate::wallet::offline::test_wallet::{assert_no_partial_change, state_but_bdk};
use crate::wallet::offline::{MOCK_ISSUE_MEDIA, MOCK_MAX_UTXO_ASSET_ALLOCATIONS};
use crate::wallet::online::assert_aborted_restores;
use crate::wallet::online::{MOCK_MINT_KEPT_AMOUNT, paying_mint_opid};
use crate::wallet::{
    AssetFilter, Balance, MintBeginResult, Online, OnlineOptions, OperationResult, ReceiveData,
    ReceivedMint, Recipient, TransferScope, Wallet,
};
use crate::{
    AssetSchema, Assignment, BitcoinNetwork, Encryption, Error, FileContent, OS_ASSET, OS_MINT,
    ReceiveAmountPolicy, RgbTransfer, TransferKind, TransferStatus, TypeOfTransition,
    ValidationConfig, script_buf_from_recipient_id, sha256_digest,
};
use crate::{BridgeLocation, Claim, EvmContract};
use amplify::ByteArray;
use bdk_wallet::KeychainKind;
use bdk_wallet::bitcoin::{FeeRate, OutPoint, Psbt};
use rgbstd::containers::LockId;
use rgbstd::{OpId, Opout, Txid as RgbTxid};
use serde_json::json;
use std::str::FromStr;

const MINT_AMOUNT: u64 = 100;

/// A blind receive of `MINT_AMOUNT`.
async fn mint_rcv(wallet: &mut Wallet, online: &Online) -> ReceiveData {
    blind_rcv(
        wallet,
        online,
        None,
        Assignment::Fungible(MINT_AMOUNT),
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap()
}

/// A mint recipient, with no expiration.
fn mint_recipient(receive: &ReceiveData, amount: u64) -> Recipient {
    Recipient {
        expiration_timestamp: None,
        ..recipient(&receive.recipient_id, amount, None, PROXY_URL)
    }
}

/// A mint recipient for a witness receive, with no expiration.
fn witness_mint_recipient(receive: &ReceiveData) -> Recipient {
    Recipient {
        expiration_timestamp: None,
        ..recipient(&receive.recipient_id, MINT_AMOUNT, Some(1000), PROXY_URL)
    }
}

async fn mint_begin(
    minter: &mut Wallet,
    minter_online: &Online,
    asset_id: &str,
    recipient: Recipient,
) -> Result<MintBeginResult, Error> {
    let before_block = evm_block_number().await + 1000;
    mint_begin_before(minter, minter_online, asset_id, recipient, before_block).await
}

async fn mint_begin_before(
    minter: &mut Wallet,
    minter_online: &Online,
    asset_id: &str,
    recipient: Recipient,
    before_block: u64,
) -> Result<MintBeginResult, Error> {
    minter
        .mint_begin(
            minter_online.clone(),
            asset_id.to_string(),
            recipient,
            before_block,
            1,
            1,
            transport_endpoint(PROXY_URL),
        )
        .await
}

fn mint_lock_id(res: &MintBeginResult) -> LockId {
    lock_id_of(&res.psbt, OpId::from_str(&res.details.opid).unwrap())
}

/// Lock the mint on the bridge and finalize the lock.
async fn lock_mint(bridge: &str, res: &MintBeginResult, amount: u64) {
    record_lock(bridge, &mint_lock_id(res), amount, evm_block_number().await).await;
    finalize_evm().await;
}

async fn mint_end(
    minter: &mut Wallet,
    minter_online: &Online,
    res: &MintBeginResult,
) -> Result<OperationResult, Error> {
    let signed = minter.sign_psbt(res.psbt.clone(), None).unwrap();
    minter.mint_end(minter_online.clone(), signed).await
}

/// Remove the batch with `idx` and its colorings, as the wallet deletes a batch. Keep the
/// artifacts.
fn del_batch(wallet: &Wallet, idx: i32) {
    for at in wallet.database.iter_asset_transfers().unwrap() {
        if at.batch_transfer_idx == idx {
            wallet.database.del_coloring(at.idx).unwrap();
        }
    }
    let bt = wallet
        .database
        .iter_batch_transfers()
        .unwrap()
        .into_iter()
        .find(|bt| bt.idx == idx)
        .unwrap();
    wallet.database.del_batch_transfer(&bt).unwrap();
}

/// Mint `amount` of `asset_id` to a blinded UTXO of `receiver` and settle it. Return the
/// recipient ID and the mint opid.
async fn mint(
    minter: &mut Wallet,
    minter_online: &Online,
    receiver: &mut Wallet,
    receiver_online: &Online,
    asset_id: &str,
    bridge: &str,
    amount: u64,
) -> (String, OpId) {
    let receive = blind_rcv(
        receiver,
        receiver_online,
        None,
        Assignment::Fungible(amount),
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap();
    let res = mint_begin(
        minter,
        minter_online,
        asset_id,
        mint_recipient(&receive, amount),
    )
    .await
    .unwrap();
    receiver
        .refresh(receiver_online.clone(), None, vec![], false)
        .await
        .unwrap();
    lock_mint(bridge, &res, amount).await;
    mint_end(minter, minter_online, &res).await.unwrap();
    let statuses = settle_both(minter, minter_online, receiver, receiver_online).await;
    assert_eq!(statuses.last(), Some(&TransferStatus::Settled));
    (
        receive.recipient_id,
        OpId::from_str(&res.details.opid).unwrap(),
    )
}

/// The wallet as a reload loads it from storage, after asserting that nothing is staged and that
/// both revealed indices are saved.
async fn check_persisted(wallet: &Wallet) -> Wallet {
    assert!(wallet.bdk_wallet.staged().is_none());
    let data = wallet.get_wallet_data();
    let copy = Wallet::load(&data.data_dir, &wallet.get_keys().master_fingerprint, None)
        .await
        .unwrap();
    for keychain in [KeychainKind::External, KeychainKind::Internal] {
        assert_eq!(
            copy.bdk_wallet.spk_index().last_revealed_index(keychain),
            wallet.bdk_wallet.spk_index().last_revealed_index(keychain),
        );
    }
    copy
}

/// The app drops `mint_end` while it broadcasts. The end runs again, whether or not the TX reached
/// the network.
#[wasm_bindgen_test]
async fn dropped_mint_end_runs_again() {
    let (mut a, a_online, mut b, b_online, bridge, asset_id) =
        minter_and_receiver(3, 3, None).await;
    for sent in [false, true] {
        let before_block = evm_block_number().await + 1000;
        let (res, _) = begin_checked_mint(
            &mut a,
            &a_online,
            &mut b,
            &b_online,
            &asset_id,
            before_block,
        )
        .await;
        lock_mint(&bridge, &res, MINT_AMOUNT).await;
        let signed = a.sign_psbt(res.psbt, None).unwrap();
        let tx = Psbt::from_str(&signed).unwrap().extract_tx().unwrap();
        let txid = tx.compute_txid().to_string();
        let indexer = cut_indexer(&mut a);
        drop_at_broadcast(a.mint_end(a_online.clone(), signed.clone())).await;
        assert_eq!(indexer.get_tx_confirmations(&txid).await, Ok(None));
        if sent {
            indexer.broadcast(&tx).await.unwrap();
        }
        a.online_data.as_mut().unwrap().indexer = indexer;
        let snapshot = a.snapshot().unwrap();
        a.restore_from_snapshot(snapshot).unwrap();
        a.mint_end(a_online.clone(), signed).await.unwrap();
        let statuses = settle_both(&mut a, &a_online, &mut b, &b_online).await;
        assert_eq!(statuses.last(), Some(&TransferStatus::Settled));
    }
}

/// Two mints to a reusable blind invoice with quota 2 both settle.
#[wasm_bindgen_test]
async fn bfa_mint_reused_invoice() {
    let (mut a, a_online) = funded_wallet(wallet_data(vec![AssetSchema::Bfa]), 5).await;
    let (mut b, b_online) = funded_wallet(wallet_data(vec![AssetSchema::Bfa]), 3).await;
    let bridge = new_evm_address();
    deploy_bridge(&bridge).await;
    // a mint right per mint, plus the last one that cannot be spent
    let asset_id = a
        .issue_asset_bfa(
            Some(s("BFA")),
            s("Bridged"),
            0,
            3,
            CHAIN_ID,
            s(&bridge),
            None,
            false,
            None,
            false,
        )
        .unwrap()
        .asset_id;

    let receive = b
        .blind_receive(
            Some(b_online.clone()),
            None,
            Assignment::Any,
            ReceiveAmountPolicy::Whatever,
            default_rcv_expiration(),
            vec![transport_endpoint(PROXY_URL)],
            1,
            None,
            Some(2),
        )
        .await
        .unwrap();
    register_receive(&receive, Encryption::Required);
    let revealed_before = a
        .bdk_wallet
        .spk_index()
        .last_revealed_index(KeychainKind::External);
    let res_1 = mint_begin(
        &mut a,
        &a_online,
        &asset_id,
        mint_recipient(&receive, MINT_AMOUNT),
    )
    .await
    .unwrap();
    // the begin saved the change address it revealed
    let copy = check_persisted(&a).await;
    assert_ne!(
        copy.bdk_wallet
            .spk_index()
            .last_revealed_index(KeychainKind::External),
        revealed_before
    );
    let res_2 = mint_begin(
        &mut a,
        &a_online,
        &asset_id,
        mint_recipient(&receive, MINT_AMOUNT),
    )
    .await
    .unwrap();
    assert_ne!(res_1.details.opid, res_2.details.opid);

    // the recipient checks each mint on its own
    refresh(&mut b, &b_online).await;
    let mut opids: Vec<String> = b
        .get_received_mint(receive.recipient_id.clone())
        .unwrap()
        .into_iter()
        .map(|m| m.opid)
        .collect();
    opids.sort();
    let mut expected = vec![res_1.details.opid.clone(), res_2.details.opid.clone()];
    expected.sort();
    assert_eq!(opids, expected);

    // both mints complete once their locks are final, also when the outgoing batch is gone
    lock_mint(&bridge, &res_1, MINT_AMOUNT).await;
    lock_mint(&bridge, &res_2, MINT_AMOUNT).await;
    refresh(&mut b, &b_online).await;
    mint_end(&mut a, &a_online, &res_1).await.unwrap();
    del_batch(&a, res_2.batch_transfer_idx);
    let end = mint_end(&mut a, &a_online, &res_2).await.unwrap();
    // the end saved the broadcast TX
    let copy = check_persisted(&a).await;
    assert!(copy.bdk_wallet.get_tx(end.txid.parse().unwrap()).is_some());

    // the saved wallet has the new outgoing batch, its colorings and the consignment hash
    let saved = load_snapshot(&a.idb_key()).await.unwrap().unwrap();
    let db_data = saved.db.get_db_data(false).unwrap();
    let sent = db_data
        .batch_transfers
        .iter()
        .find(|bt| bt.idx == end.batch_transfer_idx)
        .unwrap();
    assert!(
        !sent
            .incoming(&db_data.asset_transfers, &db_data.transfers)
            .unwrap()
    );
    assert_eq!(sent.txid, Some(end.txid.clone()));
    assert_eq!(sent.status, TransferStatus::WaitingConfirmations);
    let asset_transfers: Vec<i32> = db_data
        .asset_transfers
        .iter()
        .filter(|at| at.batch_transfer_idx == end.batch_transfer_idx)
        .map(|at| at.idx)
        .collect();
    assert!(
        db_data
            .colorings
            .iter()
            .any(|c| asset_transfers.contains(&c.asset_transfer_idx))
    );
    let consignment = a.transfer_artifacts[&end.txid].consignment_bytes.borrow()[&asset_id].clone();
    let hash = hex::encode(sha256_digest(&consignment));
    let outgoing: Vec<_> = db_data
        .transfers
        .iter()
        .filter(|t| asset_transfers.contains(&t.asset_transfer_idx) && !t.incoming)
        .collect();
    assert!(!outgoing.is_empty());
    assert!(
        outgoing
            .iter()
            .all(|t| t.consignment_hash.as_ref() == Some(&hash))
    );

    settle_both(&mut a, &a_online, &mut b, &b_online).await;
    let sent = a
        .database
        .iter_batch_transfers()
        .unwrap()
        .into_iter()
        .find(|bt| bt.idx == end.batch_transfer_idx)
        .unwrap();
    assert_eq!(sent.status, TransferStatus::Settled);
    assert_eq!(
        b.get_asset_balance(asset_id).unwrap().settled,
        MINT_AMOUNT * 2
    );
}

// two begun mints to witness recipients spend disjoint inputs and both complete
#[wasm_bindgen_test]
async fn bfa_concurrent_mints() {
    let (mut a, a_online) = funded_wallet_with(
        wallet_data(vec![AssetSchema::Bfa]),
        3,
        Some(330),
        2,
        1_000_000,
    )
    .await;
    let (mut b, b_online) = funded_wallet(wallet_data(vec![AssetSchema::Bfa]), 1).await;
    let bridge = new_evm_address();
    deploy_bridge(&bridge).await;
    // the last mint right cannot be spent, and no right UTXO has sats for a mint
    let asset_id = issue_bfa(&mut a, 3, &bridge);
    let right_outpoints: HashSet<OutPoint> = a
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .into_iter()
        .filter(|u| !u.rgb_allocations.is_empty())
        .map(|u| OutPoint::from(u.utxo.outpoint))
        .collect();
    assert_eq!(right_outpoints.len(), 3);
    add_utxos(&mut a, &a_online, 2, Some(5000)).await;

    let mut mints = vec![];
    for _ in 0..2 {
        let receive = witness_rcv(
            &mut b,
            &b_online,
            None,
            Assignment::Fungible(MINT_AMOUNT),
            default_rcv_expiration(),
            vec![transport_endpoint(PROXY_URL)],
        )
        .await
        .unwrap();
        let res = mint_begin(
            &mut a,
            &a_online,
            &asset_id,
            witness_mint_recipient(&receive),
        )
        .await
        .unwrap();
        let inputs: HashSet<OutPoint> = Psbt::from_str(&res.psbt)
            .unwrap()
            .unsigned_tx
            .input
            .iter()
            .map(|i| i.previous_output)
            .collect();
        // each mint needs a bitcoin input that holds no right
        assert!(inputs.iter().any(|o| !right_outpoints.contains(o)));
        mints.push((receive, res, inputs));
    }
    assert!(mints[0].2.is_disjoint(&mints[1].2));

    for (_, res, _) in &mints {
        lock_mint(&bridge, res, MINT_AMOUNT).await;
    }
    refresh(&mut b, &b_online).await;
    for (_, res, _) in &mints {
        mint_end(&mut a, &a_online, res).await.unwrap();
    }
    assert!(a.get_reserved_outpoints().unwrap().is_empty());
    settle_both(&mut a, &a_online, &mut b, &b_online).await;
    for (receive, _, _) in &mints {
        assert_eq!(
            transfer_status(&mut b, &receive.recipient_id),
            TransferStatus::Settled
        );
    }
    assert_eq!(
        b.get_asset_balance(asset_id).unwrap().settled,
        MINT_AMOUNT * 2
    );
}

#[wasm_bindgen_test]
async fn bfa_mint_settles_and_is_spendable() {
    let (wd, keys) = wallet_data(vec![AssetSchema::Bfa]);
    let (mut a, a_online) = funded_wallet(wallet_data(vec![AssetSchema::Bfa]), 5).await;
    let (mut b, b_online) = funded_wallet((wd.clone(), keys.clone()), 3).await;
    let bridge = new_evm_address();
    deploy_bridge(&bridge).await;
    let asset = a
        .issue_asset_bfa(
            Some(s("BFA")),
            s("Bridged"),
            0,
            3,
            CHAIN_ID,
            s(&bridge),
            None,
            false,
            None,
            false,
        )
        .unwrap();
    let asset_id = asset.asset_id.clone();

    let receive = mint_rcv(&mut b, &b_online).await;
    spy_rpc();
    clear_rpc_hooks();
    let before_block = evm_block_number().await + 1000;
    let res = mint_begin_before(
        &mut a,
        &a_online,
        &asset_id,
        mint_recipient(&receive, MINT_AMOUNT),
        before_block,
    )
    .await
    .unwrap();
    assert_eq!(res.details.opid.len(), 64);
    assert_eq!(res.details.min_confirmations, 1);
    let inspection = a
        .inspect_fascia(
            res.psbt.clone(),
            &res.details.fascia,
            Some(res.details.entropy),
            u64::MAX,
            u32::MAX,
        )
        .unwrap();
    assert_eq!(inspection.operations.len(), 1);
    assert_eq!(inspection.operations[0].asset_id, asset_id);
    let mints: Vec<_> = inspection.operations[0]
        .transitions
        .iter()
        .filter(|t| t.r#type == TypeOfTransition::Mint)
        .collect();
    assert_eq!(mints.len(), 1);
    assert_eq!(mints[0].opid, res.details.opid);
    let types = inspect_schema_rules(
        &a,
        &res.psbt,
        &res.details.fascia,
        res.details.entropy,
        &asset_id,
        AssetSchema::Bfa,
    );
    assert_eq!(types, vec![TypeOfTransition::Mint]);
    let psbt = Psbt::from_str(&res.psbt).unwrap();

    let txid = psbt.unsigned_tx.compute_txid().to_string();
    let bytes = a.get_send_consignment(&asset_id, &txid).unwrap();
    // the stored hash and the used flags of the outgoing row
    let stored = |w: &Wallet| {
        let t = transfer_of(w, &receive.recipient_id);
        let hash = w
            .database
            .get_transfer(t.idx)
            .unwrap()
            .unwrap()
            .consignment_hash;
        (
            hash,
            t.transport_endpoints
                .iter()
                .map(|e| e.used)
                .collect::<Vec<_>>(),
        )
    };
    let (hash, used) = stored(&a);
    assert_eq!(hash, None);
    assert!(!used.is_empty() && used.iter().all(|u| !u));

    // the mint consignment shows what is minted before the lock
    let inspection = inspect_consignment(&bytes, BundleFilter::Terminals).unwrap();
    assert_eq!(inspection.asset_id, asset_id);
    assert_eq!(inspection.asset_schema, AssetSchema::Bfa);
    assert_eq!(
        inspection.genesis.bridge_location,
        Some(RgbBridgeLocationInfo::Evm(RgbEvmContractInfo {
            chain_id: CHAIN_ID,
            address: bridge.to_lowercase(),
        }))
    );
    assert_eq!(inspection.witnesses.len(), 1);
    let witness = &inspection.witnesses[0];
    assert_eq!(witness.txid, txid);
    assert!(!witness.has_concealed_transitions());
    let mints: Vec<_> = witness
        .operations
        .iter()
        .flat_map(|o| &o.transitions)
        .filter(|t| t.r#type == TypeOfTransition::Mint)
        .collect();
    assert_eq!(mints.len(), 1);
    let mint = mints[0];
    assert_eq!(mint.opid, res.details.opid);
    let inputs: Vec<_> = mint.inputs.iter().map(|i| &i.assignment).collect();
    assert_eq!(inputs, [&Some(Assignment::MintRight)]);
    assert_eq!(
        mint.metadata,
        [TransitionMetadata::BeforeBlock(before_block)]
    );
    assert_eq!(mint.globals, [TransitionGlobal::IssuedSupply(MINT_AMOUNT)]);
    let outputs: Vec<_> = mint
        .outputs
        .iter()
        .filter(|o| o.assignment == Assignment::Fungible(MINT_AMOUNT))
        .collect();
    assert_eq!(outputs.len(), 1);
    assert_eq!(outputs[0].recipient_id, Some(receive.recipient_id.clone()));

    // only the mint that creates the received allocation pays it, and only on a schema with mint
    let consignment = RgbTransfer::load(&bytes[..]).unwrap();
    let bundle = consignment
        .bundles
        .iter()
        .find(|ab| ab.witness_id().to_string() == txid)
        .unwrap();
    let opid = OpId::from_str(&res.details.opid).unwrap();
    assert_eq!(
        paying_mint_opid(AssetSchema::Bfa, bundle, [opid]),
        Some(opid)
    );
    assert_eq!(
        paying_mint_opid(AssetSchema::Bfa, bundle, [OpId::from([0xaa; 32])]),
        None
    );
    assert_eq!(paying_mint_opid(AssetSchema::Nia, bundle, [opid]), None);
    let mut pending = consignment
        .clone()
        .validate_deterministic(
            &AssetSchema::Bfa.schema_rules(),
            &ValidationConfig {
                chain_net: a.chain_net(),
                build_ops_dag: true,
                ..Default::default()
            },
        )
        .unwrap();
    let claims = pending_claims(&mut pending, AssetSchema::Bfa)
        .unwrap()
        .unwrap();
    assert!(
        claims
            .claims
            .iter()
            .any(|Claim::Lock { opid: o, .. }| *o == opid)
    );
    let BridgeLocation::Evm(EvmContract { chain_id, .. }) = claims.bridge_location;
    assert_eq!(chain_id, CHAIN_ID);
    assert!(matches!(
        pending_claims(&mut pending, AssetSchema::Nia),
        Err(Error::ConsignmentValidationFailed { .. })
    ));
    // an import of the mint needs an EVM RPC URL and a confirmed lock, checked before the witnesses
    let (d1_wd, d1_keys) = wallet_data(vec![AssetSchema::Bfa]);
    let mut d1 = Wallet::new(d1_wd, d1_keys).await.unwrap();
    let d1_online = d1.go_online(go_online_options(false)).await.unwrap();
    assert!(matches!(
        d1.save_new_asset(d1_online.clone(), consignment.clone(), txid.clone())
            .await,
        Err(Error::NoEvmRpcUrl { chain_id: CHAIN_ID })
    ));
    assert!(matches!(
        d1.save_new_asset(d1_online, consignment.clone(), "00".repeat(32))
            .await,
        Err(Error::NoEvmRpcUrl { chain_id: CHAIN_ID })
    ));
    let (d2_wd, d2_keys) = wallet_data(vec![AssetSchema::Bfa]);
    let mut d2 = Wallet::new(d2_wd, d2_keys).await.unwrap();
    let d2_online = d2
        .go_online(OnlineOptions {
            evm_chains: evm_chains(2, 1_000_000),
            ..go_online_options(false)
        })
        .await
        .unwrap();

    // the receiver checks the mint before the lock and tells what to lock
    assert!(
        b.get_received_mint(receive.recipient_id.clone())
            .unwrap()
            .is_empty()
    );
    b.backup("pw").unwrap();
    assert!(!b.backup_info().unwrap());
    b.refresh(b_online.clone(), None, vec![], false)
        .await
        .unwrap();
    let received = b
        .get_received_mint(receive.recipient_id.clone())
        .unwrap()
        .remove(0);
    // the check keeps the transfer waiting and marks a backup as required
    assert_eq!(
        transfer_status(&mut b, &receive.recipient_id),
        TransferStatus::WaitingCounterparty
    );
    assert!(b.backup_info().unwrap());
    assert_eq!(
        ReceivedMint {
            bridge_contract: received.bridge_contract.to_lowercase(),
            ..received.clone()
        },
        ReceivedMint {
            opid: res.details.opid.clone(),
            lock_id: mint_lock_id(&res).to_string(),
            amount: MINT_AMOUNT,
            before_block,
            evm_chain_id: CHAIN_ID,
            bridge_contract: bridge.clone(),
        }
    );

    // a lock under the bare operation ID, or under the operation in another TX, does not confirm
    // the mint
    let block = evm_block_number().await;
    let other_tx = RgbTxid::from_str(&"07".repeat(32)).unwrap();
    for lock_id in [
        LockId::from(opid.to_byte_array()),
        LockId::with(opid, other_tx),
    ] {
        record_lock(&bridge, &lock_id, MINT_AMOUNT, block).await;
    }
    finalize_evm().await;
    b.refresh(b_online.clone(), None, vec![], false)
        .await
        .unwrap();
    assert_eq!(
        transfer_status(&mut b, &receive.recipient_id),
        TransferStatus::WaitingCounterparty
    );

    // no lock under the lock ID yet, then a lock not finalized yet
    let evm_urls = HashMap::from([(CHAIN_ID, EVM_RPC_URL.to_string())]);
    let options = ValidationOptions {
        bitcoin_network: BitcoinNetwork::Regtest,
        offchain_txid: Some(txid.clone()),
        expected_asset_id: None,
        inspect: None,
    };
    for lock in [false, true] {
        if lock {
            record_lock(
                &bridge,
                &mint_lock_id(&res),
                MINT_AMOUNT,
                evm_block_number().await,
            )
            .await;
        }
        let result = mint_end(&mut a, &a_online, &res).await;
        assert!(
            matches!(result, Err(Error::MintLockNotFound { ref opid }) if *opid == res.details.opid),
            "{result:?}"
        );
        let result =
            validate_consignment(&bytes, &esplora_config(), &evm_urls, None, &options).await;
        assert!(
            matches!(result, Err(Error::MintLockNotFound { ref opid }) if *opid == res.details.opid),
            "{result:?}"
        );
        let result = d2
            .save_new_asset(d2_online.clone(), consignment.clone(), txid.clone())
            .await;
        assert!(
            matches!(result, Err(Error::MintLockNotFound { ref opid }) if *opid == res.details.opid),
            "{result:?}"
        );
        let result = d2
            .save_new_asset(d2_online.clone(), consignment.clone(), "00".repeat(32))
            .await;
        assert!(
            matches!(result, Err(Error::MintLockNotFound { ref opid }) if *opid == res.details.opid),
            "{result:?}"
        );
        let before = state_but_bdk(&d2);
        let result = d2
            .accept_transfer_consignment(d2_online.clone(), &bytes, txid.clone(), 0, 777)
            .await;
        assert!(
            matches!(result, Err(Error::MintLockNotFound { ref opid }) if *opid == res.details.opid),
            "{result:?}"
        );
        assert_eq!(state_but_bdk(&d2), before);
    }
    assert!(d2.rgb_contract_ids().unwrap().is_empty());
    assert_eq!(
        transfer_status(&mut a, &receive.recipient_id),
        TransferStatus::Initiated
    );

    // the test bridge gives the word of a zero lock ID and amount as its circulating supply
    record_lock(&bridge, &LockId::from([0u8; 32]), 0, MINT_AMOUNT - 1).await;
    finalize_evm().await;
    // the finalized lock confirms the mint before the broadcast
    let validation = validate_consignment(&bytes, &esplora_config(), &evm_urls, None, &options)
        .await
        .unwrap();
    assert!(validation.is_transfer);
    assert_eq!(validation.asset_id, asset_id);
    assert_eq!(validation.asset_schema, AssetSchema::Bfa);
    assert_eq!(
        validation.witnesses,
        vec![ValidatedWitness {
            txid: txid.clone(),
            status: WitnessValidationStatus::Tentative,
            from_consignment: true,
        }]
    );
    assert!(validation.warnings.is_empty());
    let minted = mint_end(&mut a, &a_online, &res).await.unwrap();
    let (hash, used) = stored(&a);
    assert_eq!(hash, Some(hex::encode(sha256_digest(&bytes))));
    assert!(!used.is_empty() && used.iter().all(|u| !u));
    assert!(witness_ord(&a, &txid).is_some());
    assert_eq!(minted.batch_transfer_idx, res.batch_transfer_idx);
    assert_eq!(minted.entropy, res.details.entropy);
    let statuses = settle_both(&mut a, &a_online, &mut b, &b_online).await;
    assert_eq!(statuses.last(), Some(&TransferStatus::Settled));
    for wallet in [&a, &b] {
        let metadata = wallet.get_asset_metadata(asset_id.clone()).unwrap();
        assert_eq!(metadata.known_circulating_supply, MINT_AMOUNT);
    }

    // a mint posts its consignment and makes no ACK call
    let calls = (
        rpc_count("consignment.post"),
        rpc_count("ack.prepare"),
        rpc_count("ack.post"),
    );
    clear_rpc_hooks();
    assert_eq!(calls, (1, 0, 0));

    // an EVM node on another chain cannot confirm the lock, then the import succeeds
    rpc_hook(
        EVM_RPC_URL,
        "eth_chainId",
        &format!("return {{ ...res, result: '0x{:x}' }}", CHAIN_ID + 1),
    );
    let result = d2
        .save_new_asset(d2_online.clone(), consignment.clone(), txid.clone())
        .await;
    clear_rpc_hooks();
    assert!(
        matches!(result, Err(Error::EvmChainIdMismatch { expected: CHAIN_ID, actual }) if actual == CHAIN_ID + 1),
        "{result:?}"
    );
    assert!(d2.rgb_contract_ids().unwrap().is_empty());
    d2.save_new_asset(d2_online, consignment, txid.clone())
        .await
        .unwrap();
    let listed = d2.list_assets(vec![AssetSchema::Bfa]).unwrap().bfa.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].asset_id, asset_id);
    assert_eq!(
        listed[0].balance,
        Balance {
            settled: 0,
            future: 0,
            spendable: 0
        }
    );

    // the mint claim is confirmed through the EVM RPC and the mined mint through Esplora
    let options = ValidationOptions {
        offchain_txid: None,
        expected_asset_id: None,
        ..options
    };
    let validated = validate_consignment(&bytes, &esplora_config(), &evm_urls, None, &options)
        .await
        .unwrap();
    assert_eq!(validated.asset_schema, AssetSchema::Bfa);
    assert_eq!(validated.witnesses.len(), 1);
    assert_eq!(validated.witnesses[0].txid, txid);
    assert!(matches!(
        validated.witnesses[0].status,
        WitnessValidationStatus::Mined { .. }
    ));
    assert!(!validated.witnesses[0].from_consignment);

    let transfers = a
        .list_transfers(AssetFilter::AnyOrNone, TransferScope::All)
        .unwrap();
    let transfer = transfers.last().unwrap();
    assert_eq!(transfer.kind, TransferKind::Mint);
    assert_eq!(transfer.status, TransferStatus::Settled);
    assert_eq!(transfer.recipient_id, Some(receive.recipient_id.clone()));
    assert_eq!(
        transfer.requested_assignment,
        Some(Assignment::Fungible(MINT_AMOUNT))
    );
    assert_eq!(transfer.txid, Some(minted.txid));
    assert_eq!(mint_rights(&mut a, &asset_id).await, 2);
    let b_balance = b.get_asset_balance(asset_id.clone()).unwrap();
    assert_eq!(
        (b_balance.settled, b_balance.spendable),
        (MINT_AMOUNT, MINT_AMOUNT)
    );

    // the details stay after the settlement and in a restored wallet
    assert_eq!(
        b.get_received_mint(receive.recipient_id.clone()).unwrap(),
        vec![received.clone()]
    );
    let backup = b.backup("password").unwrap();
    let restored = restore_and_load(
        &backup,
        "password",
        &format!("{}-restored", wd.data_dir),
        &keys,
    )
    .await;
    assert_eq!(
        restored
            .get_received_mint(receive.recipient_id.clone())
            .unwrap(),
        vec![received]
    );

    // the minted units are spendable
    let rcv = blind_rcv(
        &mut a,
        &a_online,
        None,
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap();
    let recipient = recipient(&rcv.recipient_id, 30, None, PROXY_URL);
    let (types, _) =
        send_inspecting_schema_rules(&mut b, &b_online, &asset_id, vec![recipient]).await;
    assert_eq!(types, vec![TypeOfTransition::Transfer]);
    settle_both(&mut b, &b_online, &mut a, &a_online).await;
    let b_balance = b.get_asset_balance(asset_id.clone()).unwrap();
    assert_eq!((b_balance.settled, b_balance.spendable), (70, 70));
    assert_eq!(a.get_asset_balance(asset_id.clone()).unwrap().settled, 30);

    // a mint to a witness invoice pays the script of the recipient
    let receive = witness_rcv(
        &mut b,
        &b_online,
        None,
        Assignment::Fungible(MINT_AMOUNT),
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap();
    let res = mint_begin(
        &mut a,
        &a_online,
        &asset_id,
        witness_mint_recipient(&receive),
    )
    .await
    .unwrap();
    let script = script_buf_from_recipient_id(receive.recipient_id.clone())
        .unwrap()
        .unwrap();
    let psbt = Psbt::from_str(&res.psbt).unwrap();
    assert!(
        psbt.unsigned_tx
            .output
            .iter()
            .any(|o| o.script_pubkey == script && o.value.to_sat() == 1000)
    );
    b.refresh(b_online.clone(), None, vec![], false)
        .await
        .unwrap();
    lock_mint(&bridge, &res, MINT_AMOUNT).await;
    mint_end(&mut a, &a_online, &res).await.unwrap();
    for _ in 0..3 {
        b.full_sync(b_online.clone()).await.unwrap();
        refresh(&mut b, &b_online).await;
        if transfer_status(&mut b, &receive.recipient_id) == TransferStatus::WaitingConfirmations {
            break;
        }
    }
    assert_eq!(
        transfer_status(&mut b, &receive.recipient_id),
        TransferStatus::WaitingConfirmations
    );

    // after a reload, settlement validates again: with no EVM RPC URL it reports the error and waits
    let mut b = Wallet::new(b.get_wallet_data(), b.get_keys())
        .await
        .unwrap();
    let no_evm = b.go_online(go_online_options(false)).await.unwrap();
    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    b.full_sync(no_evm.clone()).await.unwrap();
    let refreshed = b.refresh(no_evm, None, vec![], false).await.unwrap();
    let failures: Vec<_> = refreshed
        .values()
        .filter_map(|t| t.failure.as_ref())
        .collect();
    assert!(
        matches!(failures[..], [Error::NoEvmRpcUrl { chain_id }] if *chain_id == CHAIN_ID),
        "{refreshed:?}"
    );
    assert_eq!(
        transfer_status(&mut b, &receive.recipient_id),
        TransferStatus::WaitingConfirmations
    );
    let b_online = b
        .go_online(OnlineOptions {
            evm_chains: evm_chains(2, 1_000_000),
            ..go_online_options(false)
        })
        .await
        .unwrap();
    let statuses = settle_both(&mut a, &a_online, &mut b, &b_online).await;
    assert_eq!(statuses.last(), Some(&TransferStatus::Settled));
    assert_eq!(
        b.get_asset_balance(asset_id).unwrap().settled,
        70 + MINT_AMOUNT
    );
}

#[wasm_bindgen_test]
async fn bfa_mint_begin_refusals() {
    const DOWN_URL: &str = "http://127.0.0.1:1/json-rpc";
    let (mut a, a_online) = funded_wallet(wallet_data(vec![AssetSchema::Bfa]), 5).await;
    let (mut b, b_online) = funded_wallet(wallet_data(vec![AssetSchema::Bfa]), 1).await;
    let bridge = new_evm_address();
    let rcv = mint_rcv(&mut b, &b_online).await;

    // the last mint right is never spent
    let single = a
        .issue_asset_bfa(
            Some(s("BFA")),
            s("Bridged"),
            0,
            1,
            CHAIN_ID,
            s(&bridge),
            None,
            false,
            None,
            false,
        )
        .unwrap();
    let result = mint_begin(
        &mut a,
        &a_online,
        &single.asset_id,
        mint_recipient(&rcv, 100),
    )
    .await;
    assert!(matches!(result, Err(Error::LastMintRight)), "{result:?}");

    // a mint recipient has no expiration
    let bfa = a
        .issue_asset_bfa(
            Some(s("BFA")),
            s("Bridged"),
            0,
            2,
            CHAIN_ID,
            s(&bridge),
            None,
            false,
            None,
            false,
        )
        .unwrap();
    let id = &bfa.asset_id;
    let mut rcpt = recipient(&rcv.recipient_id, 100, None, PROXY_URL);
    // the checks that need no network come before any proxy call
    rcpt.transport_endpoints = vec![transport_endpoint(DOWN_URL)];
    let result = mint_begin(&mut a, &a_online, id, rcpt.clone()).await;
    assert!(
        matches!(result, Err(Error::InvalidRecipientData { ref details }) if details.contains("cannot have an expiration")),
        "{result:?}"
    );
    // mint contacts the recipient proxy
    rcpt.expiration_timestamp = None;
    let result = mint_begin(&mut a, &a_online, id, rcpt).await;
    assert!(
        matches!(result, Err(Error::InvalidTransportEndpoints { ref details }) if details == "no valid transport endpoints"),
        "{result:?}"
    );

    // the block the lock has to be included before leaves a block for it, and is within the
    // configured bounds
    let (mut c, c_online) =
        funded_wallet_with(wallet_data(vec![AssetSchema::Bfa]), 5, None, 10, 100).await;
    let bfa_c = c
        .issue_asset_bfa(
            Some(s("BFA")),
            s("Bridged"),
            0,
            2,
            CHAIN_ID,
            s(&bridge),
            None,
            false,
            None,
            false,
        )
        .unwrap();
    for blocks in [1, 5, 101] {
        let before_block = evm_block_number().await + blocks;
        let result = mint_begin_before(
            &mut c,
            &c_online,
            &bfa_c.asset_id,
            mint_recipient(&rcv, 100),
            before_block,
        )
        .await;
        assert!(
            matches!(result, Err(Error::InvalidBeforeBlock { .. })),
            "{blocks}: {result:?}"
        );
    }

    // the invoice has to carry the public key of the recipient
    let mut recipient = mint_recipient(&rcv, 100);
    recipient.public_key = None;
    let result = mint_begin(&mut a, &a_online, id, recipient).await;
    assert!(
        matches!(result, Err(Error::InvalidPubkey { .. })),
        "{result:?}"
    );
}

#[wasm_bindgen_test]
async fn bfa_mint_history_refused_by_reject_list() {
    let (mut a, a_online) = funded_wallet(wallet_data(vec![AssetSchema::Bfa]), 4).await;
    let (mut b, b_online) = funded_wallet(wallet_data(vec![AssetSchema::Bfa]), 3).await;
    let (mut c, c_online) = funded_wallet(wallet_data(vec![AssetSchema::Bfa]), 1).await;
    let bridge = new_evm_address();
    let reject_list = new_evm_address();
    deploy_bridge(&bridge).await;
    deploy_reject_list(&reject_list, &[]).await;
    let asset = a
        .issue_asset_bfa(
            Some(s("BFA")),
            s("Bridged"),
            0,
            3,
            CHAIN_ID,
            s(&bridge),
            Some(reject_list.clone()),
            false,
            None,
            false,
        )
        .unwrap();
    let asset_id = asset.asset_id.clone();
    let (_, opid) = mint(
        &mut a,
        &a_online,
        &mut b,
        &b_online,
        &asset_id,
        &bridge,
        MINT_AMOUNT,
    )
    .await;

    // the list rejects the minted allocation: the owner cannot spend it
    deploy_reject_list(&reject_list, &[(opid, 0)]).await;
    finalize_evm().await;
    let transfers = a
        .list_transfers(AssetFilter::AnyOrNone, TransferScope::All)
        .unwrap();
    let txid = transfers.last().unwrap().txid.clone().unwrap();
    let bytes = a.get_send_consignment(&asset_id, &txid).unwrap();
    let result = validate_consignment(
        &bytes,
        &esplora_config(),
        &HashMap::from([(CHAIN_ID, EVM_RPC_URL.to_string())]),
        None,
        &ValidationOptions {
            bitcoin_network: BitcoinNetwork::Regtest,
            offchain_txid: None,
            expected_asset_id: None,
            inspect: None,
        },
    )
    .await;
    let opouts = vec![Opout::new(opid, OS_ASSET, 0).to_string()];
    assert_eq!(result, Err(Error::ConsignmentRejected { opouts }));
    let receive = blind_rcv(
        &mut c,
        &c_online,
        None,
        Assignment::Fungible(30),
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap();
    let recipient_map = HashMap::from([(
        asset_id.clone(),
        vec![recipient(&receive.recipient_id, 30, None, PROXY_URL)],
    )]);
    let result = b
        .send_begin(
            b_online.clone(),
            recipient_map,
            false,
            1,
            1,
            default_send_expiration(),
            Some(transport_endpoint(PROXY_URL)),
            None,
            false,
        )
        .await;
    assert!(
        matches!(result, Err(Error::InsufficientAssignments { asset_id: ref id, .. }) if *id == asset_id),
        "{result:?}"
    );

    // the list rejects all the mint rights left: the minter cannot mint anymore
    let mut rejected: Vec<Opout> = mint_right_opouts(&mut a, &asset_id)
        .await
        .into_iter()
        .flatten()
        .collect();
    assert_eq!(rejected.len(), 2);
    rejected.push(Opout::new(opid, OS_ASSET, 0));
    deploy_reject_list_opouts(&reject_list, &rejected).await;
    finalize_evm().await;
    let receive = mint_rcv(&mut c, &c_online).await;
    let result = mint_begin(
        &mut a,
        &a_online,
        &asset_id,
        mint_recipient(&receive, MINT_AMOUNT),
    )
    .await;
    assert!(
        matches!(result, Err(Error::InsufficientAssignments { asset_id: ref id, .. }) if *id == asset_id),
        "{result:?}"
    );
}

/// The mint right opouts of `asset_id`, by UTXO, in the order the wallet selects the UTXOs.
async fn mint_right_opouts(wallet: &mut Wallet, asset_id: &str) -> Vec<Vec<Opout>> {
    opouts_holding(wallet, asset_id, &Assignment::MintRight)
        .await
        .into_iter()
        .map(|opouts| opouts.into_iter().filter(|o| o.ty == OS_MINT).collect())
        .collect()
}

#[wasm_bindgen_test]
async fn bfa_mint_multi_right_utxo() {
    let (mut a, a_online) = funded_wallet(wallet_data(vec![AssetSchema::Bfa]), 5).await;
    let (mut b, b_online) = funded_wallet(wallet_data(vec![AssetSchema::Bfa]), 2).await;
    let bridge = new_evm_address();
    let reject_list = new_evm_address();
    deploy_bridge(&bridge).await;
    deploy_reject_list(&reject_list, &[]).await;
    let asset_id = a
        .issue_asset_bfa(
            Some(s("BFA")),
            s("Bridged"),
            0,
            4,
            CHAIN_ID,
            s(&bridge),
            Some(reject_list.clone()),
            false,
            None,
            false,
        )
        .unwrap()
        .asset_id;

    // each mint right is on its own UTXO
    let rights = mint_right_opouts(&mut a, &asset_id).await;
    assert_eq!(rights.len(), 4);
    assert!(rights.iter().all(|opouts| opouts.len() == 1));

    // the list rejects the first 2 mint rights to be selected: the mint retries with the next one
    // and moves the rejected rights, each to its own UTXO
    deploy_reject_list_opouts(&reject_list, &[rights[0][0], rights[1][0]]).await;
    finalize_evm().await;
    mint(
        &mut a,
        &a_online,
        &mut b,
        &b_online,
        &asset_id,
        &bridge,
        MINT_AMOUNT,
    )
    .await;
    deploy_reject_list(&reject_list, &[]).await;
    finalize_evm().await;
    let rights = mint_right_opouts(&mut a, &asset_id).await;
    assert_eq!(rights.len(), 3);
    assert!(rights.iter().all(|opouts| opouts.len() == 1));

    // the list rejects another mint right: the mint moves the rejected right, and each UTXO still
    // holds one mint right
    deploy_reject_list_opouts(&reject_list, &[rights[0][0]]).await;
    finalize_evm().await;
    mint(
        &mut a,
        &a_online,
        &mut b,
        &b_online,
        &asset_id,
        &bridge,
        MINT_AMOUNT,
    )
    .await;
    let rights = mint_right_opouts(&mut a, &asset_id).await;
    assert_eq!(rights.len(), 2);
    assert!(rights.iter().all(|opouts| opouts.len() == 1));
    assert_eq!(
        b.get_asset_balance(asset_id).unwrap().settled,
        MINT_AMOUNT * 2
    );
}

/// Set `value` in a field of the batch transfer `idx` of `wallet`. The DB API cannot change
/// every field.
fn edit_batch_transfer(wallet: &mut Wallet, idx: i32, field: &str, value: i64) {
    let mut db = serde_json::to_value(&*wallet.database).unwrap();
    let batch_transfer = db["batch_transfers"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|b| b["idx"] == idx)
        .unwrap();
    batch_transfer[field] = json!(value);
    let mut snapshot = wallet.snapshot().unwrap();
    snapshot.db = serde_json::from_value(db).unwrap();
    wallet.restore_from_snapshot(snapshot).unwrap();
}

fn transfer_status(wallet: &mut Wallet, recipient_id: &str) -> TransferStatus {
    wallet
        .list_transfers(AssetFilter::AnyOrNone, TransferScope::All)
        .unwrap()
        .into_iter()
        .find(|t| t.recipient_id.as_deref() == Some(recipient_id))
        .unwrap()
        .status
}

#[wasm_bindgen_test]
async fn bfa_mint_receiver_checks() {
    let (mut a, a_online) = funded_wallet(wallet_data(vec![AssetSchema::Bfa]), 7).await;
    let (mut b, b_online) = funded_wallet(wallet_data(vec![AssetSchema::Bfa]), 2).await;
    let bridge = new_evm_address();
    deploy_bridge(&bridge).await;
    let asset_id = a
        .issue_asset_bfa(
            Some(s("BFA")),
            s("Bridged"),
            0,
            6,
            CHAIN_ID,
            s(&bridge),
            None,
            false,
            None,
            false,
        )
        .unwrap()
        .asset_id;
    let no_evm = b.go_online(go_online_options(false)).await.unwrap();

    // a mint of another amount than the requested one is refused before the lock with a NACK,
    // even under a policy that accepts more
    for policy in [ReceiveAmountPolicy::Whatever, ReceiveAmountPolicy::AtLeast] {
        let requested = Assignment::Fungible(MINT_AMOUNT);
        let rcv = rcv_with_policy(&mut b, &b_online, false, requested, policy)
            .await
            .unwrap();
        mint_begin(
            &mut a,
            &a_online,
            &asset_id,
            mint_recipient(&rcv, MINT_AMOUNT + 1),
        )
        .await
        .unwrap();
        spy_rpc();
        clear_rpc_hooks();
        b.refresh(no_evm.clone(), None, vec![], false)
            .await
            .unwrap();
        assert_eq!(
            transfer_status(&mut b, &rcv.recipient_id),
            TransferStatus::Failed
        );
        assert!(b.get_received_mint(rcv.recipient_id).unwrap().is_empty());
        assert_eq!(rpc_count("ack.post"), 1);
        assert_eq!(
            js_sys::Reflect::get(&rpc_capture("ack.post"), &"ack".into())
                .unwrap()
                .as_bool(),
            Some(false)
        );
    }

    // a mint keeping part of the amount minted is refused before the lock with a NACK
    let rcv = mint_rcv(&mut b, &b_online).await;
    MOCK_MINT_KEPT_AMOUNT.set(Some(MINT_AMOUNT));
    mint_begin(
        &mut a,
        &a_online,
        &asset_id,
        mint_recipient(&rcv, MINT_AMOUNT),
    )
    .await
    .unwrap();
    assert!(MOCK_MINT_KEPT_AMOUNT.take().is_none());
    clear_rpc_hooks();
    b.refresh(no_evm.clone(), None, vec![], false)
        .await
        .unwrap();
    assert_eq!(
        transfer_status(&mut b, &rcv.recipient_id),
        TransferStatus::Failed
    );
    assert!(b.get_received_mint(rcv.recipient_id).unwrap().is_empty());
    assert_eq!(rpc_count("ack.post"), 1);
    assert_eq!(
        js_sys::Reflect::get(&rpc_capture("ack.post"), &"ack".into())
            .unwrap()
            .as_bool(),
        Some(false)
    );
    clear_rpc_hooks();

    // with no EVM RPC URL for the chain, the receiver waits, fetches no witness and checks the
    // mint later
    let rcv = mint_rcv(&mut b, &b_online).await;
    let res = mint_begin(
        &mut a,
        &a_online,
        &asset_id,
        mint_recipient(&rcv, MINT_AMOUNT),
    )
    .await
    .unwrap();
    let txid = Psbt::from_str(&res.psbt)
        .unwrap()
        .unsigned_tx
        .compute_txid()
        .to_string();
    run_js(&format!(
        "const g = globalThis;
        g.__witnessFetch = g.fetch;
        g.__witnessFetches = 0;
        const fetch = g.fetch;
        g.fetch = function (input, init) {{
            const url = input instanceof Request ? input.url : String(input);
            if (url.includes('/tx/{txid}')) {{
                g.__witnessFetches += 1;
                return Promise.reject(new TypeError('injected failure'));
            }}
            return fetch.call(this, input, init);
        }};"
    ));
    let r = b.refresh(no_evm, None, vec![], false).await;
    let fetches = run_js(
        "const g = globalThis;
        g.fetch = g.__witnessFetch;
        delete g.__witnessFetch;
        return g.__witnessFetches;",
    )
    .as_f64()
    .unwrap();
    let r = r.unwrap();
    assert!(r[&rcv.batch_transfer_idx].failure.is_none(), "{r:?}");
    assert_eq!(fetches, 0.0);
    assert_eq!(
        transfer_status(&mut b, &rcv.recipient_id),
        TransferStatus::WaitingCounterparty
    );
    assert!(
        b.get_received_mint(rcv.recipient_id.clone())
            .unwrap()
            .is_empty()
    );
    let b_online = b
        .go_online(OnlineOptions {
            evm_chains: evm_chains(2, 1_000_000),
            ..go_online_options(false)
        })
        .await
        .unwrap();
    b.refresh(b_online, None, vec![], false).await.unwrap();
    assert_eq!(
        b.get_received_mint(rcv.recipient_id.clone())
            .unwrap()
            .remove(0)
            .amount,
        MINT_AMOUNT
    );

    // a checked mint is not failed by its expiration, even with no EVM RPC URL
    let now = crate::utils::now().unix_timestamp();
    edit_batch_transfer(&mut b, rcv.batch_transfer_idx, "expiration", now - 1000);
    let no_evm = b.go_online(go_online_options(false)).await.unwrap();
    b.refresh(no_evm.clone(), None, vec![], false)
        .await
        .unwrap();
    assert!(!b.fail_transfers(no_evm, None, false, false).await.unwrap());
    assert_eq!(
        transfer_status(&mut b, &rcv.recipient_id),
        TransferStatus::WaitingCounterparty
    );
}

// a mint that puts more than u64::MAX of the asset on the UTXO is refused before the lock
#[wasm_bindgen_test]
async fn bfa_mint_past_u64_on_utxo_refused() {
    let reject_list = new_evm_address();
    deploy_reject_list(&reject_list, &[]).await;
    let (mut a, a_online, mut b, b_online, bridge, asset_id) =
        minter_and_receiver(5, 1, Some(reject_list.clone())).await;
    // the test bridge gives the word of a zero lock ID and amount as its circulating supply
    let set_supply = async |supply: u64| {
        set_bridge_word(&bridge, &LockId::from([0u8; 32]), 0, supply).await;
    };
    let known_supply = |w: &Wallet| {
        w.get_asset_metadata(asset_id.clone())
            .unwrap()
            .known_circulating_supply
    };
    let mut supply = MINT_AMOUNT;
    set_supply(supply).await;
    let (first, _) = mint(
        &mut a,
        &a_online,
        &mut b,
        &b_online,
        &asset_id,
        &bridge,
        MINT_AMOUNT,
    )
    .await;
    let rcv = blind_rcv(
        &mut b,
        &b_online,
        None,
        Assignment::Fungible(u64::MAX),
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap();
    assert_eq!(
        transfer_of(&b, &first).receive_utxo,
        transfer_of(&b, &rcv.recipient_id).receive_utxo
    );
    mint_begin(&mut a, &a_online, &asset_id, mint_recipient(&rcv, u64::MAX))
        .await
        .unwrap();
    b.refresh(b_online.clone(), None, vec![], false)
        .await
        .unwrap();
    assert_eq!(
        transfer_status(&mut b, &rcv.recipient_id),
        TransferStatus::Failed
    );
    assert!(
        b.get_received_mint(rcv.recipient_id.clone())
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        b.get_asset_balance(asset_id.clone()).unwrap().settled,
        MINT_AMOUNT
    );
    assert_eq!(known_supply(&a), MINT_AMOUNT);
    assert_eq!(known_supply(&b), MINT_AMOUNT);

    // the bridge releases the first mint and the RGB allocation stays
    supply -= MINT_AMOUNT;
    set_supply(supply).await;
    // the bridge then takes a lock of u64::MAX, and on a new UTXO the same amount is minted
    add_utxos(&mut b, &b_online, 1, None).await;
    let rcv = blind_rcv(
        &mut b,
        &b_online,
        None,
        Assignment::Fungible(u64::MAX),
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap();
    let res = mint_begin(&mut a, &a_online, &asset_id, mint_recipient(&rcv, u64::MAX))
        .await
        .unwrap();
    b.refresh(b_online.clone(), None, vec![], false)
        .await
        .unwrap();
    lock_mint(&bridge, &res, u64::MAX).await;
    supply = supply
        .checked_add(u64::MAX)
        .expect("the bridge holds the first mint");
    set_supply(supply).await;
    mint_end(&mut a, &a_online, &res).await.unwrap();
    let statuses = settle_both(&mut a, &a_online, &mut b, &b_online).await;
    assert_eq!(statuses.last(), Some(&TransferStatus::Settled));
    let mut amounts: Vec<u64> = b
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .iter()
        .flat_map(|u| &u.rgb_allocations)
        .filter(|a| a.asset_id.as_deref() == Some(asset_id.as_str()))
        .map(|a| a.assignment.main_amount())
        .collect();
    amounts.sort();
    assert_eq!(amounts, vec![MINT_AMOUNT, u64::MAX]);
    assert_eq!(known_supply(&a), u64::MAX);
    assert_eq!(known_supply(&b), u64::MAX);
    // the balance caps at u64::MAX
    let balance = b.get_asset_balance(asset_id.clone()).unwrap();
    assert_eq!(
        balance,
        Balance {
            settled: u64::MAX,
            future: u64::MAX,
            spendable: u64::MAX
        }
    );

    // The retry works with holdings above u64::MAX.
    let (mut c, c_online) = funded_wallet(wallet_data(vec![AssetSchema::Bfa]), 1).await;
    add_utxos(&mut b, &b_online, 1, None).await;
    let (_, opid) = mint(&mut a, &a_online, &mut b, &b_online, &asset_id, &bridge, 10).await;
    deploy_reject_list(&reject_list, &[(opid, 0)]).await;
    finalize_evm().await;
    let receive = any_rcv(&mut c, &c_online).await;
    let recipient_map = HashMap::from([(
        asset_id.clone(),
        vec![recipient(&receive.recipient_id, 10, None, PROXY_URL)],
    )]);
    b.send_begin(
        b_online.clone(),
        recipient_map,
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

    // a send of u64::MAX - 1 spends the large allocation only
    let txid = send(
        &mut b,
        &b_online,
        &mut c,
        &c_online,
        &asset_id,
        Assignment::Fungible(u64::MAX - 1),
    )
    .await;
    assert!(!txid.is_empty());
    settle_both(&mut b, &b_online, &mut c, &c_online).await;
    assert_eq!(
        c.get_asset_balance(asset_id.clone()).unwrap().settled,
        u64::MAX - 1
    );
    assert_eq!(
        b.get_asset_balance(asset_id).unwrap().settled,
        MINT_AMOUNT + 11
    );
}

// a checked mint is refused when its UTXO cannot take the allocation, whatever the recipient ID form
#[wasm_bindgen_test]
async fn bfa_checked_mint_utxo_allocations_checked() {
    let _r = ResetMocks;
    let (mut a, a_online, mut b, b_online, bridge, asset_id) =
        minter_and_receiver(2, 1, None).await;
    let before_block = evm_block_number().await + 1000;
    let (res, receive) = begin_checked_mint(
        &mut a,
        &a_online,
        &mut b,
        &b_online,
        &asset_id,
        before_block,
    )
    .await;
    let other_forms = [
        receive.recipient_id.replace(':', "_"),
        format!("./{}", receive.recipient_id),
    ];
    for id in &other_forms {
        assert!(b.get_received_mint(id.clone()).unwrap().is_empty());
    }

    MOCK_MAX_UTXO_ASSET_ALLOCATIONS.set(Some(0));
    lock_mint(&bridge, &res, MINT_AMOUNT).await;
    refresh(&mut b, &b_online).await;
    assert_eq!(
        transfer_status(&mut b, &receive.recipient_id),
        TransferStatus::Failed
    );
    for id in other_forms.into_iter().chain([receive.recipient_id]) {
        assert!(b.get_received_mint(id).unwrap().is_empty());
    }
}

/// Begin a mint to a blinded UTXO of `receiver` and let the receiver check it.
async fn begin_checked_mint(
    minter: &mut Wallet,
    minter_online: &Online,
    receiver: &mut Wallet,
    receiver_online: &Online,
    asset_id: &str,
    before_block: u64,
) -> (MintBeginResult, ReceiveData) {
    let receive = mint_rcv(receiver, receiver_online).await;
    let res = mint_begin_before(
        minter,
        minter_online,
        asset_id,
        mint_recipient(&receive, MINT_AMOUNT),
        before_block,
    )
    .await
    .unwrap();
    receiver
        .refresh(receiver_online.clone(), None, vec![], false)
        .await
        .unwrap();
    assert!(
        receiver
            .get_received_mint(receive.recipient_id.clone())
            .unwrap()
            .len()
            == 1
    );
    (res, receive)
}

#[wasm_bindgen_test]
async fn bfa_mint_begin_reserves_inputs() {
    let (mut a, a_online) =
        funded_wallet(wallet_data(vec![AssetSchema::Bfa, AssetSchema::Ifa]), 5).await;
    let (mut b, b_online) = funded_wallet(wallet_data(vec![AssetSchema::Bfa]), 1).await;
    let bridge = new_evm_address();
    deploy_bridge(&bridge).await;
    let asset_id = a
        .issue_asset_bfa(
            Some(s("BFA")),
            s("Bridged"),
            0,
            2,
            CHAIN_ID,
            s(&bridge),
            None,
            false,
            None,
            false,
        )
        .unwrap()
        .asset_id;

    let rcv = mint_rcv(&mut b, &b_online).await;
    let before_block = evm_block_number().await + 3;
    let res = mint_begin_before(
        &mut a,
        &a_online,
        &asset_id,
        mint_recipient(&rcv, MINT_AMOUNT),
        before_block,
    )
    .await
    .unwrap();
    assert_eq!(
        transfer_status(&mut a, &rcv.recipient_id),
        TransferStatus::Initiated
    );
    let reserved = a.get_reserved_outpoints().unwrap();
    let psbt = Psbt::from_str(&res.psbt).unwrap();
    let txid = psbt.unsigned_tx.compute_txid().to_string();
    assert_eq!(witness_ord(&a, &txid), None);
    assert!(
        psbt.unsigned_tx
            .input
            .iter()
            .all(|i| reserved.contains(&i.previous_output.into())),
        "{reserved:?}"
    );

    // mint_end needs the EVM RPC URL of the chain
    let signed = a.sign_psbt(res.psbt.clone(), None).unwrap();
    let no_evm = a.go_online(go_online_options(false)).await.unwrap();
    let result = a.mint_end(no_evm, signed.clone()).await;
    assert!(
        matches!(result, Err(Error::NoEvmRpcUrl { chain_id: CHAIN_ID })),
        "{result:?}"
    );
    let a_online = a
        .go_online(OnlineOptions {
            evm_chains: evm_chains(2, 1_000_000),
            ..go_online_options(false)
        })
        .await
        .unwrap();

    // a mint is failed only once its lock has expired
    let result = a
        .fail_transfers(a_online.clone(), Some(res.batch_transfer_idx), false, false)
        .await;
    assert!(
        matches!(result, Err(Error::CannotFailBatchTransfer)),
        "{result:?}"
    );
    finalize_evm().await;
    assert!(
        a.fail_transfers(a_online.clone(), Some(res.batch_transfer_idx), false, false)
            .await
            .unwrap()
    );
    assert_eq!(
        transfer_status(&mut a, &rcv.recipient_id),
        TransferStatus::Failed
    );
    assert!(a.get_reserved_outpoints().unwrap().is_empty());
    assert_eq!(witness_ord(&a, &txid), None);
    let result = a.mint_end(a_online.clone(), signed).await;
    assert!(
        matches!(result, Err(Error::CannotEndTransfer { .. })),
        "{result:?}"
    );

    // a burn PSBT does not end a mint
    let ifa = a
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
        .unwrap();
    let burn = a
        .burn_begin(a_online.clone(), ifa.asset_id, 10, None, 1, 1, false)
        .await
        .unwrap();
    let signed = a.sign_psbt(burn.psbt, None).unwrap();
    let result = a.mint_end(a_online.clone(), signed).await;
    assert!(
        matches!(result, Err(Error::WrongOperation { .. })),
        "{result:?}"
    );
    a.fail_transfers(a_online.clone(), burn.batch_transfer_idx, false, true)
        .await
        .unwrap();

    // a failed post leaves no transfer
    let rcv = mint_rcv(&mut b, &b_online).await;
    let before = state_but_bdk(&a);
    rpc_fail(PROXY_URL, "consignment.post");
    let result = mint_begin(
        &mut a,
        &a_online,
        &asset_id,
        mint_recipient(&rcv, MINT_AMOUNT),
    )
    .await;
    clear_rpc_hooks();
    assert!(result.is_err(), "{result:?}");
    assert_eq!(state_but_bdk(&a), before);
    assert!(a.get_reserved_outpoints().unwrap().is_empty());
}

/// A minter with a BFA of `rights` mint rights on a new bridge, and a receiver.
async fn minter_and_receiver(
    rights: u8,
    receiver_utxos: u8,
    reject_list: Option<String>,
) -> (Wallet, Online, Wallet, Online, String, String) {
    let (a, a_online) = funded_wallet(wallet_data(vec![AssetSchema::Bfa]), rights + 1).await;
    let (b, b_online) = funded_wallet(wallet_data(vec![AssetSchema::Bfa]), receiver_utxos).await;
    let bridge = new_evm_address();
    deploy_bridge(&bridge).await;
    let asset_id = a
        .issue_asset_bfa(
            Some(s("BFA")),
            s("Bridged"),
            0,
            rights,
            CHAIN_ID,
            s(&bridge),
            reject_list,
            false,
            None,
            false,
        )
        .unwrap()
        .asset_id;
    (a, a_online, b, b_online, bridge, asset_id)
}

#[wasm_bindgen_test]
async fn bfa_mint_lock_before_block() {
    let (mut a, a_online, mut b, b_online, bridge, asset_id) =
        minter_and_receiver(4, 3, None).await;

    // a lock in the block the mint commits to expires it on both sides
    let before_block = evm_block_number().await + 3;
    let (res, receive) = begin_checked_mint(
        &mut a,
        &a_online,
        &mut b,
        &b_online,
        &asset_id,
        before_block,
    )
    .await;
    evm_mine(5).await;
    record_lock(&bridge, &mint_lock_id(&res), MINT_AMOUNT, before_block).await;
    finalize_evm().await;
    b.refresh(b_online.clone(), None, vec![], false)
        .await
        .unwrap();
    assert_eq!(
        transfer_status(&mut b, &receive.recipient_id),
        TransferStatus::Failed
    );
    let result = mint_end(&mut a, &a_online, &res).await;
    assert!(
        matches!(result, Err(Error::MintLockExpired { ref opid, before_block: block })
            if *opid == res.details.opid && block == before_block),
        "{result:?}"
    );
    assert_eq!(
        transfer_status(&mut a, &receive.recipient_id),
        TransferStatus::Failed
    );
    let mut copy = Wallet::new(a.get_wallet_data(), a.get_keys())
        .await
        .unwrap();
    assert_eq!(
        transfer_status(&mut copy, &receive.recipient_id),
        TransferStatus::Failed
    );
    assert!(copy.get_reserved_outpoints().unwrap().is_empty());
    let result = mint_end(&mut a, &a_online, &res).await;
    assert!(
        matches!(result, Err(Error::CannotEndTransfer { .. })),
        "{result:?}"
    );
    // with no outgoing batch, the mint still expires and no batch comes back
    del_batch(&a, res.batch_transfer_idx);
    let result = mint_end(&mut a, &a_online, &res).await;
    assert!(
        matches!(result, Err(Error::MintLockExpired { ref opid, .. }) if *opid == res.details.opid),
        "{result:?}"
    );
    assert!(
        a.database
            .iter_batch_transfers()
            .unwrap()
            .iter()
            .all(|bt| bt.idx != res.batch_transfer_idx)
    );

    // no lock before the block: the receiver fails the mint once the blocks before it are
    // finalized, the sender when asked to
    let before_block = evm_block_number().await + 3;
    let (res, receive) = begin_checked_mint(
        &mut a,
        &a_online,
        &mut b,
        &b_online,
        &asset_id,
        before_block,
    )
    .await;
    assert_eq!(
        transfer_status(&mut b, &receive.recipient_id),
        TransferStatus::WaitingCounterparty
    );
    evm_mine(3).await;
    finalize_evm().await;
    b.refresh(b_online.clone(), None, vec![], false)
        .await
        .unwrap();
    assert_eq!(
        transfer_status(&mut b, &receive.recipient_id),
        TransferStatus::Failed
    );
    a.refresh(a_online.clone(), None, vec![], false)
        .await
        .unwrap();
    assert_eq!(
        transfer_status(&mut a, &receive.recipient_id),
        TransferStatus::Initiated
    );
    // a mint is of an asset, so no_asset_only keeps it
    a.backup("pw").unwrap();
    let result = a
        .fail_transfers(a_online.clone(), Some(res.batch_transfer_idx), true, false)
        .await;
    assert!(
        matches!(result, Err(Error::CannotFailBatchTransfer)),
        "{result:?}"
    );
    assert_eq!(
        transfer_status(&mut a, &receive.recipient_id),
        TransferStatus::Initiated
    );
    assert!(!a.backup_info().unwrap());
    assert!(
        a.fail_transfers(a_online.clone(), Some(res.batch_transfer_idx), false, false)
            .await
            .unwrap()
    );
    assert_eq!(
        transfer_status(&mut a, &receive.recipient_id),
        TransferStatus::Failed
    );
    assert!(a.backup_info().unwrap());

    // fail_transfers fails a sent mint only once its lock has expired
    let receive = mint_rcv(&mut b, &b_online).await;
    let before_block = evm_block_number().await + 3;
    mint_begin_before(
        &mut a,
        &a_online,
        &asset_id,
        mint_recipient(&receive, MINT_AMOUNT),
        before_block,
    )
    .await
    .unwrap();
    assert!(
        !a.fail_transfers(a_online.clone(), None, false, false)
            .await
            .unwrap()
    );
    assert_eq!(
        transfer_status(&mut a, &receive.recipient_id),
        TransferStatus::Initiated
    );
    evm_mine(3).await;
    finalize_evm().await;
    assert!(
        !a.fail_transfers(a_online.clone(), None, true, false)
            .await
            .unwrap()
    );
    assert_eq!(
        transfer_status(&mut a, &receive.recipient_id),
        TransferStatus::Initiated
    );
    assert!(
        a.fail_transfers(a_online.clone(), None, false, false)
            .await
            .unwrap()
    );
    assert_eq!(
        transfer_status(&mut a, &receive.recipient_id),
        TransferStatus::Failed
    );
}

#[wasm_bindgen_test]
async fn bfa_mint_before_block_too_far() {
    let (mut a, a_online, _, _, bridge, asset_id) = minter_and_receiver(4, 1, None).await;
    let (mut b, b_online) =
        funded_wallet_with(wallet_data(vec![AssetSchema::Bfa]), 3, None, 2, 50).await;

    // a mint committing to a block further than the receiver accepts is refused
    let receive = mint_rcv(&mut b, &b_online).await;
    let before_block = evm_block_number().await + 100;
    mint_begin_before(
        &mut a,
        &a_online,
        &asset_id,
        mint_recipient(&receive, MINT_AMOUNT),
        before_block,
    )
    .await
    .unwrap();
    b.refresh(b_online.clone(), None, vec![], false)
        .await
        .unwrap();
    assert_eq!(
        transfer_status(&mut b, &receive.recipient_id),
        TransferStatus::Failed
    );

    // a closer block is accepted
    let before_block = evm_block_number().await + 25;
    let (_, receive) = begin_checked_mint(
        &mut a,
        &a_online,
        &mut b,
        &b_online,
        &asset_id,
        before_block,
    )
    .await;
    assert_eq!(
        b.get_received_mint(receive.recipient_id)
            .unwrap()
            .remove(0)
            .before_block,
        before_block
    );

    // a further block is accepted when the lock is already recorded
    let receive = mint_rcv(&mut b, &b_online).await;
    let before_block = evm_block_number().await + 100;
    let res = mint_begin_before(
        &mut a,
        &a_online,
        &asset_id,
        mint_recipient(&receive, MINT_AMOUNT),
        before_block,
    )
    .await
    .unwrap();
    record_lock(
        &bridge,
        &mint_lock_id(&res),
        MINT_AMOUNT,
        evm_block_number().await,
    )
    .await;
    b.refresh(b_online.clone(), None, vec![], false)
        .await
        .unwrap();
    assert!(
        b.get_received_mint(receive.recipient_id.clone())
            .unwrap()
            .len()
            == 1
    );
    finalize_evm().await;
    mint_end(&mut a, &a_online, &res).await.unwrap();
    let statuses = settle_both(&mut a, &a_online, &mut b, &b_online).await;
    assert_eq!(statuses.last(), Some(&TransferStatus::Settled));
}

#[wasm_bindgen_test]
async fn bfa_mint_reject_list_not_repeated() {
    let reject_list = new_evm_address();
    deploy_reject_list(&reject_list, &[]).await;
    let (mut a, a_online, mut b, b_online, bridge, asset_id) =
        minter_and_receiver(3, 3, Some(reject_list.clone())).await;

    // a checked mint is not refused by a later reject list
    let rights = mint_right_opouts(&mut a, &asset_id).await.concat();
    let before_block = evm_block_number().await + 1000;
    let (res, _) = begin_checked_mint(
        &mut a,
        &a_online,
        &mut b,
        &b_online,
        &asset_id,
        before_block,
    )
    .await;
    deploy_reject_list_opouts(&reject_list, &rights).await;
    lock_mint(&bridge, &res, MINT_AMOUNT).await;
    mint_end(&mut a, &a_online, &res).await.unwrap();
    let statuses = settle_both(&mut a, &a_online, &mut b, &b_online).await;
    assert_eq!(statuses.last(), Some(&TransferStatus::Settled));

    // a mint whose lock is finalized before the first check is not refused either. The list only
    // grows, so this is another asset with another list
    let reject_list = new_evm_address();
    deploy_reject_list(&reject_list, &[]).await;
    let asset_id = a
        .issue_asset_bfa(
            Some(s("BFA")),
            s("Bridged"),
            0,
            2,
            CHAIN_ID,
            s(&bridge),
            Some(reject_list.clone()),
            false,
            None,
            false,
        )
        .unwrap()
        .asset_id;
    let rights = mint_right_opouts(&mut a, &asset_id).await.concat();
    let receive = mint_rcv(&mut b, &b_online).await;
    let res = mint_begin(
        &mut a,
        &a_online,
        &asset_id,
        mint_recipient(&receive, MINT_AMOUNT),
    )
    .await
    .unwrap();
    lock_mint(&bridge, &res, MINT_AMOUNT).await;
    deploy_reject_list_opouts(&reject_list, &rights).await;
    finalize_evm().await;
    b.refresh(b_online.clone(), None, vec![], false)
        .await
        .unwrap();
    assert_ne!(
        transfer_status(&mut b, &receive.recipient_id),
        TransferStatus::Failed
    );
    mint_end(&mut a, &a_online, &res).await.unwrap();
    let statuses = settle_both(&mut a, &a_online, &mut b, &b_online).await;
    assert_eq!(statuses.last(), Some(&TransferStatus::Settled));
    assert_eq!(b.get_asset_balance(asset_id).unwrap().settled, MINT_AMOUNT);

    // nor is a mint whose lock is recorded but not finalized before the first check. An issue
    // needs empty UTXOs
    let unsigned = a
        .create_utxos_begin(
            a_online.clone(),
            false,
            false,
            Some(2),
            None,
            1,
            true,
            false,
        )
        .await
        .unwrap();
    let signed = a.sign_psbt(unsigned, None).unwrap();
    a.create_utxos_end(a_online.clone(), signed).await.unwrap();
    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    a.full_sync(a_online.clone()).await.unwrap();
    let reject_list = new_evm_address();
    deploy_reject_list(&reject_list, &[]).await;
    let asset_id = a
        .issue_asset_bfa(
            Some(s("BFA")),
            s("Bridged"),
            0,
            2,
            CHAIN_ID,
            s(&bridge),
            Some(reject_list.clone()),
            false,
            None,
            false,
        )
        .unwrap()
        .asset_id;
    let rights = mint_right_opouts(&mut a, &asset_id).await.concat();
    let receive = mint_rcv(&mut b, &b_online).await;
    let res = mint_begin(
        &mut a,
        &a_online,
        &asset_id,
        mint_recipient(&receive, MINT_AMOUNT),
    )
    .await
    .unwrap();
    deploy_reject_list_opouts(&reject_list, &rights).await;
    finalize_evm().await;
    record_lock(
        &bridge,
        &mint_lock_id(&res),
        MINT_AMOUNT,
        evm_block_number().await,
    )
    .await;
    b.refresh(b_online.clone(), None, vec![], false)
        .await
        .unwrap();
    assert_eq!(
        transfer_status(&mut b, &receive.recipient_id),
        TransferStatus::WaitingCounterparty
    );
    assert!(
        b.get_received_mint(receive.recipient_id.clone())
            .unwrap()
            .len()
            == 1
    );
    finalize_evm().await;
    mint_end(&mut a, &a_online, &res).await.unwrap();
    let statuses = settle_both(&mut a, &a_online, &mut b, &b_online).await;
    assert_eq!(statuses.last(), Some(&TransferStatus::Settled));
    assert_eq!(b.get_asset_balance(asset_id).unwrap().settled, MINT_AMOUNT);
}

#[wasm_bindgen_test]
async fn bfa_mint_never_failed_by_clock() {
    let (mut a, a_online, mut b, b_online, bridge, asset_id) =
        minter_and_receiver(3, 2, None).await;
    let receive = witness_rcv(
        &mut b,
        &b_online,
        None,
        Assignment::Fungible(MINT_AMOUNT),
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap();
    let res = mint_begin(
        &mut a,
        &a_online,
        &asset_id,
        witness_mint_recipient(&receive),
    )
    .await
    .unwrap();
    record_lock(
        &bridge,
        &mint_lock_id(&res),
        MINT_AMOUNT,
        evm_block_number().await,
    )
    .await;

    // past the invoice expiration, failing the expired transfers checks the mint and does not
    // fail it, on either side
    let now = crate::utils::now().unix_timestamp();
    edit_batch_transfer(&mut b, receive.batch_transfer_idx, "expiration", now - 1000);
    edit_batch_transfer(&mut a, res.batch_transfer_idx, "expiration", now - 1000);
    assert!(
        b.get_received_mint(receive.recipient_id.clone())
            .unwrap()
            .is_empty()
    );
    assert!(
        !b.fail_transfers(b_online.clone(), None, false, false)
            .await
            .unwrap()
    );
    assert!(
        b.get_received_mint(receive.recipient_id.clone())
            .unwrap()
            .len()
            == 1
    );
    assert_eq!(
        transfer_status(&mut b, &receive.recipient_id),
        TransferStatus::WaitingCounterparty
    );
    let result = b
        .fail_transfers(
            b_online.clone(),
            Some(receive.batch_transfer_idx),
            false,
            false,
        )
        .await;
    assert!(
        matches!(result, Err(Error::CannotFailBatchTransfer)),
        "{result:?}"
    );
    assert!(
        !a.fail_transfers(a_online.clone(), None, false, false)
            .await
            .unwrap()
    );
    assert_eq!(
        transfer_status(&mut a, &receive.recipient_id),
        TransferStatus::Initiated
    );
    finalize_evm().await;
    mint_end(&mut a, &a_online, &res).await.unwrap();
    let statuses = settle_both(&mut a, &a_online, &mut b, &b_online).await;
    assert_eq!(statuses.last(), Some(&TransferStatus::Settled));
    assert_eq!(
        transfer_status(&mut a, &receive.recipient_id),
        TransferStatus::Settled
    );

    // failing an unchecked mint checks it and is denied
    let receive = mint_rcv(&mut b, &b_online).await;
    let res = mint_begin(
        &mut a,
        &a_online,
        &asset_id,
        mint_recipient(&receive, MINT_AMOUNT),
    )
    .await
    .unwrap();
    record_lock(
        &bridge,
        &mint_lock_id(&res),
        MINT_AMOUNT,
        evm_block_number().await,
    )
    .await;
    assert!(
        b.get_received_mint(receive.recipient_id.clone())
            .unwrap()
            .is_empty()
    );
    let result = b
        .fail_transfers(
            b_online.clone(),
            Some(receive.batch_transfer_idx),
            false,
            false,
        )
        .await;
    assert!(
        matches!(result, Err(Error::CannotFailBatchTransfer)),
        "{result:?}"
    );
    assert!(
        b.get_received_mint(receive.recipient_id.clone())
            .unwrap()
            .len()
            == 1
    );
    let copy = Wallet::new(b.get_wallet_data(), b.get_keys())
        .await
        .unwrap();
    assert!(
        copy.get_received_mint(receive.recipient_id.clone())
            .unwrap()
            .len()
            == 1
    );
    assert_eq!(
        transfer_status(&mut b, &receive.recipient_id),
        TransferStatus::WaitingCounterparty
    );
    finalize_evm().await;
    mint_end(&mut a, &a_online, &res).await.unwrap();
    let statuses = settle_both(&mut a, &a_online, &mut b, &b_online).await;
    assert_eq!(statuses.last(), Some(&TransferStatus::Settled));

    // a receive with no mint expires with its invoice
    let receive = witness_rcv(
        &mut b,
        &b_online,
        None,
        Assignment::Fungible(MINT_AMOUNT),
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap();
    edit_batch_transfer(&mut b, receive.batch_transfer_idx, "expiration", now - 1000);
    assert!(
        b.fail_transfers(b_online.clone(), None, false, false)
            .await
            .unwrap()
    );
    assert_eq!(
        transfer_status(&mut b, &receive.recipient_id),
        TransferStatus::Failed
    );
}

#[wasm_bindgen_test]
async fn bfa_mint_is_atomic() {
    let _reset = ResetMocks;
    MOCK_ISSUE_MEDIA.set(Some(test_media()));
    let (mut a, a_online, mut b, b_online, bridge, asset_id) =
        minter_and_receiver(2, 1, None).await;
    assert_no_partial_change(&mut a, "issue_asset_bfa", 0, async |w| {
        w.issue_asset_bfa(
            Some(s("BFA")),
            s("Bridged"),
            0,
            1,
            CHAIN_ID,
            s(&bridge),
            None,
            false,
            None,
            false,
        )
    })
    .await;

    let rcv = blind_rcv_enc(
        &mut b,
        &b_online,
        None,
        Assignment::Fungible(MINT_AMOUNT),
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
        Some(Encryption::Optional),
    )
    .await
    .unwrap();
    let before_block = evm_block_number().await + 1000;
    // the proxy keeps the reservation of an aborted mint's invoice, so the abort uses its own
    let aborted_rcv = mint_rcv(&mut b, &b_online).await;
    assert_aborted_restores(&mut a, "mint_begin", &async |w| {
        mint_begin_before(
            w,
            &a_online,
            &asset_id,
            mint_recipient(&aborted_rcv, MINT_AMOUNT),
            before_block,
        )
        .await
    })
    .await;
    let res = mint_begin_before(
        &mut a,
        &a_online,
        &asset_id,
        mint_recipient(&rcv, MINT_AMOUNT),
        before_block,
    )
    .await
    .unwrap();
    let old = ("11".repeat(32), b"old".to_vec());
    b.media.borrow_mut().insert(old.0.clone(), old.1.clone());
    serve_media("media");
    // a failed refresh forgets the mint it checked and the media it stored
    assert_no_partial_change(&mut b, "refresh", 0, async |w| {
        w.refresh(b_online.clone(), None, vec![], false).await
    })
    .await;
    assert!(
        b.get_received_mint(rcv.recipient_id.clone())
            .unwrap()
            .is_empty()
    );
    assert_eq!(*b.media.borrow(), HashMap::from([old.clone()]));
    b.refresh(b_online.clone(), None, vec![], false)
        .await
        .unwrap();
    clear_rpc_hooks();
    assert!(b.get_received_mint(rcv.recipient_id.clone()).unwrap().len() == 1);
    let stored = (hex::encode(sha256_digest(b"media")), b"media".to_vec());
    assert_eq!(*b.media.borrow(), HashMap::from([old, stored]));
    lock_mint(&bridge, &res, MINT_AMOUNT).await;
    // the supply is read before the broadcast
    spy_rpc();
    clear_rpc_hooks();
    assert_no_partial_change(&mut a, "broadcast", 0, async |w| {
        mint_end(w, &a_online, &res).await
    })
    .await;
    let call = js_sys::Array::from(&rpc_capture("eth_call")).get(0);
    let data = js_sys::Reflect::get(&call, &"data".into()).unwrap();
    assert_eq!(
        data.as_string().as_deref(),
        Some(CIRCULATING_SUPPLY_SELECTOR)
    );
    // a failed supply read still broadcasts and ends the mint
    rpc_hook(
        EVM_RPC_URL,
        "eth_call",
        &format!(
            "if (req[0].data === '{CIRCULATING_SUPPLY_SELECTOR}') throw new TypeError('x'); \
             return res;"
        ),
    );
    assert_no_partial_change(&mut a, "mint_end", 1, async |w| {
        mint_end(w, &a_online, &res).await
    })
    .await;
    mint_end(&mut a, &a_online, &res).await.unwrap();
    clear_rpc_hooks();
    assert_eq!(
        transfer_status(&mut a, &rcv.recipient_id),
        TransferStatus::WaitingConfirmations
    );
}

#[wasm_bindgen_test]
async fn bfa_mint_retry_looks_up_lock() {
    let (mut a, a_online, mut b, b_online, bridge, asset_id) =
        minter_and_receiver(2, 1, None).await;
    let rcv = mint_rcv(&mut b, &b_online).await;
    let key = "mint_dir".to_string();
    let mut transfer: DbTransferActMod = b
        .database
        .iter_transfers()
        .unwrap()
        .into_iter()
        .find(|t| t.recipient_id.as_ref() == Some(&rcv.recipient_id))
        .unwrap()
        .into();
    transfer.receive_dir = ActiveValue::Set(Some(key.clone()));
    b.database.update_transfer(&mut transfer).unwrap();
    let res = mint_begin(
        &mut a,
        &a_online,
        &asset_id,
        mint_recipient(&rcv, MINT_AMOUNT),
    )
    .await
    .unwrap();
    let sent = a
        .get_consignment(transfer_of(&a, &rcv.recipient_id).idx)
        .unwrap();
    assert!(sent.is_some());
    let received = |b: &Wallet| {
        b.get_consignment(transfer_of(b, &rcv.recipient_id).idx)
            .unwrap()
    };

    // checking the mint validates its consignment and saves the locks it waits for
    let v0 = validations();
    refresh(&mut b, &b_online).await;
    assert_eq!(received(&b), sent);
    assert_eq!(
        b.get_received_mint(rcv.recipient_id.clone()).unwrap().len(),
        1
    );
    assert_eq!(
        transfer_status(&mut b, &rcv.recipient_id),
        TransferStatus::WaitingCounterparty
    );
    assert_eq!(validations(), v0 + 1);
    assert!(
        Wallet::new(b.get_wallet_data(), b.get_keys())
            .await
            .unwrap()
            .pending_mint_locks
            .contains_key(&key)
    );

    // a saved entry for other consignment bytes is not used: the consignment is validated again
    let digest = b.pending_mint_locks[&key].consignment_digest.clone();
    b.pending_mint_locks
        .get_mut(&key)
        .unwrap()
        .consignment_digest = "00".repeat(32);
    // bytes the wallet did not check give no consignment
    assert_eq!(received(&b), None);
    refresh(&mut b, &b_online).await;
    assert_eq!(validations(), v0 + 2);
    assert_eq!(
        transfer_status(&mut b, &rcv.recipient_id),
        TransferStatus::WaitingCounterparty
    );
    assert_eq!(b.pending_mint_locks[&key].consignment_digest, digest);

    // until its lock is finalized, a refresh only looks the lock up
    refresh(&mut b, &b_online).await;
    record_lock(
        &bridge,
        &mint_lock_id(&res),
        MINT_AMOUNT,
        evm_block_number().await,
    )
    .await;
    refresh(&mut b, &b_online).await;
    assert_eq!(validations(), v0 + 2);
    assert_eq!(
        transfer_status(&mut b, &rcv.recipient_id),
        TransferStatus::WaitingCounterparty
    );

    // once it is, the consignment is validated again and accepted
    finalize_evm().await;
    refresh(&mut b, &b_online).await;
    assert_eq!(validations(), v0 + 3);
    assert_eq!(
        transfer_status(&mut b, &rcv.recipient_id),
        TransferStatus::WaitingBroadcast
    );
    mint_end(&mut a, &a_online, &res).await.unwrap();
    for _ in 0..3 {
        b.full_sync(b_online.clone()).await.unwrap();
        refresh(&mut b, &b_online).await;
        if transfer_status(&mut b, &rcv.recipient_id) == TransferStatus::WaitingConfirmations {
            break;
        }
    }
    assert_eq!(
        transfer_status(&mut b, &rcv.recipient_id),
        TransferStatus::WaitingConfirmations
    );

    // settlement uses the validated copy: it validates nothing and needs no EVM RPC URL
    assert!(b.received_valid_consignments.contains_key(&key));
    let no_evm = b.go_online(go_online_options(false)).await.unwrap();
    let statuses = settle_both(&mut a, &a_online, &mut b, &no_evm).await;
    assert_eq!(statuses.last(), Some(&TransferStatus::Settled));
    assert_eq!(b.get_asset_balance(asset_id).unwrap().settled, MINT_AMOUNT);
    assert_eq!(validations(), v0 + 3);
}

// the recipient of a send of minted units reads the supply from the bridge before settlement
#[wasm_bindgen_test]
async fn bfa_send_reads_bridge_supply() {
    let (mut a, a_online, mut b, b_online, bridge, asset_id) =
        minter_and_receiver(2, 3, None).await;
    let (mut c, c_online) = funded_wallet(wallet_data(vec![AssetSchema::Bfa]), 1).await;
    // the test bridge gives the word of a zero lock ID and amount as its circulating supply
    record_lock(&bridge, &LockId::from([0u8; 32]), 0, MINT_AMOUNT - 1).await;
    mint(
        &mut a,
        &a_online,
        &mut b,
        &b_online,
        &asset_id,
        &bridge,
        MINT_AMOUNT,
    )
    .await;

    send(
        &mut b,
        &b_online,
        &mut c,
        &c_online,
        &asset_id,
        Assignment::Fungible(30),
    )
    .await;
    let res = c.refresh(c_online, None, vec![], false).await.unwrap();
    let refreshed = res.values().next().unwrap();
    assert!(refreshed.failure.is_none(), "{:?}", refreshed.failure);
    assert_eq!(
        refreshed.updated_status,
        Some(TransferStatus::WaitingConfirmations)
    );
    let metadata = c.get_asset_metadata(asset_id).unwrap();
    assert_eq!(metadata.known_circulating_supply, MINT_AMOUNT);
}

// a mint whose media does not match the contract is not imported, checked or not
#[wasm_bindgen_test]
async fn bfa_mint_media_mismatch_not_imported() {
    let _reset = ResetMocks;
    MOCK_ISSUE_MEDIA.set(Some(test_media()));
    let (mut a, a_online, mut b, b_online, bridge, asset_id) =
        minter_and_receiver(3, 2, None).await;
    assert!(MOCK_ISSUE_MEDIA.with_borrow(|m| m.is_none()));
    let mut mint = async |b: &mut Wallet| {
        let rcv = blind_rcv_enc(
            b,
            &b_online,
            None,
            Assignment::Fungible(MINT_AMOUNT),
            default_rcv_expiration(),
            vec![transport_endpoint(PROXY_URL)],
            Some(Encryption::Optional),
        )
        .await
        .unwrap();
        let res = mint_begin(
            &mut a,
            &a_online,
            &asset_id,
            mint_recipient(&rcv, MINT_AMOUNT),
        )
        .await
        .unwrap();
        (rcv, res)
    };

    // one mint is checked before its lock and its media is not stored
    let (checked_rcv, checked_res) = mint(&mut b).await;
    serve_media("media");
    refresh(&mut b, &b_online).await;
    assert_eq!(
        b.get_received_mint(checked_rcv.recipient_id.clone())
            .unwrap()
            .len(),
        1
    );
    b.media.get_mut().clear();
    let (rcv, res) = mint(&mut b).await;
    lock_mint(&bridge, &checked_res, MINT_AMOUNT).await;
    lock_mint(&bridge, &res, MINT_AMOUNT).await;

    for _ in 0..2 {
        serve_media("other");
        let r = b
            .refresh(b_online.clone(), None, vec![], false)
            .await
            .unwrap();
        for rcv in [&rcv, &checked_rcv] {
            assert!(
                matches!(
                    r[&rcv.batch_transfer_idx].failure,
                    Some(Error::HashMismatch)
                ),
                "{r:?}"
            );
            assert_eq!(
                transfer_status(&mut b, &rcv.recipient_id),
                TransferStatus::WaitingCounterparty
            );
        }
        assert!(b.database.check_asset_exists(asset_id.clone()).is_err());
        assert!(
            b.get_received_mint(rcv.recipient_id.clone())
                .unwrap()
                .is_empty()
        );
    }

    serve_media("media");
    let r = b
        .refresh(b_online.clone(), None, vec![], false)
        .await
        .unwrap();
    clear_rpc_hooks();
    for rcv in [&rcv, &checked_rcv] {
        assert!(r[&rcv.batch_transfer_idx].failure.is_none(), "{r:?}");
        assert_eq!(
            transfer_status(&mut b, &rcv.recipient_id),
            TransferStatus::WaitingBroadcast
        );
    }
}

#[wasm_bindgen_test]
async fn bfa_mint_tx_inputs_spent() {
    let (mut a, a_online, mut b, b_online, bridge, asset_id) =
        minter_and_receiver(2, 1, None).await;
    let rcv = mint_rcv(&mut b, &b_online).await;
    let res = mint_begin(
        &mut a,
        &a_online,
        &asset_id,
        mint_recipient(&rcv, MINT_AMOUNT),
    )
    .await
    .unwrap();
    refresh(&mut b, &b_online).await;
    lock_mint(&bridge, &res, MINT_AMOUNT).await;
    refresh(&mut b, &b_online).await;
    assert_eq!(
        transfer_status(&mut b, &rcv.recipient_id),
        TransferStatus::WaitingBroadcast
    );

    // while the mint TX can still be broadcast, the receive waits for it
    refresh(&mut b, &b_online).await;
    assert_eq!(
        transfer_status(&mut b, &rcv.recipient_id),
        TransferStatus::WaitingBroadcast
    );
    let result = b
        .fail_transfers(b_online.clone(), Some(rcv.batch_transfer_idx), false, false)
        .await;
    assert!(
        matches!(result, Err(Error::CannotFailBatchTransfer)),
        "{result:?}"
    );

    // the minter spends an input of the mint TX elsewhere
    let outpoint = Psbt::from_str(&res.psbt).unwrap().unsigned_tx.input[0].previous_output;
    let script = a
        .bdk_wallet
        .peek_address(KeychainKind::External, 0)
        .script_pubkey();
    let mut builder = a.bdk_wallet.build_tx();
    builder
        .add_utxo(outpoint)
        .unwrap()
        .manually_selected_only()
        .drain_to(script)
        .fee_rate(FeeRate::from_sat_per_vb_u32(1));
    let psbt = builder.finish().unwrap();
    let signed = a.sign_psbt(psbt.to_string(), None).unwrap();
    let tx = Psbt::from_str(&signed).unwrap().extract_tx().unwrap();
    a.indexer().broadcast(&tx).await.unwrap();

    // a confirmed spend fails it, also after a reload that validates the consignment again
    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    let mut b = Wallet::new(b.get_wallet_data(), b.get_keys())
        .await
        .unwrap();
    let b_online = b
        .go_online(OnlineOptions {
            evm_chains: evm_chains(2, 1_000_000),
            ..go_online_options(false)
        })
        .await
        .unwrap();
    let v = validations();
    refresh(&mut b, &b_online).await;
    assert!(validations() > v);
    assert_eq!(
        transfer_status(&mut b, &rcv.recipient_id),
        TransferStatus::Failed
    );
}

#[wasm_bindgen_test]
async fn bfa_mint_invoice_restrictions() {
    let (mut a, a_online) = funded_wallet(wallet_data(vec![AssetSchema::Bfa]), 8).await;
    let (mut b, b_online) = funded_wallet(wallet_data(vec![AssetSchema::Bfa]), 3).await;
    let mut assets = vec![];
    for (ticker, rights) in [("BFA", 4), ("BFB", 2)] {
        let bridge = new_evm_address();
        deploy_bridge(&bridge).await;
        let asset_id = a
            .issue_asset_bfa(
                Some(s(ticker)),
                s("Bridged"),
                0,
                rights,
                CHAIN_ID,
                s(&bridge),
                None,
                false,
                None,
                false,
            )
            .unwrap()
            .asset_id;
        assets.push((asset_id, bridge));
    }
    let [(asset_1, bridge_1), (asset_2, _)] = &assets[..] else {
        unreachable!()
    };
    mint(
        &mut a,
        &a_online,
        &mut b,
        &b_online,
        asset_1,
        bridge_1,
        MINT_AMOUNT,
    )
    .await;

    // a mint of another asset than the invoice's is refused
    let rcv = blind_rcv(
        &mut b,
        &b_online,
        Some(asset_1.clone()),
        Assignment::Fungible(MINT_AMOUNT),
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap();
    mint_begin(
        &mut a,
        &a_online,
        asset_2,
        mint_recipient(&rcv, MINT_AMOUNT),
    )
    .await
    .unwrap();
    b.refresh(b_online.clone(), None, vec![], false)
        .await
        .unwrap();
    assert_eq!(
        transfer_status(&mut b, &rcv.recipient_id),
        TransferStatus::Failed
    );
    assert!(b.get_received_mint(rcv.recipient_id).unwrap().is_empty());

    // a mint that keeps the rules passes the receive checks
    let rcv = blind_rcv(
        &mut b,
        &b_online,
        Some(asset_1.clone()),
        Assignment::Fungible(MINT_AMOUNT),
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap();
    mint_begin(
        &mut a,
        &a_online,
        asset_1,
        mint_recipient(&rcv, MINT_AMOUNT),
    )
    .await
    .unwrap();
    b.refresh(b_online.clone(), None, vec![], false)
        .await
        .unwrap();
    assert_eq!(
        b.get_received_mint(rcv.recipient_id)
            .unwrap()
            .remove(0)
            .amount,
        MINT_AMOUNT
    );
}

/// A recipient of a mint right.
fn mint_right_recipient(receive: &ReceiveData, sat: Option<u64>) -> Recipient {
    Recipient {
        assignment: Assignment::MintRight,
        ..recipient(&receive.recipient_id, 0, sat, PROXY_URL)
    }
}

fn issue_bfa(wallet: &mut Wallet, rights: u8, bridge: &str) -> String {
    wallet
        .issue_asset_bfa(
            Some(s("BFA")),
            s("Bridged"),
            0,
            rights,
            CHAIN_ID,
            s(bridge),
            None,
            false,
            None,
            false,
        )
        .unwrap()
        .asset_id
}

/// The number of mint rights of `asset_id` on each UTXO that holds one.
async fn rights_by_utxo(wallet: &mut Wallet, asset_id: &str) -> Vec<usize> {
    wallet
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .iter()
        .map(|u| {
            u.rgb_allocations
                .iter()
                .filter(|a| {
                    a.asset_id.as_deref() == Some(asset_id) && a.assignment == Assignment::MintRight
                })
                .count()
        })
        .filter(|n| *n > 0)
        .collect()
}

async fn any_rcv(wallet: &mut Wallet, online: &Online) -> ReceiveData {
    blind_rcv(
        wallet,
        online,
        None,
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap()
}

async fn mint_right_rcv(
    wallet: &mut Wallet,
    online: &Online,
    asset_id: &str,
) -> Result<ReceiveData, Error> {
    blind_rcv(
        wallet,
        online,
        Some(asset_id.to_string()),
        Assignment::MintRight,
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
}

/// Send `asset_id` to `recipients`. Before the send ends, inspect its fascia with and without the
/// wallet against the BFA schema. Return the types of its transitions and the TXID.
async fn send_inspecting_schema_rules(
    wallet: &mut Wallet,
    online: &Online,
    asset_id: &str,
    recipients: Vec<Recipient>,
) -> (Vec<TypeOfTransition>, String) {
    let begin = wallet
        .send_begin(
            online.clone(),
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
        .unwrap();
    let types = inspect_schema_rules(
        wallet,
        &begin.psbt,
        &begin.details.fascia,
        begin.details.entropy,
        asset_id,
        AssetSchema::Bfa,
    );
    let signed = wallet.sign_psbt(begin.psbt, None).unwrap();
    let txid = wallet.send_end(online.clone(), signed).await.unwrap().txid;
    (types, txid)
}

// one mint right of the sender goes to several recipients
#[wasm_bindgen_test]
async fn bfa_send_mint_right() {
    let bridge = new_evm_address();
    deploy_bridge(&bridge).await;
    let (mut a, a_online) = funded_wallet(wallet_data(vec![AssetSchema::Bfa]), 3).await;
    let (mut b, b_online) = funded_wallet(wallet_data(vec![AssetSchema::Bfa]), 3).await;
    let asset_id = issue_bfa(&mut a, 2, &bridge);

    let r1 = any_rcv(&mut b, &b_online).await;
    let r2 = any_rcv(&mut b, &b_online).await;
    let rw = witness_rcv(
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
        mint_right_recipient(&r1, None),
        mint_right_recipient(&r2, None),
        mint_right_recipient(&rw, Some(1000)),
    ];
    // the transitions follow the schema, and only propagate transitions move the mint right
    let (types, txid) =
        send_inspecting_schema_rules(&mut a, &a_online, &asset_id, recipients).await;
    assert!(!types.is_empty());
    assert!(types.iter().all(|t| *t == TypeOfTransition::Propagate));
    let inspection = inspect_consignment(
        &a.get_send_consignment(&asset_id, &txid).unwrap(),
        BundleFilter::All,
    )
    .unwrap();
    assert_eq!(inspection.asset_schema, AssetSchema::Bfa);
    assert_eq!(inspection.witnesses.len(), 1);
    let transitions = &inspection.witnesses[0].operations[0].transitions;
    assert!(!transitions.is_empty());
    assert!(
        transitions
            .iter()
            .all(|t| t.r#type == TypeOfTransition::Propagate)
    );

    refresh(&mut b, &b_online).await;
    refresh(&mut a, &a_online).await;
    refresh(&mut b, &b_online).await;
    assert_eq!(
        transfer_status(&mut b, &r1.recipient_id),
        TransferStatus::WaitingConfirmations
    );
    let send_transfers = |wallet: &Wallet| -> Vec<crate::wallet::Transfer> {
        wallet
            .list_transfers(AssetFilter::Id(asset_id.clone()), TransferScope::All)
            .unwrap()
            .into_iter()
            .filter(|t| t.kind == TransferKind::Send && t.txid.as_ref() == Some(&txid))
            .collect()
    };
    let transfers = send_transfers(&a);
    assert_eq!(transfers.len(), 3);
    assert!(
        transfers
            .iter()
            .all(|t| t.status == TransferStatus::WaitingConfirmations)
    );
    assert_eq!(b.list_assets(vec![]).unwrap().bfa.unwrap().len(), 1);
    assert_eq!(
        b.get_asset_balance(asset_id.clone()).unwrap(),
        Balance {
            settled: 0,
            future: 0,
            spendable: 0,
        }
    );

    settle_both(&mut a, &a_online, &mut b, &b_online).await;
    let transfers = send_transfers(&a);
    assert_eq!(transfers.len(), 3);
    for t in &transfers {
        assert_eq!(t.status, TransferStatus::Settled);
        assert!(t.change_utxos.is_empty());
        assert_eq!(t.requested_assignment, Some(Assignment::MintRight));
        assert!(t.assignments.is_empty());
    }
    let received: Vec<crate::wallet::Transfer> = b
        .list_transfers(AssetFilter::Id(asset_id.clone()), TransferScope::All)
        .unwrap()
        .into_iter()
        .filter(|t| t.kind == TransferKind::ReceiveBlind)
        .collect();
    assert_eq!(received.len(), 2);
    assert!(
        received
            .iter()
            .all(|t| t.assignments == vec![Assignment::MintRight])
    );
    assert_eq!(mint_rights(&mut b, &asset_id).await, 3);
    assert_eq!(mint_rights(&mut a, &asset_id).await, 1);

    // the sender keeps its last mint right
    let rcv = mint_rcv(&mut b, &b_online).await;
    assert!(matches!(
        mint_begin(
            &mut a,
            &a_online,
            &asset_id,
            mint_recipient(&rcv, MINT_AMOUNT)
        )
        .await,
        Err(Error::LastMintRight)
    ));

    // the receiver mints with a received mint right
    add_utxos(&mut b, &b_online, 1, None).await;
    mint(
        &mut b,
        &b_online,
        &mut a,
        &a_online,
        &asset_id,
        &bridge,
        MINT_AMOUNT,
    )
    .await;
    assert_eq!(
        a.get_asset_balance(asset_id.clone()).unwrap().settled,
        MINT_AMOUNT
    );
    assert_eq!(mint_rights(&mut b, &asset_id).await, 2);
}

// a received mint right mints with the stored media
#[wasm_bindgen_test]
async fn bfa_mint_posts_stored_media() {
    let _reset = ResetMocks;
    MOCK_ISSUE_MEDIA.set(Some(test_media()));
    let (mut a, a_online, mut b, b_online, bridge, asset_id) =
        minter_and_receiver(3, 3, None).await;
    let (mut c, c_online) = funded_wallet(wallet_data(vec![AssetSchema::Bfa]), 1).await;
    // b needs two mint rights, as a minter keeps its last one
    let mut recipients = vec![];
    for _ in 0..2 {
        let rcv = blind_rcv_enc(
            &mut b,
            &b_online,
            None,
            Assignment::Any,
            default_rcv_expiration(),
            vec![transport_endpoint(PROXY_URL)],
            Some(Encryption::Optional),
        )
        .await
        .unwrap();
        recipients.push(mint_right_recipient(&rcv, None));
    }
    send_recipients(&mut a, &a_online, &asset_id, recipients).await;
    serve_media("media");
    refresh(&mut b, &b_online).await;
    clear_rpc_hooks();
    settle_both(&mut a, &a_online, &mut b, &b_online).await;
    let digest = hex::encode(sha256_digest(b"media"));
    assert_eq!(b.media.borrow().get(&digest), Some(&b"media".to_vec()));
    assert_eq!(mint_rights(&mut b, &asset_id).await, 2);

    // no hook: c gets the media that b posted
    add_utxos(&mut b, &b_online, 1, None).await;
    mint(
        &mut b,
        &b_online,
        &mut c,
        &c_online,
        &asset_id,
        &bridge,
        MINT_AMOUNT,
    )
    .await;
    assert_eq!(c.media.borrow().get(&digest), Some(&b"media".to_vec()));
    assert_eq!(c.list_asset_media(asset_id.clone()).unwrap().len(), 1);
}

// a UTXO receives at most one mint right of an asset
#[wasm_bindgen_test]
async fn bfa_receive_mint_right_on_utxo_with_one() {
    let (mut a, a_online) = funded_wallet(wallet_data(vec![AssetSchema::Bfa]), 5).await;
    let (mut b, b_online) = funded_wallet(wallet_data(vec![AssetSchema::Bfa]), 1).await;
    let asset_id = issue_bfa(&mut a, 4, BRIDGE);

    // two invoices on the only UTXO of the receiver
    let i1 = any_rcv(&mut b, &b_online).await;
    let i2 = any_rcv(&mut b, &b_online).await;
    send_recipients(
        &mut a,
        &a_online,
        &asset_id,
        vec![mint_right_recipient(&i1, None)],
    )
    .await;
    refresh(&mut b, &b_online).await;
    refresh(&mut a, &a_online).await;
    refresh(&mut b, &b_online).await;
    assert_eq!(
        transfer_status(&mut b, &i1.recipient_id),
        TransferStatus::WaitingConfirmations
    );

    // the second mint right is refused
    send_recipients(
        &mut a,
        &a_online,
        &asset_id,
        vec![mint_right_recipient(&i2, None)],
    )
    .await;
    settle_both(&mut a, &a_online, &mut b, &b_online).await;
    assert_eq!(
        transfer_status(&mut b, &i2.recipient_id),
        TransferStatus::Failed
    );
    assert_eq!(
        transfer_of(&a, &i2.recipient_id).status,
        TransferStatus::Failed
    );
    assert_eq!(
        transfer_status(&mut b, &i1.recipient_id),
        TransferStatus::Settled
    );
    assert_eq!(
        transfer_of(&a, &i1.recipient_id).status,
        TransferStatus::Settled
    );

    // no UTXO is left for a mint-right invoice
    assert!(matches!(
        mint_right_rcv(&mut b, &b_online, &asset_id).await,
        Err(Error::InsufficientAllocationSlots)
    ));

    // a mint right paid to an Any invoice on the UTXO is refused too
    let i3 = any_rcv(&mut b, &b_online).await;
    send_recipients(
        &mut a,
        &a_online,
        &asset_id,
        vec![mint_right_recipient(&i3, None)],
    )
    .await;
    settle_both(&mut a, &a_online, &mut b, &b_online).await;
    assert_eq!(
        transfer_status(&mut b, &i3.recipient_id),
        TransferStatus::Failed
    );
    let held: Vec<_> = b
        .list_unspents(None, true, true)
        .await
        .unwrap()
        .into_iter()
        .filter(|u| !u.rgb_allocations.is_empty())
        .collect();
    assert_eq!(held.len(), 1);
    assert_eq!(
        held[0]
            .rgb_allocations
            .iter()
            .map(|a| a.assignment.clone())
            .collect::<Vec<_>>(),
        vec![Assignment::MintRight]
    );

    // a new UTXO takes one mint-right invoice
    add_utxos(&mut b, &b_online, 1, None).await;
    let i4 = mint_right_rcv(&mut b, &b_online, &asset_id).await.unwrap();
    assert_eq!(
        Invoice::new(i4.invoice.clone())
            .unwrap()
            .invoice_data()
            .assignment,
        Assignment::MintRight
    );
    assert!(matches!(
        mint_right_rcv(&mut b, &b_online, &asset_id).await,
        Err(Error::InsufficientAllocationSlots)
    ));
    send_recipients(
        &mut a,
        &a_online,
        &asset_id,
        vec![mint_right_recipient(&i4, None)],
    )
    .await;
    settle_both(&mut a, &a_online, &mut b, &b_online).await;
    assert_eq!(
        transfer_status(&mut b, &i4.recipient_id),
        TransferStatus::Settled
    );
    assert_eq!(rights_by_utxo(&mut b, &asset_id).await, vec![1, 1]);
}

/// Wallet A with 2 UTXOs, each holding a mint right of a new BFA, and wallet N with 1000 of a new
/// NIA. A's UTXOs hold `size` sats.
async fn rights_and_nia(size: Option<u32>) -> (Wallet, Online, String, Wallet, Online, String) {
    let (mut a, a_online) = funded_wallet_with(
        wallet_data(vec![AssetSchema::Nia, AssetSchema::Bfa]),
        2,
        size,
        2,
        1_000_000,
    )
    .await;
    let bfa = issue_bfa(&mut a, 2, BRIDGE);
    let (n, n_online) = funded_wallet(wallet_data(vec![AssetSchema::Nia]), 3).await;
    let nia = n
        .issue_asset_nia(s("NIA"), s("Plain"), 0, vec![1000])
        .unwrap()
        .asset_id;
    (a, a_online, bfa, n, n_online, nia)
}

// the mint rights a send moves go each to its own UTXO
#[wasm_bindgen_test]
async fn bfa_moved_mint_rights_on_separate_utxos() {
    let (mut a, a_online, bfa, mut n, n_online, nia) = rights_and_nia(None).await;
    assert_eq!(rights_by_utxo(&mut a, &bfa).await, vec![1, 1]);
    send_and_settle(&mut n, &n_online, &mut a, &a_online, &nia, 100).await;
    send_and_settle(&mut n, &n_online, &mut a, &a_online, &nia, 100).await;
    let colored: Vec<_> = a
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .into_iter()
        .filter(|u| !u.rgb_allocations.is_empty())
        .collect();
    assert_eq!(colored.len(), 2);
    assert!(colored.iter().all(|u| u.rgb_allocations.len() == 2));

    add_utxos(&mut a, &a_online, 2, None).await;
    send_and_settle(&mut a, &a_online, &mut n, &n_online, &nia, 150).await;
    assert_eq!(rights_by_utxo(&mut a, &bfa).await, vec![1, 1]);
    assert_eq!(a.get_asset_balance(nia).unwrap().settled, 50);
}

// a moved mint right needs a UTXO without one when the send has no BTC change
#[wasm_bindgen_test]
async fn bfa_moved_mint_right_no_btc_change() {
    let (mut a, a_online, bfa, mut n, n_online, nia) = rights_and_nia(Some(400)).await;
    let rs = any_rcv(&mut a, &a_online).await;
    send_recipients(
        &mut n,
        &n_online,
        &nia,
        vec![recipient(&rs.recipient_id, 100, None, PROXY_URL)],
    )
    .await;
    settle_both(&mut n, &n_online, &mut a, &a_online).await;
    let s_utxo = transfer_of(&a, &rs.recipient_id).receive_utxo.unwrap();
    let colored: Vec<_> = a
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .into_iter()
        .filter(|u| !u.rgb_allocations.is_empty())
        .collect();
    assert_eq!(colored.len(), 2);
    for u in &colored {
        let rights = u
            .rgb_allocations
            .iter()
            .filter(|a| a.assignment == Assignment::MintRight)
            .count();
        assert_eq!(rights, 1);
        let expected = if u.utxo.outpoint == s_utxo { 2 } else { 1 };
        assert_eq!(u.rgb_allocations.len(), expected);
    }

    // the other UTXO holds a mint right, so the moved one has no destination
    let rr = any_rcv(&mut n, &n_online).await;
    let recipient_map = HashMap::from([(
        nia.clone(),
        vec![recipient(&rr.recipient_id, 50, None, PROXY_URL)],
    )]);
    let res = a
        .send_begin(
            a_online.clone(),
            recipient_map,
            false,
            1,
            1,
            default_send_expiration(),
            Some(transport_endpoint(PROXY_URL)),
            None,
            false,
        )
        .await;
    assert!(
        matches!(res, Err(Error::InsufficientAllocationSlots)),
        "{res:?}"
    );

    add_utxos(&mut a, &a_online, 1, Some(400)).await;
    send_recipients(
        &mut a,
        &a_online,
        &nia,
        vec![recipient(&rr.recipient_id, 50, None, PROXY_URL)],
    )
    .await;
    settle_both(&mut a, &a_online, &mut n, &n_online).await;
    let rights = rights_by_utxo(&mut a, &bfa).await;
    assert!(rights.iter().all(|r| *r == 1));
    assert_eq!(rights.iter().sum::<usize>(), 2);
    assert!(
        a.list_unspents(None, false, true)
            .await
            .unwrap()
            .iter()
            .all(|u| u.utxo.outpoint != s_utxo)
    );
    assert_eq!(a.get_asset_balance(nia).unwrap().settled, 50);
}

// A mint provided out-of-band is refused before it is checked.
#[wasm_bindgen_test]
async fn out_of_band_mint_refused() {
    let (mut a, a_online) = funded_wallet(wallet_data(vec![AssetSchema::Bfa]), 3).await;
    let (mut b, b_online) = funded_wallet(wallet_data(vec![AssetSchema::Bfa]), 2).await;
    let bridge = new_evm_address();
    deploy_bridge(&bridge).await;
    let asset_id = issue_bfa(&mut a, 2, &bridge);

    // the minter posts to a proxy, so the test reserves the out-of-band invoice there
    let exp = default_rcv_expiration();
    let rcv = blind_rcv(
        &mut b,
        &b_online,
        None,
        Assignment::Fungible(MINT_AMOUNT),
        exp,
        vec![],
    );
    let rcv = rcv.await.unwrap();
    let invoice_id = crate::encryption::invoice_id(&rcv.recipient_id, &rcv.public_key);
    let proxy = crate::api::proxy_v1::ProxyClient::new(PROXY_URL).unwrap();
    let expiration = rcv.expiration_timestamp.to_string();
    let reserved = proxy.prepare_invoice(&invoice_id, &expiration, &rcv.public_key, 1, None);
    assert!(reserved.await.unwrap().error.is_none());
    let res = mint_begin(
        &mut a,
        &a_online,
        &asset_id,
        mint_recipient(&rcv, MINT_AMOUNT),
    );
    let txid = Psbt::from_str(&res.await.unwrap().psbt)
        .unwrap()
        .unsigned_tx
        .compute_txid()
        .to_string();
    let bytes = a.get_send_consignment(&asset_id, &txid).unwrap();

    let res = b.provide_out_of_band_consignment(b_online.clone(), &bytes, vec![]);
    let status = &res.await.unwrap()[&rcv.batch_transfer_idx].updated_status;
    assert_eq!(status, &Some(TransferStatus::Failed));
    assert!(b.get_received_mint(rcv.recipient_id).unwrap().is_empty());
}
