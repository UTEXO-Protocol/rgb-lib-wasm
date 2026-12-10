//! Receive tests that use crate internals.

use std::{collections::HashMap, str::FromStr};

use wasm_bindgen_test::*;

use super::offline::test_wallet::assert_no_partial_change;
use super::offline::{
    MOCK_ISSUE_MEDIA, MOCK_MAX_TRANSPORT_ENDPOINTS, PROXY_CLOCK_SKEW_MARGIN_SECS,
};
use super::online::assert_abort_restores;
use super::test_bfa::funded_wallet;
use super::test_bfa::utils::*;
use super::test_invoice_reuse::reusable_receive;
use super::test_send::{ResetMocks, park_on_safe_height, send_out_of_band, test_media};
use crate::database::memory_db::{ActiveValue, DbBatchTransferActMod};
use crate::utils::BROADCAST_TXIDS;
use bdk_wallet::KeychainKind;
use rgb_lib_wasm::bitcoin::psbt::Psbt;
use rgb_lib_wasm::keys::{WitnessVersion, generate_keys};
use rgb_lib_wasm::no_wallet::script_buf_from_recipient_id;
use rgb_lib_wasm::wallet::{AssetFilter, Outpoint, SyncStrategy, TransferKind, TransferScope};
use rgb_lib_wasm::wallet::{
    Balance, DatabaseType, Online, ReceiveData, Recipient, RefreshResult, SinglesigKeys, Wallet,
    WalletData,
};
use rgb_lib_wasm::{
    AssetSchema, Assignment, BitcoinNetwork, Encryption, Error, FileContent, ReceiveAmountPolicy,
    RgbTransfer, RgbTxid, TransferStatus, bitcoin::Amount,
};

fn test_wallet_data(schemas: Vec<AssetSchema>) -> (WalletData, SinglesigKeys) {
    let keys = generate_keys(BitcoinNetwork::Regtest, WitnessVersion::Taproot);
    (
        WalletData {
            data_dir: "/tmp/rgb_receive".to_string(),
            bitcoin_network: BitcoinNetwork::Regtest,
            database_type: DatabaseType::Sqlite,
            max_allocations_per_utxo: 5,
            supported_schemas: schemas,
            allow_reckless_schemas: false,
            address_reuse_vanilla: false,
            address_reuse_colored_auto: false,
        },
        SinglesigKeys::from_keys(&keys, None),
    )
}

pub(super) async fn new_wallet() -> (Wallet, Online) {
    let (wd, keys) = test_wallet_data(vec![AssetSchema::Nia]);
    let mut wallet = Wallet::new(wd, keys).await.unwrap();
    let online = wallet.go_online(go_online_options(false)).await.unwrap();
    (wallet, online)
}

async fn sender() -> (Wallet, Online) {
    let (mut wallet, online) = new_wallet().await;
    fund_and_sync(&mut wallet, &online, "1.0").await;
    create_utxos(&mut wallet, &online, 10).await;
    (wallet, online)
}

fn issue(wallet: &Wallet) -> String {
    wallet
        .issue_asset_nia("TST".to_string(), "Test".to_string(), 0, vec![1000])
        .unwrap()
        .asset_id
}

// Begin, sign and end a send.
async fn begin_end(
    wallet: &mut Wallet,
    online: &Online,
    map: HashMap<String, Vec<Recipient>>,
    donation: bool,
) -> (String, String) {
    let unsigned = wallet
        .send_begin(
            online.clone(),
            map,
            donation,
            1,
            1,
            default_send_expiration(),
            Some(transport_endpoint(PROXY_URL)),
            None,
            false,
        )
        .await
        .unwrap()
        .psbt;
    let signed = wallet.sign_psbt(unsigned, None).unwrap();
    let txid = Psbt::from_str(&signed)
        .unwrap()
        .unsigned_tx
        .compute_txid()
        .to_string();
    wallet
        .send_end(online.clone(), signed.clone())
        .await
        .unwrap();
    (signed, txid)
}

fn vout_paying(signed: &str, recipient_id: &str) -> u32 {
    let script = script_buf_from_recipient_id(recipient_id.to_string())
        .unwrap()
        .unwrap();
    Psbt::from_str(signed)
        .unwrap()
        .unsigned_tx
        .output
        .iter()
        .position(|o| o.script_pubkey == script)
        .unwrap() as u32
}

fn save(consignment: &RgbTransfer) -> Vec<u8> {
    let mut bytes = vec![];
    consignment.save(&mut bytes).unwrap();
    bytes
}

fn waiting_for_tx(wallet: &Wallet, rid: &str) -> bool {
    matches!(
        transfer_of(wallet, rid).status,
        TransferStatus::WaitingBroadcast | TransferStatus::WaitingConfirmations
    )
}

async fn receive_witness(wallet: &mut Wallet, online: &Online, amount: u64, url: &str) -> String {
    witness_rcv(
        wallet,
        online,
        None,
        Assignment::Fungible(amount),
        default_rcv_expiration(),
        vec![transport_endpoint(url)],
    )
    .await
    .unwrap()
    .recipient_id
}

// a policy that checks the amount needs a requested amount, before a UTXO or address is used
#[wasm_bindgen_test]
async fn receive_amount_policy_needs_an_amount() {
    use ReceiveAmountPolicy::*;
    let (mut wallet, online) = new_wallet().await;
    let revealed = |w: &Wallet| w.bdk_wallet.spk_index().last_revealed_indices();
    let before = revealed(&wallet);
    for (assignment, policy) in [
        (Assignment::Any, Exact),
        (Assignment::Any, AtLeast),
        (Assignment::Fungible(0), Exact),
    ] {
        for witness in [false, true] {
            let res = rcv_with_policy(&mut wallet, &online, witness, assignment.clone(), policy);
            assert_eq!(res.await.err(), Some(Error::NoReceiveAmount));
        }
    }
    assert_eq!(revealed(&wallet), before);
    let transfers = wallet.list_transfers(AssetFilter::AnyOrNone, TransferScope::All);
    assert!(transfers.unwrap().is_empty());
}

#[wasm_bindgen_test]
async fn witness_receive_locates_payment() {
    let (mut wallet_a, online_a) = sender().await;
    let asset_id = issue(&wallet_a);
    let (mut wallet_b, online_b) = new_wallet().await;

    // the first receive has an unreachable proxy before the working one, so it needs a raised limit
    let endpoints = vec![
        "rpc://127.0.0.1:1/json-rpc".to_string(),
        transport_endpoint(PROXY_URL),
    ];
    MOCK_MAX_TRANSPORT_ENDPOINTS.set(Some(2));
    let first = witness_rcv(
        &mut wallet_b,
        &online_b,
        None,
        Assignment::Fungible(66),
        default_rcv_expiration(),
        endpoints,
    )
    .await;
    MOCK_MAX_TRANSPORT_ENDPOINTS.set(None);
    let first = first.unwrap();
    let mut rids = vec![first.recipient_id];
    for amount in [34, 10] {
        rids.push(receive_witness(&mut wallet_b, &online_b, amount, PROXY_URL).await);
    }
    let map = HashMap::from([(
        asset_id.clone(),
        vec![
            recipient(&rids[0], 66, Some(2000), PROXY_URL),
            recipient(&rids[1], 34, Some(1500), PROXY_URL),
        ],
    )]);
    let (signed, txid) = begin_end(&mut wallet_a, &online_a, map, false).await;
    let idxs: Vec<i32> = rids
        .iter()
        .map(|rid| transfer_of(&wallet_b, rid).batch_transfer_idx)
        .collect();
    let consignment = |w: &Wallet| w.get_consignment(transfer_of(w, &rids[0]).idx).unwrap();
    let sent = consignment(&wallet_a);
    assert!(sent.is_some());
    // no consignment before it arrives
    assert_eq!(consignment(&wallet_b), None);

    // a failed lookup keeps each receive pending
    rpc_fail(PROXY_URL, "transfer.list");
    let res = wallet_b
        .refresh(online_b.clone(), None, vec![], false)
        .await;
    clear_rpc_hooks();
    let res = res.unwrap();
    for (rid, idx) in rids.iter().zip(&idxs) {
        assert!(matches!(
            res[idx].failure,
            Some(Error::ProxyUnreachable { .. })
        ));
        assert_eq!(
            transfer_of(&wallet_b, rid).status,
            TransferStatus::WaitingCounterparty
        );
    }

    // the retry succeeds, through the second proxy for the first receive
    let res = wallet_b
        .refresh(online_b.clone(), None, vec![], false)
        .await
        .unwrap();
    for idx in &idxs {
        assert!(res[idx].failure.is_none());
    }
    for rid in &rids[..2] {
        let transfer = transfer_of(&wallet_b, rid);
        assert!(waiting_for_tx(&wallet_b, rid));
        assert_eq!(transfer.kind, TransferKind::ReceiveWitness);
        assert_eq!(transfer.txid, Some(txid.clone()));
    }
    assert_eq!(consignment(&wallet_b), sent);
    // nothing was sent to the third invoice
    assert_eq!(
        transfer_of(&wallet_b, &rids[2]).status,
        TransferStatus::WaitingCounterparty
    );

    settle(&mut wallet_b, &online_b, &rids[..2]).await;
    assert_eq!(consignment(&wallet_b), sent);
    for (rid, amount) in rids.iter().zip([66, 34]) {
        let transfer = transfer_of(&wallet_b, rid);
        assert_eq!(transfer.status, TransferStatus::Settled);
        assert_eq!(transfer.assignments, vec![Assignment::Fungible(amount)]);
        let utxo = transfer.receive_utxo.unwrap();
        assert_eq!(utxo.txid, txid);
        assert_eq!(utxo.vout, vout_paying(&signed, rid));
    }
    assert_eq!(
        wallet_b
            .get_asset_balance(asset_id.clone())
            .unwrap()
            .settled,
        100
    );

    // a send of 77 spends both receive UTXOs
    let rid_back = receive_witness(&mut wallet_a, &online_a, 77, PROXY_URL).await;
    let map = HashMap::from([(
        asset_id.clone(),
        vec![recipient(&rid_back, 77, Some(1000), PROXY_URL)],
    )]);
    let (signed_back, txid_back) = begin_end(&mut wallet_b, &online_b, map, false).await;
    let inputs: Vec<_> = Psbt::from_str(&signed_back)
        .unwrap()
        .unsigned_tx
        .input
        .iter()
        .map(|i| i.previous_output)
        .collect();
    for rid in &rids[..2] {
        let utxo = transfer_of(&wallet_b, rid).receive_utxo.unwrap();
        assert!(
            inputs
                .iter()
                .any(|i| i.txid.to_string() == utxo.txid && i.vout == utxo.vout)
        );
    }
    refresh(&mut wallet_a, &online_a).await;
    settle(&mut wallet_a, &online_a, &[rid_back.clone()]).await;
    assert_eq!(
        transfer_of(&wallet_a, &rid_back).status,
        TransferStatus::Settled
    );
    let sent = |w: &Wallet, txid: &str| {
        w.list_transfers(AssetFilter::Id(asset_id.clone()), TransferScope::All)
            .unwrap()
            .into_iter()
            .find(|t| t.txid.as_deref() == Some(txid))
            .unwrap()
            .status
    };
    for _ in 0..3 {
        mine_blocks(1).await;
        wait_for_esplora_sync().await;
        full_sync(&mut wallet_b, &online_b).await;
        refresh(&mut wallet_b, &online_b).await;
    }
    assert_eq!(sent(&wallet_b, &txid_back), TransferStatus::Settled);
    assert_eq!(
        wallet_b
            .get_asset_balance(asset_id.clone())
            .unwrap()
            .settled,
        23
    );

    // a send of 40 spends the UTXO that received the 77
    let rid_3 = receive_witness(&mut wallet_b, &online_b, 40, PROXY_URL).await;
    let map = HashMap::from([(
        asset_id.clone(),
        vec![recipient(&rid_3, 40, Some(1000), PROXY_URL)],
    )]);
    let (signed_3, txid_3) = begin_end(&mut wallet_a, &online_a, map, false).await;
    let utxo = transfer_of(&wallet_a, &rid_back).receive_utxo.unwrap();
    assert!(
        Psbt::from_str(&signed_3)
            .unwrap()
            .unsigned_tx
            .input
            .iter()
            .any(|i| i.previous_output.txid.to_string() == utxo.txid
                && i.previous_output.vout == utxo.vout)
    );
    refresh(&mut wallet_b, &online_b).await;
    refresh(&mut wallet_a, &online_a).await;
    settle(&mut wallet_b, &online_b, &[rid_3.clone()]).await;
    assert_eq!(
        transfer_of(&wallet_b, &rid_3).status,
        TransferStatus::Settled
    );
    for _ in 0..3 {
        if sent(&wallet_a, &txid_3) == TransferStatus::Settled {
            break;
        }
        mine_blocks(1).await;
        wait_for_esplora_sync().await;
        full_sync(&mut wallet_a, &online_a).await;
        refresh(&mut wallet_a, &online_a).await;
    }
    assert_eq!(sent(&wallet_a, &txid_3), TransferStatus::Settled);
}

// draining a wallet with a witness receive in flight syncs first and drains the new UTXO too
#[wasm_bindgen_test]
async fn drain_to_pending_witness_receive() {
    let (mut sender, sender_online) = sender().await;
    let asset_id = issue(&sender);
    let (mut rcv, rcv_online) = self::sender().await;
    let (mut empty, _) = new_wallet().await;

    let rid = receive_witness(&mut rcv, &rcv_online, 66, PROXY_URL).await;
    let map = HashMap::from([(
        asset_id.clone(),
        vec![recipient(&rid, 66, Some(1000), PROXY_URL)],
    )]);
    let (signed, txid) = begin_end(&mut sender, &sender_online, map, false).await;
    refresh(&mut rcv, &rcv_online).await;
    refresh(&mut sender, &sender_online).await;
    mine_blocks(1).await;
    wait_for_esplora_sync().await;

    // the receiver lists the output of the receive, not synced yet
    let vout = vout_paying(&signed, &rid);
    let unspents = rcv.list_unspents(None, false, true).await.unwrap();
    let received = unspents
        .iter()
        .find(|u| u.utxo.outpoint.txid == txid && u.utxo.outpoint.vout == vout)
        .unwrap();
    assert!(!received.utxo.exists);

    // the drain syncs, so it drains the new UTXO as well
    rcv.drain_to(rcv_online.clone(), empty.get_address().unwrap(), 1)
        .await
        .unwrap();
    assert!(
        rcv.list_unspents(None, false, true)
            .await
            .unwrap()
            .is_empty()
    );
    // a refresh that syncs finds nothing new
    refresh(&mut rcv, &rcv_online).await;
    assert!(
        rcv.list_unspents(None, false, true)
            .await
            .unwrap()
            .is_empty()
    );
}

#[wasm_bindgen_test]
async fn blind_receive_locates_payment() {
    let (mut wallet_a, online_a) = sender().await;
    let asset_id = issue(&wallet_a);
    let (mut wallet_b, online_b) = new_wallet().await;
    fund_and_sync(&mut wallet_b, &online_b, "1.0").await;
    create_utxos(&mut wallet_b, &online_b, 1).await;

    let rid = blind_rcv(
        &mut wallet_b,
        &online_b,
        None,
        Assignment::Fungible(66),
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap()
    .recipient_id;
    let map = HashMap::from([(asset_id.clone(), vec![recipient(&rid, 66, None, PROXY_URL)])]);
    let (_, txid) = begin_end(&mut wallet_a, &online_a, map, false).await;

    refresh(&mut wallet_b, &online_b).await;
    let transfer = transfer_of(&wallet_b, &rid);
    // the TX of a single-recipient send is released with the ACK and broadcast by the recipient
    assert_eq!(transfer.status, TransferStatus::WaitingConfirmations);
    assert_eq!(transfer.kind, TransferKind::ReceiveBlind);
    assert_eq!(transfer.txid, Some(txid));
    let b = wallet_b.get_asset_balance(asset_id.clone()).unwrap();
    assert_eq!((b.settled, b.future), (0, 66));

    settle(&mut wallet_b, &online_b, std::slice::from_ref(&rid)).await;
    let transfer = transfer_of(&wallet_b, &rid);
    assert_eq!(transfer.assignments, vec![Assignment::Fungible(66)]);
    assert_eq!(
        wallet_b
            .get_asset_balance(asset_id.clone())
            .unwrap()
            .settled,
        66
    );
    settle(&mut wallet_a, &online_a, std::slice::from_ref(&rid)).await;
    assert_eq!(wallet_a.get_asset_balance(asset_id).unwrap().settled, 934);
}

#[wasm_bindgen_test]
async fn witness_receive_multiple_assets_success() {
    let (mut wallet_a, online_a) = sender().await;
    let asset_1 = issue(&wallet_a);
    let asset_2 = issue(&wallet_a);
    let (mut wallet_b, online_b) = new_wallet().await;

    let mut rids = vec![];
    for (amount, url) in [
        (66, PROXY_URL),
        (132, PROXY_URL),
        (198, PROXY_B_URL),
        (264, PROXY_B_URL),
    ] {
        rids.push(receive_witness(&mut wallet_b, &online_b, amount, url).await);
    }
    let map = HashMap::from([
        (
            asset_1.clone(),
            vec![
                recipient(&rids[0], 66, Some(1600), PROXY_URL),
                recipient(&rids[1], 132, Some(1200), PROXY_URL),
            ],
        ),
        (
            asset_2.clone(),
            vec![
                recipient(&rids[2], 198, Some(1000), PROXY_B_URL),
                recipient(&rids[3], 264, Some(1400), PROXY_B_URL),
            ],
        ),
    ]);
    let (signed, txid) = begin_end(&mut wallet_a, &online_a, map, false).await;

    refresh(&mut wallet_b, &online_b).await;
    for rid in &rids {
        let transfer = transfer_of(&wallet_b, rid);
        assert!(waiting_for_tx(&wallet_b, rid));
        assert_eq!(transfer.kind, TransferKind::ReceiveWitness);
        assert_eq!(transfer.txid, Some(txid.clone()));
    }

    settle(&mut wallet_b, &online_b, &rids).await;
    for (rid, amount) in rids.iter().zip([66, 132, 198, 264]) {
        let transfer = transfer_of(&wallet_b, rid);
        assert_eq!(transfer.status, TransferStatus::Settled);
        assert_eq!(transfer.assignments, vec![Assignment::Fungible(amount)]);
        assert_eq!(
            transfer.receive_utxo.unwrap().vout,
            vout_paying(&signed, rid)
        );
    }
    assert_eq!(wallet_b.get_asset_balance(asset_1).unwrap().settled, 198);
    assert_eq!(wallet_b.get_asset_balance(asset_2).unwrap().settled, 462);
}

#[wasm_bindgen_test]
async fn donation_receive_broadcasts_signed_tx() {
    let (mut wallet_a, online_a) = sender().await;
    let asset_id = issue(&wallet_a);
    let (mut wallet_b, online_b) = new_wallet().await;
    // a donation is not checked against the receive amount policy, because it is broadcast
    let data = rcv_with_policy(
        &mut wallet_b,
        &online_b,
        true,
        Assignment::Fungible(67),
        ReceiveAmountPolicy::Exact,
    );
    let rid = data.await.unwrap().recipient_id;
    let map = HashMap::from([(
        asset_id.clone(),
        vec![recipient(&rid, 66, Some(2000), PROXY_URL)],
    )]);
    // a donation embeds the signed TX in the consignment, which the recipient broadcasts
    let (_, txid) = begin_end(&mut wallet_a, &online_a, map, true).await;

    // BDK knows the donation and the DB does not. send_btc does not spend it.
    let tx = wallet_a.broadcast_txs.last().unwrap().clone();
    wallet_b.bdk_wallet.apply_unconfirmed_txs([(tx, 0)]);
    assert!(
        wallet_b
            .filter_unspents(KeychainKind::External)
            .any(|u| u.outpoint.txid.to_string() == txid)
    );
    assert!(wallet_b.database.iter_txos().unwrap().is_empty());
    let address = wallet_a.get_address().unwrap();
    let res = wallet_b.send_btc(online_b, address, 500, 1, false).await;
    assert!(
        matches!(res, Err(Error::InsufficientBitcoins { available: 0, .. })),
        "{res:?}"
    );

    refresh(&mut wallet_b, &online_b).await;
    assert_eq!(
        transfer_of(&wallet_b, &rid).status,
        TransferStatus::WaitingConfirmations
    );
    // the receive counts its received amount only, not the requested one
    let expected = Balance {
        settled: 0,
        future: 66,
        spendable: 0,
    };
    assert_eq!(
        wallet_b.get_asset_balance(asset_id.clone()).unwrap(),
        expected
    );
    let nia = wallet_b
        .list_assets(vec![AssetSchema::Nia])
        .unwrap()
        .nia
        .unwrap();
    assert_eq!(nia.len(), 1);
    assert_eq!(nia[0].balance, expected);
    settle(&mut wallet_b, &online_b, std::slice::from_ref(&rid)).await;
    assert_eq!(
        wallet_b
            .get_asset_balance(asset_id.clone())
            .unwrap()
            .settled,
        66
    );
    let unspents = wallet_b.list_unspents(None, false, true).await.unwrap();
    let unspent = unspents
        .iter()
        .find(|u| u.utxo.outpoint.txid == txid)
        .unwrap();
    assert!(unspent.rgb_allocations.iter().any(|a| {
        a.asset_id.as_ref() == Some(&asset_id)
            && a.assignment == Assignment::Fungible(66)
            && a.settled
    }));
}

// The witness that pays the receiver is on chain, but a witness in its history is not: the
// consignment is refused and the asset is not imported.
#[wasm_bindgen_test]
async fn receive_refuses_history_witness_not_on_chain() {
    let (mut wallet_a, online_a) = sender().await;
    let asset_id = issue(&wallet_a);
    let (mut wallet_b, online_b) = sender().await;
    let rid_b = receive_witness(&mut wallet_b, &online_b, 200, PROXY_URL).await;
    let map = HashMap::from([(
        asset_id.clone(),
        vec![recipient(&rid_b, 200, Some(2000), PROXY_URL)],
    )]);
    let (_, w1) = begin_end(&mut wallet_a, &online_a, map, false).await;
    settle(&mut wallet_b, &online_b, std::slice::from_ref(&rid_b)).await;
    assert_eq!(
        wallet_b
            .get_asset_balance(asset_id.clone())
            .unwrap()
            .settled,
        200
    );

    // B sends to C, but changes the A to B witness in the consignment: same commitment and
    // inputs, one sat less, so a txid that is not on chain
    let (mut wallet_c, online_c) = new_wallet().await;
    let rid_c = receive_witness(&mut wallet_c, &online_c, 100, PROXY_URL).await;
    let map = HashMap::from([(
        asset_id.clone(),
        vec![recipient(&rid_c, 100, Some(2000), PROXY_URL)],
    )]);
    let unsigned = wallet_b
        .send_begin(
            online_b.clone(),
            map,
            false,
            1,
            1,
            default_send_expiration(),
            Some(transport_endpoint(PROXY_URL)),
            None,
            false,
        )
        .await
        .unwrap()
        .psbt;
    let signed = wallet_b.sign_psbt(unsigned, None).unwrap();
    let w2 = Psbt::from_str(&signed)
        .unwrap()
        .unsigned_tx
        .compute_txid()
        .to_string();
    wallet_b.create_consignments(signed.clone()).await.unwrap();
    let bytes = wallet_b.get_send_consignment(&asset_id, &w2).unwrap();
    let mut consignment = RgbTransfer::load(&bytes[..]).unwrap();
    assert!(
        consignment.modify_bundle(RgbTxid::from_str(&w1).unwrap(), |bw| {
            let out = bw.tx.output.iter_mut().max_by_key(|o| o.value).unwrap();
            out.value = Amount::from_sat(out.value.to_sat() - 1);
        })
    );
    wallet_b
        .set_send_consignment_bytes(&w2, &asset_id, save(&consignment))
        .unwrap();
    wallet_b.send_end(online_b.clone(), signed).await.unwrap();

    refresh(&mut wallet_c, &online_c).await;
    assert_eq!(
        transfer_of(&wallet_c, &rid_c).status,
        TransferStatus::Failed
    );
    assert!(
        wallet_c
            .list_assets(vec![AssetSchema::Nia])
            .unwrap()
            .nia
            .unwrap_or_default()
            .is_empty(),
        "C must not import the asset"
    );
}

// Each refresh fails to post the ACK and leaves nothing behind, so the receive counts once when
// the ACK goes through.
#[wasm_bindgen_test]
async fn ack_failure_no_duplicate_colorings() {
    let (mut wallet, online) = sender().await;
    let asset_id = issue(&wallet);
    let (mut rcv, rcv_online) = sender().await;
    let data = blind_rcv(
        &mut rcv,
        &rcv_online,
        None,
        Assignment::Fungible(66),
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap();
    let rid = data.recipient_id;
    let idx = data.batch_transfer_idx;
    let map = HashMap::from([(asset_id.clone(), vec![recipient(&rid, 66, None, PROXY_URL)])]);
    begin_end(&mut wallet, &online, map, false).await;

    clear_rpc_hooks();
    rpc_fail(PROXY_URL, "ack.post");
    for _ in 0..3 {
        let res = rcv
            .refresh(rcv_online.clone(), None, vec![], false)
            .await
            .unwrap();
        assert!(matches!(res[&idx].failure, Some(Error::Proxy { .. })));
        assert_eq!(res[&idx].updated_status, None);
        assert_eq!(
            transfer_of(&rcv, &rid).status,
            TransferStatus::WaitingCounterparty
        );
    }
    assert_eq!(rpc_count("consignment.get"), 1);

    assert!(rcv.rgb_contract_ids().unwrap().is_empty());
    assert!(matches!(
        rcv.get_asset_balance(asset_id.clone()),
        Err(Error::AssetNotFound { .. })
    ));
    assert!(
        rcv.list_unspents(None, false, true)
            .await
            .unwrap()
            .iter()
            .all(|u| u.rgb_allocations.is_empty())
    );

    clear_rpc_hooks();
    let res = rcv
        .refresh(rcv_online.clone(), None, vec![], false)
        .await
        .unwrap();
    assert_eq!(res[&idx].failure, None);
    assert_eq!(
        res[&idx].updated_status,
        Some(TransferStatus::WaitingConfirmations)
    );
    assert_eq!(rpc_count("consignment.get"), 0);
    assert_eq!(
        rcv.get_asset_balance(asset_id).unwrap(),
        Balance {
            settled: 0,
            future: 66,
            spendable: 0,
        }
    );

    // A fee rejection stops a fail before the expiration and keeps nothing of the receive.
    let (mut wallet, online, asset_id, mut rcv, rcv_online, data) =
        witness_receive_of_empty_recipient().await;
    let rid = data.recipient_id;
    let txid = donate_to(&mut wallet, &online, &asset_id, &mut rcv, &rcv_online, &rid).await;
    reject_broadcasts("min relay fee not met");
    let res = rcv
        .fail_transfers(
            rcv_online.clone(),
            Some(data.batch_transfer_idx),
            false,
            false,
        )
        .await;
    clear_rpc_hooks();
    assert!(matches!(res, Err(Error::MinFeeNotMet { .. })), "{res:?}");
    let transfer = transfer_of(&rcv, &rid);
    assert_eq!(transfer.status, TransferStatus::WaitingCounterparty);
    assert!(rcv.rgb_contract_ids().unwrap().is_empty());
    assert_only_btc_received(&mut rcv, &txid).await;
}

// A sender with an asset and a recipient that has a witness receive and no colorable UTXO.
async fn witness_receive_of_empty_recipient()
-> (Wallet, Online, String, Wallet, Online, ReceiveData) {
    let (wallet, online) = sender().await;
    let asset_id = issue(&wallet);
    let (mut rcv, rcv_online) = new_wallet().await;
    let data = witness_rcv(
        &mut rcv,
        &rcv_online,
        None,
        Assignment::Fungible(66),
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap();
    (wallet, online, asset_id, rcv, rcv_online, data)
}

// The sender pays the receive with a donation, which it broadcasts at once.
async fn donate_to(
    wallet: &mut Wallet,
    online: &Online,
    asset_id: &str,
    rcv: &mut Wallet,
    rcv_online: &Online,
    rid: &str,
) -> String {
    let recipient = recipient(rid, 66, Some(2000), PROXY_URL);
    donate(wallet, online, asset_id, rcv, rcv_online, recipient).await
}

// The sender donates to `recipient`, and the receiver sees the TX.
async fn donate(
    wallet: &mut Wallet,
    online: &Online,
    asset_id: &str,
    rcv: &mut Wallet,
    rcv_online: &Online,
    recipient: Recipient,
) -> String {
    let map = HashMap::from([(asset_id.to_string(), vec![recipient])]);
    let (_, txid) = begin_end(wallet, online, map, true).await;
    // esplora indexes the mempool with a delay
    for _ in 0..60 {
        full_sync(rcv, &rcv_online).await;
        let unspents = rcv.list_unspents(None, false, true).await.unwrap();
        if unspents.iter().any(|u| u.utxo.outpoint.txid == txid) {
            return txid;
        }
        sleep_ms(500).await;
    }
    panic!("the wallet did not see the donation");
}

async fn assert_only_btc_received(rcv: &mut Wallet, txid: &str) {
    let unspents = rcv.list_unspents(None, false, true).await.unwrap();
    let unspent = unspents
        .iter()
        .find(|u| u.utxo.outpoint.txid == txid)
        .unwrap();
    assert!(unspent.rgb_allocations.is_empty());
    assert!(
        rcv.list_assets(vec![])
            .unwrap()
            .nia
            .unwrap_or_default()
            .is_empty()
    );
}

// A blind receive needs a colorable UTXO that is not flagged as pending witness.
async fn blind_receive_result(rcv: &mut Wallet, online: &Online) -> Result<ReceiveData, Error> {
    blind_rcv(
        rcv,
        online,
        None,
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
}

#[wasm_bindgen_test]
async fn witness_receive_cleanup_payment_after_fail() {
    let (mut wallet, online, asset_id, mut rcv, rcv_online, data) =
        witness_receive_of_empty_recipient().await;
    let rid = data.recipient_id;
    let idx = data.batch_transfer_idx;
    assert_eq!(
        rcv.fail_transfers(rcv_online.clone(), Some(idx), false, false)
            .await,
        Ok(true)
    );

    let txid = donate_to(&mut wallet, &online, &asset_id, &mut rcv, &rcv_online, &rid).await;

    assert_only_btc_received(&mut rcv, &txid).await;
    refresh(&mut rcv, &rcv_online).await;
    assert_eq!(transfer_of(&rcv, &rid).status, TransferStatus::Failed);
    blind_receive_result(&mut rcv, &rcv_online).await.unwrap();
}

#[wasm_bindgen_test]
async fn witness_receive_cleanup_payment_before_refusal() {
    let (mut wallet, online, asset_id, mut rcv, rcv_online, data) =
        witness_receive_of_empty_recipient().await;
    let rid = data.recipient_id;

    let txid = donate_to(&mut wallet, &online, &asset_id, &mut rcv, &rcv_online, &rid).await;
    assert!(matches!(
        blind_receive_result(&mut rcv, &rcv_online).await,
        Err(Error::InsufficientAllocationSlots)
    ));

    // out-of-band provision does not match a proxy invoice the consignment pays
    let bytes = wallet.get_send_consignment(&asset_id, &txid).unwrap();
    let res = rcv.provide_out_of_band_consignment(rcv_online.clone(), &bytes, vec![]);
    let res = res.await;
    assert!(
        matches!(res, Err(Error::CannotProvideOutOfBandConsignment { .. })),
        "{res:?}"
    );

    rpc_hook(
        PROXY_URL,
        "consignment.get",
        "const c = res.result.consignment; \
         res.result.consignment = c.slice(0, -8) + (c.endsWith('AAAAAAAA') ? 'BBBBBBBB' : 'AAAAAAAA'); \
         return res;",
    );
    refresh(&mut rcv, &rcv_online).await;
    clear_rpc_hooks();

    assert_eq!(transfer_of(&rcv, &rid).status, TransferStatus::Failed);
    assert_eq!(rcv.get_consignment(transfer_of(&rcv, &rid).idx), Ok(None));
    assert_only_btc_received(&mut rcv, &txid).await;
    blind_receive_result(&mut rcv, &rcv_online).await.unwrap();
}

fn out_of_band(recipient: Recipient) -> Recipient {
    Recipient {
        transport_endpoints: vec![],
        ..recipient
    }
}

// A refused out-of-band consignment sends no NACK, keeps the bytes and frees the witness TXO.
#[wasm_bindgen_test]
async fn out_of_band_refusal_keeps_the_consignment() {
    let (mut wallet, online) = sender().await;
    let asset_id = issue(&wallet);
    let (mut rcv, rcv_online) = new_wallet().await;
    let exp = default_rcv_expiration();
    let rcv_data = witness_rcv(
        &mut rcv,
        &rcv_online,
        None,
        Assignment::Fungible(66),
        exp,
        vec![],
    );
    let rid = rcv_data.await.unwrap().recipient_id;
    let recipient = out_of_band(recipient(&rid, 66, Some(2000), PROXY_URL));
    let txid = donate(
        &mut wallet,
        &online,
        &asset_id,
        &mut rcv,
        &rcv_online,
        recipient,
    )
    .await;
    let txos = rcv.database.iter_txos().unwrap().into_iter();
    let txos: Vec<_> = txos.filter(|t| t.txid == txid).collect();
    assert_eq!(txos.len(), 1);
    assert!(txos[0].pending_witness);
    assert!(
        rcv.database
            .iter_pending_witness_scripts()
            .unwrap()
            .is_empty()
    );
    let outpoint = txos[0].outpoint();
    assert!(matches!(
        blind_receive_result(&mut rcv, &rcv_online).await,
        Err(Error::InsufficientAllocationSlots)
    ));

    let bytes = wallet.get_send_consignment(&asset_id, &txid).unwrap();
    let mut tampered = RgbTransfer::load(&bytes[..]).unwrap();
    let witness = RgbTxid::from_str(&txid).unwrap();
    assert!(tampered.modify_bundle(witness, crate::no_wallet::inspection::tests::bump_nonce));
    let tampered = save(&tampered);
    spy_rpc();
    clear_rpc_hooks();
    let res = rcv.provide_out_of_band_consignment(rcv_online.clone(), &tampered, vec![]);
    let res = res.await.unwrap();
    assert_eq!(rpc_total(), 0);
    let transfer = transfer_of(&rcv, &rid);
    let status = &res[&transfer.batch_transfer_idx].updated_status;
    assert_eq!(status, &Some(TransferStatus::Failed));
    assert_eq!(transfer.status, TransferStatus::Failed);
    assert!(
        !rcv.database
            .get_txo(&outpoint)
            .unwrap()
            .unwrap()
            .pending_witness
    );
    assert_eq!(
        rcv.get_consignment(transfer.idx),
        Ok(Some(tampered.clone()))
    );
    let copy = Wallet::new(rcv.get_wallet_data(), rcv.get_keys())
        .await
        .unwrap();
    assert_eq!(copy.get_consignment(transfer.idx), Ok(Some(tampered)));
    assert_only_btc_received(&mut rcv, &txid).await;
    blind_receive_result(&mut rcv, &rcv_online).await.unwrap();
}

// One consignment that pays two out-of-band receives is processed as a whole.
#[wasm_bindgen_test]
async fn out_of_band_consignment_is_all_or_nothing() {
    let (mut wallet, online) = sender().await;
    let asset_id = issue(&wallet);
    let (mut rcv, rcv_online) = sender().await;
    let mut receives = vec![];
    for _ in 0..2 {
        let exp = default_rcv_expiration();
        let data = blind_rcv(&mut rcv, &rcv_online, None, Assignment::Any, exp, vec![]);
        receives.push(data.await.unwrap());
    }
    // an out-of-band receive has no proxy data
    let db_data = rcv.database.get_db_data(false).unwrap();
    let mut batches = db_data.batch_transfers.iter();
    assert!(batches.all(|b| b.retention_deadline.is_none()));
    assert!(rcv.database.iter_invoices().unwrap().is_empty());
    let recipients = receives
        .iter()
        .map(|d| out_of_band(recipient(&d.recipient_id, 10, None, PROXY_URL)))
        .collect();
    let map = HashMap::from([(asset_id.clone(), recipients)]);
    let (_, txid) = begin_end(&mut wallet, &online, map, false).await;
    let bytes = wallet.get_send_consignment(&asset_id, &txid).unwrap();

    let op = "provide_out_of_band_consignment";
    let provide = async |w: &mut Wallet| {
        w.provide_out_of_band_consignment(rcv_online.clone(), &bytes, vec![])
            .await
    };
    assert_no_partial_change(&mut rcv, op, 0, provide).await;
    let res = assert_abort_restores(&mut rcv, op, provide).await;
    let copy = Wallet::new(rcv.get_wallet_data(), rcv.get_keys())
        .await
        .unwrap();
    for d in &receives {
        let status = &res[&d.batch_transfer_idx].updated_status;
        assert_eq!(status, &Some(TransferStatus::WaitingBroadcast));
        let status = TransferStatus::WaitingBroadcast;
        assert_eq!(transfer_of(&copy, &d.recipient_id).status, status);
    }

    // a donation that pays two receives: the signal fires when the first broadcast returns
    let asset_id = issue(&wallet);
    let mut receives = vec![];
    for _ in 0..2 {
        let exp = default_rcv_expiration();
        let data = blind_rcv(&mut rcv, &rcv_online, None, Assignment::Any, exp, vec![]);
        receives.push(data.await.unwrap());
    }
    let recipients = receives
        .iter()
        .map(|d| out_of_band(recipient(&d.recipient_id, 10, None, PROXY_URL)))
        .collect();
    let map = HashMap::from([(asset_id.clone(), recipients)]);
    let (_, txid) = begin_end(&mut wallet, &online, map, true).await;
    let bytes = wallet.get_send_consignment(&asset_id, &txid).unwrap();
    let provide_aborted = async |w: &mut Wallet, fault: bool| {
        let controller = std::rc::Rc::new(crate::AbortController::new());
        let c = controller.clone();
        let fire = move || {
            c.abort();
            if fault {
                crate::utils::FAULT.with(|f| f.set(Some("broadcast")));
            }
        };
        crate::utils::CHECK_AT.with_borrow_mut(|c| *c = Some(("broadcast_sent", Box::new(fire))));
        let res = w
            .with_abort(Some(controller.signal()), async |w| {
                w.provide_out_of_band_consignment(rcv_online.clone(), &bytes, vec![])
                    .await
            })
            .await;
        assert!(controller.signal().aborted());
        res
    };
    // a later error keeps its cause
    let res = provide_aborted(&mut rcv, true).await;
    let details = "fault injected in broadcast".to_string();
    assert_eq!(res, Err(Error::Internal { details }));
    // the later receives run to the end
    let res = provide_aborted(&mut rcv, false).await.unwrap();
    let copy = Wallet::new(rcv.get_wallet_data(), rcv.get_keys())
        .await
        .unwrap();
    for d in &receives {
        let status = TransferStatus::WaitingConfirmations;
        assert_eq!(res[&d.batch_transfer_idx].updated_status, Some(status));
        assert_eq!(transfer_of(&copy, &d.recipient_id).status, status);
    }

    // a donation that pays one receive: the signal fires during a failed save
    let asset_id = issue(&wallet);
    let exp = default_rcv_expiration();
    let data = blind_rcv(&mut rcv, &rcv_online, None, Assignment::Any, exp, vec![]);
    let rid = data.await.unwrap().recipient_id;
    let recipients = vec![out_of_band(recipient(&rid, 10, None, PROXY_URL))];
    let map = HashMap::from([(asset_id.clone(), recipients)]);
    let (_, txid) = begin_end(&mut wallet, &online, map, true).await;
    let bytes = wallet.get_send_consignment(&asset_id, &txid).unwrap();
    // another wallet saves, so IndexedDB refuses the save of `rcv`
    let copy = Wallet::new(rcv.get_wallet_data(), rcv.get_keys());
    copy.await.unwrap().flush().await.unwrap();
    let controller = std::rc::Rc::new(crate::AbortController::new());
    let c = controller.clone();
    crate::utils::CHECK_AT.with_borrow_mut(|a| *a = Some(("flush", Box::new(move || c.abort()))));
    let res = rcv
        .with_abort(Some(controller.signal()), async |w| {
            w.provide_out_of_band_consignment(rcv_online, &bytes, vec![])
                .await
        })
        .await;
    assert!(controller.signal().aborted());
    assert!(
        matches!(&res, Err(Error::Database { details })
            if details.contains("IndexedDB keeps snapshot") && !details.contains("Aborted")),
        "{res:?}"
    );
}

// A consignment that pays one out-of-band receive at two destinations is refused.
#[wasm_bindgen_test]
async fn out_of_band_receive_paying_two_destinations_refused() {
    let (mut wallet, online) = sender().await;
    let asset_id = issue(&wallet);
    let (mut rcv, rcv_online) = sender().await;
    let exp = default_rcv_expiration();
    let rcv_data = blind_rcv(
        &mut rcv,
        &rcv_online,
        None,
        Assignment::Fungible(100),
        exp,
        vec![],
    );
    let rcv_data = rcv_data.await.unwrap();
    let rid = rcv_data.recipient_id;
    let map = || {
        let recipient = out_of_band(recipient(&rid, 100, None, PROXY_URL));
        HashMap::from([(asset_id.clone(), vec![recipient])])
    };

    // the second donation spends the change of the first one, so its consignment pays R twice
    let (_, first) = begin_end(&mut wallet, &online, map(), true).await;
    for _ in 0..3 {
        mine_blocks(1).await;
        wait_for_esplora_sync().await;
        full_sync(&mut wallet, &online).await;
        refresh(&mut wallet, &online).await;
    }
    let transfers = wallet.list_transfers(AssetFilter::AnyOrNone, TransferScope::All);
    let first = transfers
        .unwrap()
        .into_iter()
        .find(|t| t.txid == Some(first.clone()));
    assert_eq!(first.unwrap().status, TransferStatus::Settled);
    let (_, second) = begin_end(&mut wallet, &online, map(), true).await;
    let bytes = wallet.get_send_consignment(&asset_id, &second).unwrap();

    let res = rcv.provide_out_of_band_consignment(rcv_online.clone(), &bytes, vec![]);
    let status = &res.await.unwrap()[&rcv_data.batch_transfer_idx].updated_status;
    assert_eq!(status, &Some(TransferStatus::Failed));
    let assets = rcv.list_assets(vec![AssetSchema::Nia]).unwrap().nia;
    assert!(assets.unwrap_or_default().is_empty());
}

// An unknown asset takes its media from the wallet, else from the given bytes.
#[wasm_bindgen_test]
async fn out_of_band_media() {
    let _reset = ResetMocks;
    let (mut wallet, online) = sender().await;
    let (mut rcv, rcv_online) = sender().await;
    MOCK_ISSUE_MEDIA.set(Some(test_media()));
    let issued = wallet.issue_asset_nia("TST".into(), "Test".into(), 0, vec![1000; 3]);
    let asset_a = issued.unwrap().asset_id;
    MOCK_ISSUE_MEDIA.set(Some(test_media()));
    let asset_b = issue(&wallet);

    let mut sends = vec![];
    for asset_id in [&asset_a, &asset_a, &asset_a, &asset_b] {
        let exp = default_rcv_expiration();
        let data = blind_rcv(&mut rcv, &rcv_online, None, Assignment::Any, exp, vec![]);
        let data = data.await.unwrap();
        let recipients = vec![out_of_band(recipient(
            &data.recipient_id,
            66,
            None,
            PROXY_URL,
        ))];
        let map = HashMap::from([(asset_id.clone(), recipients)]);
        let (_, txid) = begin_end(&mut wallet, &online, map, false).await;
        let bytes = wallet.get_send_consignment(asset_id, &txid).unwrap();
        sends.push((data.batch_transfer_idx, bytes));
    }
    async fn provide(
        rcv: &mut Wallet,
        online: &Online,
        (idx, bytes): &(i32, Vec<u8>),
        media: Vec<Vec<u8>>,
    ) -> Option<TransferStatus> {
        let res = rcv.provide_out_of_band_consignment(online.clone(), bytes, media);
        let res = res.await.unwrap();
        assert_eq!(res.keys().collect::<Vec<_>>(), vec![idx]);
        res[idx].updated_status
    }

    // no bytes, then wrong bytes: the receive fails and keeps no asset and no media
    for (send, media) in sends[..2].iter().zip([vec![], vec![b"other".to_vec()]]) {
        let status = provide(&mut rcv, &rcv_online, send, media).await;
        assert_eq!(status, Some(TransferStatus::Failed));
        assert!(rcv.database.check_asset_exists(asset_a.clone()).is_err());
        assert!(rcv.media.borrow().is_empty());
    }

    // the right bytes among others
    let media = vec![b"other".to_vec(), b"media".to_vec()];
    let status = provide(&mut rcv, &rcv_online, &sends[2], media).await;
    assert_eq!(status, Some(TransferStatus::WaitingBroadcast));
    let exported = rcv.export_contract(asset_a.clone()).unwrap();
    assert_eq!(exported.media, vec![b"media".to_vec()]);
    assert_eq!(rcv.media.borrow().len(), 1);

    // the same digest needs no bytes
    let status = provide(&mut rcv, &rcv_online, &sends[3], vec![]).await;
    assert_eq!(status, Some(TransferStatus::WaitingBroadcast));
    let exported = rcv.export_contract(asset_b.clone()).unwrap();
    assert_eq!(exported.media, vec![b"media".to_vec()]);
}

// Provide the consignment, check the TXs it broadcasts and check that it makes no proxy call.
async fn provide_broadcasting(
    rcv: &mut Wallet,
    online: &Online,
    bytes: &[u8],
    broadcasts: Vec<String>,
    media: Vec<Vec<u8>>,
) -> RefreshResult {
    spy_rpc();
    clear_rpc_hooks();
    BROADCAST_TXIDS.with_borrow_mut(Vec::clear);
    let res = rcv.provide_out_of_band_consignment(*online, bytes, media);
    let res = res.await.unwrap();
    assert_eq!(BROADCAST_TXIDS.with_borrow(Clone::clone), broadcasts);
    assert_eq!(rpc_total(), 0);
    res
}

// A donation that mixes proxy and out-of-band recipients settles on both sides.
#[wasm_bindgen_test]
async fn out_of_band_mixed_batch() {
    mixed_batch(false).await;
}

#[wasm_bindgen_test]
async fn out_of_band_mixed_batch_cfa() {
    mixed_batch(true).await;
}

async fn mixed_batch(cfa: bool) {
    let schemas = || vec![AssetSchema::Nia, AssetSchema::Cfa];
    let (mut wallet, online) = funded_wallet(test_wallet_data(schemas()), 10).await;
    let (asset_id, media) = if cfa {
        let issued =
            wallet.issue_asset_cfa("C".into(), None, 0, vec![1000], Some(b"mx-c".to_vec()));
        (issued.unwrap().asset_id, vec![b"mx-c".to_vec()])
    } else {
        (issue(&wallet), vec![])
    };
    let (mut rcv_proxy, p_on) = funded_wallet(test_wallet_data(schemas()), 10).await;
    let (mut rcv_oob, o_on) = funded_wallet(test_wallet_data(schemas()), 10).await;
    let proxy = blind_receive_result(&mut rcv_proxy, &p_on).await.unwrap();
    let exp = default_rcv_expiration();
    let oob = blind_rcv(&mut rcv_oob, &o_on, None, Assignment::Any, exp, vec![]);
    let oob = oob.await.unwrap();
    let (proxy_rid, oob_rid) = (proxy.recipient_id.clone(), oob.recipient_id.clone());
    let recipients = vec![
        recipient(&proxy_rid, 66, None, PROXY_URL),
        out_of_band(recipient(&oob_rid, 77, None, PROXY_URL)),
    ];
    let map = HashMap::from([(asset_id.clone(), recipients)]);

    // a mixed non-donation is refused and leaves the inputs and invoices usable
    let endpoint = Some(transport_endpoint(PROXY_URL));
    let exp = default_send_expiration();
    let res = wallet.send_begin(
        online.clone(),
        map.clone(),
        false,
        1,
        1,
        exp,
        endpoint,
        None,
        false,
    );
    assert!(
        matches!(res.await, Err(Error::InvalidTransportEndpoints { details })
        if details == "proxy and out-of-band recipients cannot be mixed in the same transfer")
    );

    let (_, txid) = begin_end(&mut wallet, &online, map, true).await;
    assert_eq!(wallet.broadcast_txs.len(), 1);
    assert_eq!(wallet.broadcast_txs[0].compute_txid().to_string(), txid);
    for rid in [&proxy_rid, &oob_rid] {
        let transfer = transfer_of(&wallet, rid);
        assert_eq!(transfer.txid.as_deref(), Some(txid.as_str()));
        assert_eq!(transfer.status, TransferStatus::WaitingConfirmations);
    }

    // the out-of-band receiver broadcasts the embedded TX again
    let bytes = wallet.get_send_consignment(&asset_id, &txid).unwrap();
    let res = provide_broadcasting(&mut rcv_oob, &o_on, &bytes, vec![txid.clone()], media).await;
    assert_eq!(res.len(), 1);
    let refreshed = &res[&oob.batch_transfer_idx];
    let status = TransferStatus::WaitingConfirmations;
    assert_eq!(refreshed.updated_status, Some(status));
    assert!(refreshed.failure.is_none());

    refresh(&mut rcv_proxy, &p_on).await;
    assert_eq!(transfer_of(&rcv_proxy, &proxy_rid).status, status);

    settle(&mut rcv_proxy, &p_on, std::slice::from_ref(&proxy_rid)).await;
    settle(&mut rcv_oob, &o_on, std::slice::from_ref(&oob_rid)).await;
    settle(&mut wallet, &online, &[proxy_rid, oob_rid]).await;
    let settled = |w: &Wallet| w.get_asset_balance(asset_id.clone()).unwrap().settled;
    assert_eq!(settled(&rcv_proxy), 66);
    assert_eq!(settled(&rcv_oob), 77);
    assert_eq!(settled(&wallet), 857);
    if cfa {
        let d = hex::encode(crate::encryption::sha256_digest(b"mx-c"));
        assert_eq!(rcv_proxy.media.borrow()[&d], b"mx-c");
        assert_eq!(rcv_oob.media.borrow()[&d], b"mx-c");
    }
}

// A fast sync sees an out-of-band witness donation as a pending-witness TXO, then it settles.
#[wasm_bindgen_test]
async fn out_of_band_donation_to_witness_settles() {
    let (mut wallet, online) = sender().await;
    let asset_id = issue(&wallet);
    let (mut rcv, r_on) = new_wallet().await;
    let exp = default_rcv_expiration();
    let data = witness_rcv(&mut rcv, &r_on, None, Assignment::Any, exp, vec![]);
    let data = data.await.unwrap();
    let rid = data.recipient_id.clone();
    let recipient = out_of_band(recipient(&rid, 66, Some(1000), PROXY_URL));
    let map = HashMap::from([(asset_id.clone(), vec![recipient])]);
    let (_, txid) = begin_end(&mut wallet, &online, map, true).await;

    let outpoint = sync_until_utxo_of_tx(&mut rcv, &r_on, &txid, true)
        .await
        .outpoint;
    let txos = rcv.database.iter_txos().unwrap();
    assert_eq!(txos.len(), 1);
    assert_eq!(txos[0].txid, txid);
    assert!(txos[0].pending_witness);
    assert!(
        rcv.database
            .iter_pending_witness_scripts()
            .unwrap()
            .is_empty()
    );

    let bytes = wallet.get_send_consignment(&asset_id, &txid).unwrap();
    let res = provide_broadcasting(&mut rcv, &r_on, &bytes, vec![txid.clone()], vec![]).await;
    let refreshed = &res[&data.batch_transfer_idx];
    let status = TransferStatus::WaitingConfirmations;
    assert_eq!(refreshed.updated_status, Some(status));
    assert!(refreshed.failure.is_none());

    settle(&mut rcv, &r_on, std::slice::from_ref(&rid)).await;
    let settled = |w: &Wallet| w.get_asset_balance(asset_id.clone()).unwrap().settled;
    assert_eq!(settled(&rcv), 66);
    let txo = rcv.database.get_txo(&outpoint).unwrap().unwrap();
    assert!(!txo.pending_witness);
}

// An out-of-band donation skips the amount policy, a non-donation does not.
#[wasm_bindgen_test]
async fn out_of_band_donation_skips_amount_policy() {
    let (mut wallet, online) = sender().await;
    let (mut rcv, r_on) = sender().await;
    for donation in [false, true] {
        // each asset sits on a UTXO that the pending batch does not spend
        let asset_id = issue(&wallet);
        let data = rcv
            .blind_receive(
                Some(r_on),
                None,
                Assignment::Fungible(67),
                ReceiveAmountPolicy::Exact,
                default_rcv_expiration(),
                vec![],
                1,
                None,
                None,
            )
            .await
            .unwrap();
        register_receive(&data, Encryption::Required);
        let rid = data.recipient_id.clone();
        let recipient = out_of_band(recipient(&rid, 66, None, PROXY_URL));
        let map = HashMap::from([(asset_id.clone(), vec![recipient])]);
        let (_, txid) = begin_end(&mut wallet, &online, map, donation).await;
        let bytes = wallet.get_send_consignment(&asset_id, &txid).unwrap();
        let broadcasts = if donation { vec![txid] } else { vec![] };
        let res = provide_broadcasting(&mut rcv, &r_on, &bytes, broadcasts, vec![]).await;
        let status = res[&data.batch_transfer_idx].updated_status.clone();
        let transfer = transfer_of(&rcv, &rid);
        assert_eq!(
            transfer.receive_amount_policy,
            Some(ReceiveAmountPolicy::Exact)
        );
        if donation {
            assert_eq!(status, Some(TransferStatus::WaitingConfirmations));
            settle(&mut rcv, &r_on, std::slice::from_ref(&rid)).await;
            let transfer = transfer_of(&rcv, &rid);
            assert_eq!(transfer.assignments, vec![Assignment::Fungible(66)]);
            let balance = rcv.get_asset_balance(asset_id).unwrap();
            assert_eq!(balance.settled, 66);
        } else {
            assert_eq!(status, Some(TransferStatus::Failed));
            assert_eq!(transfer.status, TransferStatus::Failed);
            let assets = rcv.list_assets(vec![AssetSchema::Nia]).unwrap().nia;
            assert!(assets.unwrap_or_default().is_empty());
        }
    }
}

fn set_expiration(wallet: &Wallet, idx: i32, expiration: i64) {
    let mut batch = DbBatchTransferActMod {
        idx: ActiveValue::Set(idx),
        expiration: ActiveValue::Set(Some(expiration)),
        ..Default::default()
    };
    wallet.database.update_batch_transfer(&mut batch).unwrap();
}

fn has_batch(wallet: &Wallet, idx: i32) -> bool {
    let batches = wallet.database.iter_batch_transfers().unwrap();
    batches.iter().any(|b| b.idx == idx)
}

async fn pending_blinded_at(wallet: &mut Wallet, outpoint: &Outpoint) -> u32 {
    let unspents = wallet.list_unspents(None, false, true).await.unwrap();
    let unspent = unspents.into_iter().find(|u| u.utxo.outpoint == *outpoint);
    unspent.unwrap().pending_blinded
}

fn now_secs() -> i64 {
    crate::utils::now().unix_timestamp()
}

// An unpaid out-of-band receive and a partly ACKed out-of-band send fail with no proxy call.
#[wasm_bindgen_test]
async fn out_of_band_fail_waiting_counterparty() {
    let (mut s, s_on) = sender().await;
    let asset_id = issue(&s);
    let (mut r, r_on) = sender().await;
    let (rids, sent) = send_out_of_band(&mut s, &s_on, &mut r, &r_on, &asset_id, 2).await;
    let idx = sent.batch_transfer_idx;
    let ack = s.provide_out_of_band_ack(s_on.clone(), rids[0].clone());
    assert!(ack.await.unwrap().is_none());
    let waiting = TransferStatus::WaitingCounterparty;
    assert_eq!(transfer_at(&s, idx).status, waiting);
    let reserved = |w: &Wallet| {
        let txos = w.database.iter_reserved_txos().unwrap().into_iter();
        txos.filter(|t| t.reserved_for_colored == Some(idx)).count()
    };
    assert!(reserved(&s) > 0);
    let o_fail = transfer_of(&r, &rids[1]).receive_utxo.unwrap();
    let b_fail = pending_blinded_at(&mut r, &o_fail).await;
    let u = transfer_of(&r, &rids[1]).batch_transfer_idx;
    spy_rpc();
    clear_rpc_hooks();

    let res = s.fail_transfers(s_on.clone(), Some(idx), false, false);
    assert_eq!(res.await, Ok(true));
    assert_eq!(transfer_at(&s, idx).status, TransferStatus::Failed);
    assert_eq!(reserved(&s), 0);
    let balance = s.get_asset_balance(asset_id.clone()).unwrap();
    assert_eq!(balance.spendable, 1000);

    let res = r.fail_transfers(r_on.clone(), Some(u), false, false);
    assert_eq!(res.await, Ok(true));
    assert_eq!(transfer_at(&r, u).status, TransferStatus::Failed);
    assert_eq!(pending_blinded_at(&mut r, &o_fail).await, b_fail - 1);
    assert_eq!(rpc_total(), 0);

    assert_eq!(s.delete_transfers(Some(idx), false), Ok(true));
    assert!(!has_batch(&s, idx));
    assert_eq!(r.delete_transfers(Some(u), false), Ok(true));
    assert!(!has_batch(&r, u));
    let pending = transfer_of(&r, &rids[0]).batch_transfer_idx;
    let res = r.delete_transfers(Some(pending), false);
    assert_eq!(res, Err(Error::CannotDeleteBatchTransfer));
}

// Out-of-band transfers fail by their expiration, and refresh alone fails none.
#[wasm_bindgen_test]
async fn out_of_band_fail_after_expiry() {
    let (mut s, s_on) = sender().await;
    let asset_id = issue(&s);
    let (mut r, r_on) = sender().await;
    let (rids, sent) = send_out_of_band(&mut s, &s_on, &mut r, &r_on, &asset_id, 1).await;
    let w = transfer_of(&r, &rids[0]).batch_transfer_idx;
    let exp = default_rcv_expiration();
    let data = blind_rcv(&mut r, &r_on, None, Assignment::Any, exp, vec![]);
    let u = data.await.unwrap().batch_transfer_idx;
    let bytes = s.get_send_consignment(&asset_id, &sent.txid).unwrap();
    let res = r.provide_out_of_band_consignment(r_on.clone(), &bytes, vec![]);
    let broadcast = TransferStatus::WaitingBroadcast;
    assert_eq!(res.await.unwrap()[&w].updated_status, Some(broadcast));
    let batches = r.database.iter_batch_transfers().unwrap();
    let batch = batches.iter().find(|b| b.idx == w).unwrap();
    assert_eq!(batch.broadcast_deadline, None);
    spy_rpc();
    clear_rpc_hooks();

    let res = r.fail_transfers(r_on.clone(), Some(w), false, false);
    assert_eq!(res.await, Err(Error::CannotFailBatchTransfer));
    assert_eq!(transfer_at(&r, w).status, broadcast);
    set_expiration(&r, w, now_secs() - 1);
    set_expiration(&r, u, now_secs() - 1);
    let res = r.refresh(r_on.clone(), None, vec![], false).await.unwrap();
    assert!(
        res.values()
            .all(|t| t.updated_status.is_none() && t.failure.is_none())
    );
    assert_eq!(transfer_at(&r, w).status, broadcast);
    let waiting = TransferStatus::WaitingCounterparty;
    assert_eq!(transfer_at(&r, u).status, waiting);
    let res = r.fail_transfers(r_on.clone(), Some(w), false, false);
    assert_eq!(res.await, Ok(true));
    assert_eq!(transfer_at(&r, w).status, TransferStatus::Failed);
    let res = r.fail_transfers(r_on.clone(), None, false, false);
    assert_eq!(res.await, Ok(true));
    assert_eq!(transfer_at(&r, u).status, TransferStatus::Failed);
    assert_eq!(rpc_total(), 0);
    assert_eq!(r.delete_transfers(None, false), Ok(true));
    assert!(!has_batch(&r, w));
    assert!(!has_batch(&r, u));

    // an outgoing batch fails only once past the clock skew margin
    let idx = sent.batch_transfer_idx;
    set_expiration(&s, idx, now_secs() - 1);
    let res = s.fail_transfers(s_on.clone(), None, false, false);
    assert_eq!(res.await, Ok(false));
    assert_eq!(transfer_at(&s, idx).status, waiting);
    let margin = i64::from(PROXY_CLOCK_SKEW_MARGIN_SECS);
    set_expiration(&s, idx, now_secs() - margin - 1);
    let res = s.fail_transfers(s_on.clone(), None, false, false);
    assert_eq!(res.await, Ok(true));
    assert_eq!(transfer_at(&s, idx).status, TransferStatus::Failed);
}

// An out-of-band receive in WaitingSafeHeight can be failed.
#[wasm_bindgen_test]
async fn out_of_band_fail_waiting_safe_height() {
    let _reset = ResetMocks;
    let (_, _, mut r, r_on, _, rcv2, _) = park_on_safe_height(false, true).await;
    spy_rpc();
    clear_rpc_hooks();
    let idx = rcv2.batch_transfer_idx;
    assert_eq!(
        r.fail_transfers(r_on, Some(idx), false, false).await,
        Ok(true)
    );
    let status = transfer_of(&r, &rcv2.recipient_id).status;
    assert_eq!(status, TransferStatus::Failed);
    assert_eq!(rpc_total(), 0);
}

// noAssetOnly skips an asset-bound out-of-band batch, and a live reusable invoice keeps its batch.
#[wasm_bindgen_test]
async fn out_of_band_fail_and_delete_no_asset_only() {
    let (mut r, r_on) = sender().await;
    let asset_id = issue(&r);
    let exp = default_rcv_expiration();
    let data = blind_rcv(&mut r, &r_on, None, Assignment::Any, exp, vec![]);
    let free = data.await.unwrap().batch_transfer_idx;
    let asset = Some(asset_id.clone());
    let data = blind_rcv(&mut r, &r_on, asset, Assignment::Any, exp, vec![]);
    let bound = data.await.unwrap().batch_transfer_idx;
    set_expiration(&r, free, now_secs() - 1);
    set_expiration(&r, bound, now_secs() - 1);

    let res = r.fail_transfers(r_on.clone(), None, true, false);
    assert_eq!(res.await, Ok(true));
    assert_eq!(transfer_at(&r, free).status, TransferStatus::Failed);
    let waiting = TransferStatus::WaitingCounterparty;
    assert_eq!(transfer_at(&r, bound).status, waiting);
    let res = r.fail_transfers(r_on.clone(), Some(bound), true, false);
    assert_eq!(res.await, Err(Error::CannotFailBatchTransfer));
    let res = r.fail_transfers(r_on.clone(), Some(bound), false, false);
    assert_eq!(res.await, Ok(true));

    let exp = default_rcv_expiration();
    let inv = reusable_receive(&mut r, &r_on, false, 2, None, exp)
        .await
        .batch_transfer_idx;
    let res = r.fail_transfers(r_on.clone(), Some(inv), false, false);
    assert_eq!(res.await, Ok(true));

    let res = r.delete_transfers(Some(bound), true);
    assert_eq!(res, Err(Error::CannotDeleteBatchTransfer));
    assert_eq!(r.delete_transfers(None, true), Ok(true));
    assert!(!has_batch(&r, free));
    assert!(has_batch(&r, bound));
    assert!(has_batch(&r, inv));
    assert_eq!(r.delete_transfers(None, false), Ok(true));
    assert!(!has_batch(&r, bound));
    assert_eq!(transfer_at(&r, inv).status, TransferStatus::Failed);
}

/// A wallet with BTC to pay a receive.
pub(super) async fn payer() -> (Wallet, Online) {
    let (mut wallet, online) = new_wallet().await;
    fund_and_sync(&mut wallet, &online, "1.0").await;
    (wallet, online)
}

/// The payer pays the address of a witness receive of `r`, which sees the unconfirmed TX.
/// Return the receive, the txid and the UTXO.
async fn received(
    r: &mut Wallet,
    r_on: &Online,
    p: &mut Wallet,
    p_on: &Online,
) -> (ReceiveData, String, Outpoint) {
    let data = witness_rcv(
        r,
        r_on,
        None,
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap();
    let address = data.address.clone().unwrap();
    let txid = p
        .send_btc(p_on.clone(), address, 5000, 1, false)
        .await
        .unwrap();
    wait_unconfirmed(&txid).await;
    let utxo = sync_until_utxo_of_tx(r, r_on, &txid, true).await;
    (data, txid, utxo.outpoint)
}

/// A UTXO of `r` the payer can replace. Its receive fails, so a blind receive can pick it.
/// Return the UTXO and its txid.
pub(super) async fn replaceable_utxo(
    r: &mut Wallet,
    r_on: &Online,
    p: &mut Wallet,
    p_on: &Online,
) -> (Outpoint, String) {
    let (data, txid, utxo) = received(r, r_on, p, p_on).await;
    let failed = r
        .fail_transfers(r_on.clone(), Some(data.batch_transfer_idx), false, true)
        .await;
    assert_eq!(failed, Ok(true));
    (utxo, txid)
}

/// rgb-lib `receive_replaced` and `receive_replaced_by_tx_paying_same_address`: a new TX to the
/// same address replaces the payment. One sync drops the old output and flags the new one.
#[wasm_bindgen_test]
async fn receive_replaced() {
    let (mut r, r_on) = new_wallet().await;
    let (mut p1, p1_on) = payer().await;
    let (mut p2, p2_on) = payer().await;
    let (data, first, received) = received(&mut r, &r_on, &mut p1, &p1_on).await;

    let _hidden = hide_tx(&first);
    // from another payer, so it does not spend the change of the hidden TX
    let second = p2
        .send_btc(p2_on.clone(), data.address.unwrap(), 3300, 1, false)
        .await
        .unwrap();
    wait_unconfirmed(&second).await;
    sync_keychains(&mut r, &r_on, SyncStrategy::FastSync).await;
    assert!(
        listed_utxo(&mut r, |u| u.outpoint == received)
            .await
            .is_none()
    );
    let new = listed_utxo(&mut r, |u| u.outpoint.txid == second)
        .await
        .unwrap();
    assert!(new.exists);
    let txo = r.database.get_txo(&new.outpoint).unwrap().unwrap();
    assert!(txo.pending_witness);
    // the colored balance comes from BDK and does not count the old output
    let listed_sats: u64 = r
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .into_iter()
        .filter(|u| u.utxo.colorable && u.utxo.exists)
        .map(|u| u.utxo.btc_amount)
        .sum();
    let balance = r.get_btc_balance(None, true).await.unwrap();
    assert_eq!(balance.colored.future, listed_sats);
    reopened_checked(r).await;
}

/// A witness receive with an accepted consignment and a synced, unconfirmed output.
async fn witness_received() -> (Wallet, Online, String) {
    let (mut s, s_on) = sender().await;
    let asset_id = issue(&s);
    let (mut r, r_on) = new_wallet().await;
    let rid = receive_witness(&mut r, &r_on, 100, PROXY_URL).await;
    let map = HashMap::from([(asset_id, vec![recipient(&rid, 100, Some(1000), PROXY_URL)])]);
    let (_, txid) = begin_end(&mut s, &s_on, map, false).await;
    refresh(&mut r, &r_on).await;
    wait_unconfirmed(&txid).await;
    // the TXO of the accepted consignment does not exist until the TX is synced
    sync_until_utxo_of_tx(&mut r, &r_on, &txid, true).await;
    (r, r_on, txid)
}

/// rgb-lib `witness_receive_replaced` and `receive_tx_reported_again`: the TXO of a replaced TX
/// does not exist. FastSync restores it when the indexer reports the TX again.
#[wasm_bindgen_test]
async fn witness_receive_replaced() {
    let (mut r, r_on, txid) = witness_received().await;
    let hidden = hide_tx(&txid);
    sync_keychains(&mut r, &r_on, SyncStrategy::FastSync).await;
    assert!(
        !listed_utxo(&mut r, |u| u.outpoint.txid == txid)
            .await
            .unwrap()
            .exists
    );
    let (mut r, r_on) = reopened_checked(r).await;
    drop(hidden);
    // a sighting in the second of the eviction keeps the TX evicted
    sleep_ms(1100).await;
    sync_until_utxo_of_tx(&mut r, &r_on, &txid, true).await;
}

/// rgb-lib `blinded_utxo_replaced`: the wallet refuses a consignment for a replaced blinded UTXO
/// and does not register the asset.
#[wasm_bindgen_test]
async fn blinded_utxo_replaced() {
    let (mut s, s_on) = sender().await;
    let asset_id = issue(&s);
    let (mut r, r_on) = new_wallet().await;
    let (mut p, p_on) = payer().await;
    let (utxo, ptx) = replaceable_utxo(&mut r, &r_on, &mut p, &p_on).await;
    let data = blind_rcv(
        &mut r,
        &r_on,
        None,
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap();

    let _hidden = hide_tx(&ptx);
    sync_keychains(&mut r, &r_on, SyncStrategy::FastSync).await;
    assert!(listed_utxo(&mut r, |u| u.outpoint == utxo).await.is_none());

    let map = HashMap::from([(
        asset_id,
        vec![recipient(&data.recipient_id, 100, None, PROXY_URL)],
    )]);
    let (_, txid) = begin_end(&mut s, &s_on, map, false).await;
    refresh(&mut r, &r_on).await;
    refresh(&mut s, &s_on).await;
    assert_eq!(
        transfer_of(&r, &data.recipient_id).status,
        TransferStatus::Failed
    );
    let sent = s
        .list_transfers(AssetFilter::AnyOrNone, TransferScope::All)
        .unwrap()
        .into_iter()
        .find(|t| t.kind == TransferKind::Send && t.txid.as_deref() == Some(txid.as_str()))
        .unwrap();
    assert_eq!(sent.status, TransferStatus::Failed);
    assert!(
        r.list_assets(vec![])
            .unwrap()
            .nia
            .unwrap_or_default()
            .is_empty()
    );
}
