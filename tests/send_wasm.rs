use std::{collections::HashMap, str::FromStr};

use wasm_bindgen::JsValue;
use wasm_bindgen_test::*;

wasm_bindgen_test_configure!(run_in_browser);

mod utils;

use rgb_lib_wasm::bitcoin::psbt::Psbt;
use rgb_lib_wasm::keys::{WitnessVersion, generate_keys};
use rgb_lib_wasm::no_wallet::{BundleFilter, inspect_consignment};
use rgb_lib_wasm::wallet::TransferKind;
use rgb_lib_wasm::wallet::{
    AssetFilter, Balance, DatabaseType, Online, Outpoint, Recipient, SendBeginResult,
    SinglesigKeys, Transfer, TransferScope, Wallet, WalletData, WitnessData,
};
use rgb_lib_wasm::{
    AssetSchema, Assignment, BitcoinNetwork, Encryption, Error, ReceiveAmountPolicy, TransferStatus,
};
use utils::*;

// the maximum the wallet accepts
const MAX_EXPIRATION_SECS: u64 = 10 * 365 * 24 * 60 * 60;
const DOWN: &str = "rpc://127.0.0.1:1/json-rpc";

fn test_wallet_data(
    schemas: Vec<AssetSchema>,
    witness_version: WitnessVersion,
) -> (WalletData, SinglesigKeys) {
    let keys = generate_keys(BitcoinNetwork::Regtest, witness_version);
    (
        WalletData {
            data_dir: "/tmp/rgb_send".to_string(),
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

async fn create_utxos(
    wallet: &mut Wallet,
    online: &Online,
    up_to: bool,
    num: Option<u8>,
    size: Option<u32>,
) {
    let unsigned = wallet
        .create_utxos_begin(online.clone(), up_to, false, num, size, 1, true, false)
        .await
        .unwrap();
    let signed = wallet.sign_psbt(unsigned, None).unwrap();
    let txid = txid_of(&signed);
    wallet
        .create_utxos_end(online.clone(), signed)
        .await
        .unwrap();
    // A block can miss the TX before it reaches the mining node: mine until it confirms.
    let status = format!("{ESPLORA_URL}/tx/{txid}/status");
    for _ in 0..20 {
        mine_blocks(1).await;
        wait_for_esplora_sync().await;
        let res = reqwest::get(&status).await.unwrap().text().await.unwrap();
        if res.contains("\"confirmed\":true") {
            break;
        }
        sleep_ms(500).await;
    }
    full_sync(wallet, &online).await;
}

async fn new_wallet() -> (Wallet, Online) {
    new_wallet_as(WitnessVersion::Taproot).await
}

async fn new_wallet_as(witness_version: WitnessVersion) -> (Wallet, Online) {
    let (wd, keys) = test_wallet_data(vec![AssetSchema::Nia, AssetSchema::Cfa], witness_version);
    let mut wallet = Wallet::new(wd, keys).await.unwrap();
    let online = wallet.go_online(go_online_options(false)).await.unwrap();
    (wallet, online)
}

async fn sender() -> (Wallet, Online) {
    sender_as(WitnessVersion::Taproot).await
}

async fn sender_as(witness_version: WitnessVersion) -> (Wallet, Online) {
    let (mut wallet, online) = new_wallet_as(witness_version).await;
    fund_and_sync(&mut wallet, &online, "1.0").await;
    create_utxos(&mut wallet, &online, true, Some(10), None).await;
    (wallet, online)
}

fn issue(wallet: &Wallet, ticker: &str, amount: u64) -> String {
    wallet
        .issue_asset_nia(ticker.to_string(), "Test".to_string(), 0, vec![amount])
        .unwrap()
        .asset_id
}

async fn blind(wallet: &mut Wallet, online: &Online, amount: u64, url: &str) -> String {
    blind_rcv(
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

async fn begin(
    wallet: &mut Wallet,
    online: &Online,
    map: HashMap<String, Vec<Recipient>>,
    donation: bool,
    dry_run: bool,
) -> (SendBeginResult, String, String) {
    begin_with(
        wallet,
        online,
        map,
        donation,
        dry_run,
        default_send_expiration(),
    )
    .await
}

async fn begin_with(
    wallet: &mut Wallet,
    online: &Online,
    map: HashMap<String, Vec<Recipient>>,
    donation: bool,
    dry_run: bool,
    expiration: u64,
) -> (SendBeginResult, String, String) {
    let res = wallet
        .send_begin(
            online.clone(),
            map,
            donation,
            1,
            1,
            expiration,
            Some(transport_endpoint(PROXY_URL)),
            None,
            dry_run,
        )
        .await
        .unwrap();
    let signed = wallet.sign_psbt(res.psbt.clone(), None).unwrap();
    let txid = Psbt::from_str(&signed)
        .unwrap()
        .unsigned_tx
        .compute_txid()
        .to_string();
    (res, signed, txid)
}

async fn begin_dry(
    wallet: &mut Wallet,
    online: &Online,
    map: HashMap<String, Vec<Recipient>>,
    expiration: u64,
) -> Result<SendBeginResult, Error> {
    begin_dry_as(wallet, online, map, false, expiration).await
}

async fn begin_dry_as(
    wallet: &mut Wallet,
    online: &Online,
    map: HashMap<String, Vec<Recipient>>,
    donation: bool,
    expiration: u64,
) -> Result<SendBeginResult, Error> {
    wallet
        .send_begin(
            online.clone(),
            map,
            donation,
            1,
            1,
            expiration,
            Some(transport_endpoint(PROXY_URL)),
            None,
            true,
        )
        .await
}

async fn end(wallet: &mut Wallet, online: &Online, signed: &str) -> Result<(String, i32), Error> {
    wallet
        .send_end(online.clone(), signed.to_string())
        .await
        .map(|r| (r.txid, r.batch_transfer_idx))
}

fn sends(wallet: &Wallet, txid: &str) -> Vec<Transfer> {
    wallet
        .list_transfers(AssetFilter::AnyOrNone, TransferScope::All)
        .unwrap()
        .into_iter()
        .filter(|t| t.kind == TransferKind::Send && t.txid.as_deref() == Some(txid))
        .collect()
}

// Make every consignment post to the proxy at `url_part` fail, or stop the failures.
fn fail_posts(url_part: &str, fail: bool) {
    clear_rpc_hooks();
    if fail {
        rpc_fail(url_part, "consignment.post");
    }
}

fn balance(wallet: &Wallet, asset_id: &str) -> u64 {
    wallet
        .get_asset_balance(asset_id.to_string())
        .unwrap()
        .settled
}

#[wasm_bindgen_test]
async fn begin_end() {
    let (mut wallet, online) = sender().await;
    let asset_id = issue(&wallet, "TST", 1000);
    let (mut rcv, rcv_online) = sender().await;
    let rid = blind(&mut rcv, &rcv_online, 66, PROXY_URL).await;
    let map = HashMap::from([(asset_id.clone(), vec![recipient(&rid, 66, None, PROXY_URL)])]);
    wallet.backup("pw").unwrap();
    assert!(!wallet.backup_info().unwrap());

    // a dry run saves no transfer
    let (res, dry_signed, txid) = begin(&mut wallet, &online, map.clone(), false, true).await;
    assert_eq!(res.batch_transfer_idx, None);
    assert!(sends(&wallet, &txid).is_empty());
    assert!(!wallet.backup_info().unwrap());
    let (mut saved, saved_online) = saved_wallet(&wallet).await;
    assert_eq!(
        saved.send_btc_end(saved_online, dry_signed).await,
        Err(Error::WrongOperation { txid: txid.clone() })
    );

    // the operation expires at least the margin before the earliest invoice
    let early_rid = blind_rcv(
        &mut rcv,
        &rcv_online,
        None,
        Assignment::Fungible(34),
        default_rcv_expiration() - 1000,
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap()
    .recipient_id;
    let early = recipient(&early_rid, 34, None, PROXY_URL);
    let latest = early.expiration_timestamp.unwrap() - 600;
    let two = HashMap::from([(
        asset_id.clone(),
        vec![recipient(&rid, 66, None, PROXY_URL), early],
    )]);
    spy_rpc();
    clear_rpc_hooks();
    assert!(
        begin_dry(&mut wallet, &online, two.clone(), latest)
            .await
            .is_ok()
    );
    // each distinct proxy gets one call
    assert_eq!(rpc_count("server.info"), 1);
    assert!(matches!(
        begin_dry(&mut wallet, &online, two, latest + 1).await,
        Err(Error::InvalidExpiration)
    ));
    // the operation expires at least the clock-skew margin and at most the maximum from now
    assert!(matches!(
        begin_dry(&mut wallet, &online, map.clone(), now_secs() + 240).await,
        Err(Error::InvalidExpiration)
    ));
    // a donation has no invoice bound, only the maximum
    let far = now_secs() + MAX_EXPIRATION_SECS;
    assert!(matches!(
        begin_dry_as(&mut wallet, &online, map.clone(), true, far + 60).await,
        Err(Error::InvalidExpiration)
    ));
    assert!(
        begin_dry_as(&mut wallet, &online, map.clone(), true, far - 60)
            .await
            .is_ok()
    );

    let (res, signed, txid) = begin(&mut wallet, &online, map.clone(), false, false).await;
    let idx = res.batch_transfer_idx.unwrap();
    // the Initiated send reserves the only asset allocation
    assert!(
        wallet
            .send_begin(
                online.clone(),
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
            .is_err()
    );
    let saved = sends(&wallet, &txid);
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].status, TransferStatus::Initiated);
    assert_eq!(saved[0].batch_transfer_idx, idx);
    assert!(wallet.backup_info().unwrap());
    assert_eq!(res.details.min_confirmations, 1);
    assert!(!res.details.is_donation);
    assert!(!res.details.fascia.is_empty());

    let ended = wallet
        .send_end(online.clone(), signed.to_string())
        .await
        .unwrap();
    assert_eq!((ended.txid, ended.batch_transfer_idx), (txid.clone(), idx));
    assert_eq!(ended.entropy, res.details.entropy);
    let saved = sends(&wallet, &txid);
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].status, TransferStatus::WaitingCounterparty);
    let res = wallet.provide_out_of_band_ack(online, rid).await;
    assert!(
        matches!(res, Err(Error::CannotProvideOutOfBandAck { details })
        if details == "recipient uses an automated transport; use refresh() to complete it instead")
    );
}

#[wasm_bindgen_test]
async fn send_end_retry_after_post_failure() {
    let (mut wallet, online) = new_wallet().await;
    fund_and_sync(&mut wallet, &online, "1.0").await;
    create_utxos(&mut wallet, &online, false, Some(1), None).await;
    let asset_id = issue(&wallet, "TST", 1000);
    let (mut rcv, rcv_online) = sender().await;

    // a send whose second post fails can be failed
    let ra = blind(&mut rcv, &rcv_online, 66, PROXY_URL).await;
    let rb = blind(&mut rcv, &rcv_online, 34, PROXY_B_URL).await;
    let map = HashMap::from([(
        asset_id.clone(),
        vec![
            recipient(&ra, 66, None, PROXY_URL),
            recipient(&rb, 34, None, PROXY_B_URL),
        ],
    )]);
    let (res, signed, txid) = begin(&mut wallet, &online, map, false, false).await;
    let idx = res.batch_transfer_idx.unwrap();
    fail_posts(":3010", true);
    assert!(matches!(
        end(&mut wallet, &online, &signed).await,
        Err(Error::Proxy { .. })
    ));
    let saved = sends(&wallet, &txid);
    assert_eq!(saved.len(), 2);
    assert!(saved.iter().all(|t| t.status == TransferStatus::Initiated));
    assert!(
        wallet
            .fail_transfers(online.clone(), Some(idx), false, false)
            .await
            .unwrap()
    );
    assert!(
        sends(&wallet, &txid)
            .iter()
            .all(|t| t.status == TransferStatus::Failed)
    );
    // fail_transfers saves the failed status
    let (saved, _) = saved_wallet(&wallet).await;
    let stored = sends(&saved, &txid);
    assert_eq!(stored.len(), 2);
    assert!(stored.iter().all(|t| t.status == TransferStatus::Failed));
    drop(saved);
    fail_posts(":3010", false);
    assert_eq!(
        end(&mut wallet, &online, &signed).await,
        Err(Error::CannotEndTransfer { txid })
    );

    // the second post fails after the first succeeds: the signed TX is revoked
    let ra = blind(&mut rcv, &rcv_online, 66, PROXY_URL).await;
    let rb = blind(&mut rcv, &rcv_online, 34, PROXY_B_URL).await;
    let map = HashMap::from([(
        asset_id.clone(),
        vec![
            recipient(&ra, 66, None, PROXY_URL),
            recipient(&rb, 34, None, PROXY_B_URL),
        ],
    )]);
    let (res, signed, txid) = begin(&mut wallet, &online, map, false, false).await;
    let idx = res.batch_transfer_idx.unwrap();
    let transfer_idx = sends(&wallet, &txid)[0].idx;
    assert_eq!(wallet.get_consignment(transfer_idx), Ok(None));
    // proxy B stores the consignment, then the post fails
    clear_rpc_hooks();
    rpc_hook(
        ":3010",
        "consignment.post",
        "throw new TypeError('injected failure')",
    );
    assert!(matches!(
        end(&mut wallet, &online, &signed).await,
        Err(Error::Proxy { .. })
    ));
    fail_posts(":3010", false);
    // the failed end keeps the consignment it built
    let built = wallet.get_consignment(transfer_idx).unwrap();
    assert!(built.is_some());
    let saved = sends(&wallet, &txid);
    assert_eq!(saved.len(), 2);
    assert!(
        saved
            .iter()
            .all(|t| t.status == TransferStatus::Initiated && t.batch_transfer_idx == idx)
    );
    let (reloaded, online) = saved_wallet(&wallet).await;
    drop(wallet);
    let mut wallet = reloaded;
    assert_eq!(wallet.get_consignment(transfer_idx), Ok(built));
    clear_rpc_hooks();
    assert_eq!(
        end(&mut wallet, &online, &signed).await,
        Err(Error::SendCancelled)
    );
    assert_eq!(rpc_total(), 0);
    assert!(
        sends(&wallet, &txid)
            .iter()
            .all(|t| t.status == TransferStatus::Initiated)
    );
    // every recipient ACKs, but cannot get the revoked TX
    refresh(&mut rcv, &rcv_online).await;
    assert_eq!(
        transfer_of(&rcv, &ra).status,
        TransferStatus::WaitingBroadcast
    );
    assert_eq!(
        transfer_of(&rcv, &rb).status,
        TransferStatus::WaitingBroadcast
    );
    let (reloaded, online) = saved_wallet(&wallet).await;
    drop(wallet);
    let mut wallet = reloaded;
    refresh(&mut wallet, &online).await;
    assert!(
        sends(&wallet, &txid)
            .iter()
            .all(|t| t.status == TransferStatus::Initiated)
    );
    clear_rpc_hooks();
    assert_eq!(
        wallet
            .fail_transfers(online.clone(), Some(idx), false, false)
            .await,
        Ok(true)
    );
    assert_eq!(rpc_count("ack.clean"), 1);
    assert!(
        sends(&wallet, &txid)
            .iter()
            .all(|t| t.status == TransferStatus::Failed)
    );
    let balance = wallet.get_asset_balance(asset_id).unwrap();
    assert_eq!((balance.settled, balance.spendable), (1000, 1000));
}

// A browser cannot crash between the posts. A failed post and a failed revoke stand in:
// the send is saved with a post missing.
async fn send_to_oneself_crash_impl(dry_run: bool) {
    let (mut wallet, online) = sender().await;
    let asset_id = issue(&wallet, "TST", 1000);
    let r1 = blind(&mut wallet, &online, 66, PROXY_URL).await;
    let r2 = witness_rcv(
        &mut wallet,
        &online,
        None,
        Assignment::Fungible(33),
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_B_URL)],
    )
    .await
    .unwrap()
    .recipient_id;
    let map = HashMap::from([(
        asset_id.clone(),
        vec![
            recipient(&r1, 66, None, PROXY_URL),
            recipient(&r2, 33, Some(1000), PROXY_B_URL),
        ],
    )]);
    let (res, signed, txid) = begin(&mut wallet, &online, map, false, dry_run).await;
    if !dry_run {
        // the blinded receive of the wallet itself is ours
        let inspection = wallet
            .inspect_fascia(
                res.psbt.clone(),
                &res.details.fascia,
                Some(res.details.entropy),
                u64::MAX,
                u32::MAX,
            )
            .unwrap();
        let concealed: Vec<_> = inspection.operations[0].transitions[0]
            .outputs
            .iter()
            .filter(|o| o.is_concealed)
            .map(|o| (o.assignment.clone(), o.is_ours))
            .collect();
        assert_eq!(concealed, vec![(Assignment::Fungible(66), Some(true))]);
    }
    fail_posts(":3010", true);
    rpc_fail(PROXY_URL, "ack.clean");
    let (first_txid, first_idx) = end(&mut wallet, &online, &signed).await.unwrap();
    assert_eq!(first_txid, txid);
    let saved = sends(&wallet, &txid);
    assert_eq!(saved.len(), 2);
    assert!(saved.iter().all(|t| {
        t.status == TransferStatus::WaitingCounterparty && t.batch_transfer_idx == first_idx
    }));
    refresh(&mut wallet, &online).await;
    assert_eq!(transfer_of(&wallet, &r1).txid, Some(txid.clone()));

    fail_posts(":3010", false);
    let (end_txid, idx) = end(&mut wallet, &online, &signed).await.unwrap();
    assert_eq!(end_txid, txid);
    assert_eq!(idx, first_idx);
    if let Some(begin_idx) = res.batch_transfer_idx {
        assert_eq!(idx, begin_idx);
    }
    let transfers = wallet
        .list_transfers(AssetFilter::AnyOrNone, TransferScope::All)
        .unwrap();
    assert_eq!(transfers.len(), 5);
    let count = |k: TransferKind| transfers.iter().filter(|t| t.kind == k).count();
    assert_eq!(count(TransferKind::Issuance), 1);
    assert_eq!(count(TransferKind::Send), 2);
    assert_eq!(count(TransferKind::ReceiveBlind), 1);
    assert_eq!(count(TransferKind::ReceiveWitness), 1);
    assert!(
        sends(&wallet, &txid)
            .iter()
            .all(|t| t.status == TransferStatus::WaitingCounterparty)
    );
    let begin_psbt = Psbt::from_str(&res.psbt).unwrap().serialize();
    assert!(
        sends(&wallet, &txid)
            .iter()
            .all(|t| t.psbt.as_ref() == Some(&begin_psbt))
    );
    let r1_transfer = transfers
        .iter()
        .find(|t| t.kind == TransferKind::ReceiveBlind)
        .unwrap();
    assert_eq!(r1_transfer.status, TransferStatus::WaitingBroadcast);
}

#[wasm_bindgen_test]
async fn send_to_oneself_crash_dry_run() {
    send_to_oneself_crash_impl(true).await;
}

#[wasm_bindgen_test]
async fn send_to_oneself_crash_no_dry_run() {
    send_to_oneself_crash_impl(false).await;
}

async fn send_extra_allocations_no_dry_run_impl(donation: bool) {
    let (mut wallet, online) = new_wallet().await;
    fund_and_sync(&mut wallet, &online, "1.0").await;
    create_utxos(&mut wallet, &online, false, Some(1), None).await;
    let asset_a = issue(&wallet, "TSTA", 1000);
    let asset_b = wallet
        .issue_asset_cfa("TSTB".to_string(), None, 0, vec![2000], None)
        .unwrap()
        .asset_id;
    let colorable = async |w: &mut Wallet| {
        w.list_unspents(None, false, true)
            .await
            .unwrap()
            .into_iter()
            .filter(|u| u.utxo.colorable)
            .collect::<Vec<_>>()
    };
    let unspents = colorable(&mut wallet).await;
    assert_eq!(unspents.len(), 1);
    assert_eq!(unspents[0].rgb_allocations.len(), 2);
    create_utxos(&mut wallet, &online, false, Some(1), None).await;
    assert_eq!(colorable(&mut wallet).await.len(), 2);

    let (mut rcv, rcv_online) = sender().await;
    let rid = blind(&mut rcv, &rcv_online, 66, PROXY_URL).await;
    let map = HashMap::from([(asset_a.clone(), vec![recipient(&rid, 66, None, PROXY_URL)])]);
    let (res, signed, txid) = begin(&mut wallet, &online, map, donation, false).await;
    let idx = res.batch_transfer_idx.unwrap();
    let saved = sends(&wallet, &txid);
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].status, TransferStatus::Initiated);
    assert!(
        wallet
            .list_transfers(AssetFilter::Id(asset_b.clone()), TransferScope::All)
            .unwrap()
            .iter()
            .all(|t| t.kind != TransferKind::Send)
    );

    assert_eq!(
        end(&mut wallet, &online, &signed).await,
        Ok((txid.clone(), idx))
    );
    let saved = sends(&wallet, &txid);
    let expected = if donation {
        TransferStatus::WaitingConfirmations
    } else {
        TransferStatus::WaitingCounterparty
    };
    assert_eq!(saved[0].status, expected);
    assert!(saved[0].transport_endpoints[0].used);

    refresh(&mut rcv, &rcv_online).await;
    refresh(&mut wallet, &online).await;
    settle(&mut rcv, &rcv_online, &[rid.clone()]).await;
    settle(&mut wallet, &online, &[rid]).await;
    assert_eq!(balance(&wallet, &asset_a), 934);
    assert_eq!(balance(&rcv, &asset_a), 66);
    assert_eq!(balance(&wallet, &asset_b), 2000);
    assert!(colorable(&mut wallet).await.iter().any(|u| {
        u.rgb_allocations
            .iter()
            .any(|a| a.asset_id.as_deref() == Some(asset_b.as_str()) && a.settled)
    }));
}

#[wasm_bindgen_test]
async fn send_extra_allocations_no_dry_run() {
    send_extra_allocations_no_dry_run_impl(false).await;
}

#[wasm_bindgen_test]
async fn send_extra_allocations_no_dry_run_donation() {
    send_extra_allocations_no_dry_run_impl(true).await;
}

// With `end_first`, the first send is ended before it is failed.
async fn blinded_change_impl(end_first: bool) {
    let (mut w1, o1) = new_wallet().await;
    fund_and_sync(&mut w1, &o1, "1.0").await;
    create_utxos(&mut w1, &o1, true, Some(2), Some(487)).await;
    let asset_id = issue(&w1, "TST", 1000);
    let (mut w2, o2) = sender().await;

    // send 1: to a failed invoice, then fail the send
    let rd = blind_rcv(
        &mut w2,
        &o2,
        None,
        Assignment::Fungible(66),
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap();
    assert!(
        w2.fail_transfers(o2.clone(), Some(rd.batch_transfer_idx), false, false)
            .await
            .unwrap()
    );
    let map = HashMap::from([(
        asset_id.clone(),
        vec![recipient(&rd.recipient_id, 66, None, PROXY_URL)],
    )]);
    let (res, signed, _) = begin(&mut w1, &o1, map, false, false).await;
    if end_first {
        end(&mut w1, &o1, &signed).await.unwrap();
    } else {
        // the Initiated send reserves the only asset UTXO
        let rid = blind(&mut w2, &o2, 66, PROXY_URL).await;
        let map = HashMap::from([(asset_id.clone(), vec![recipient(&rid, 66, None, PROXY_URL)])]);
        assert!(
            w1.send_begin(
                o1.clone(),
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
            .is_err()
        );
    }
    assert!(
        w1.fail_transfers(o1.clone(), res.batch_transfer_idx, false, false)
            .await
            .unwrap()
    );

    // sends 2 and 3 complete
    for round in 0..2 {
        if round == 1 {
            create_utxos(&mut w1, &o1, false, Some(1), Some(487)).await;
        }
        let rid = blind(&mut w2, &o2, 66, PROXY_URL).await;
        let map = HashMap::from([(asset_id.clone(), vec![recipient(&rid, 66, None, PROXY_URL)])]);
        let (_, signed, _) = begin(&mut w1, &o1, map, false, false).await;
        end(&mut w1, &o1, &signed).await.unwrap();
        refresh(&mut w2, &o2).await;
        refresh(&mut w1, &o1).await;
        settle(&mut w2, &o2, &[rid.clone()]).await;
        settle(&mut w1, &o1, &[rid]).await;
    }
    assert_eq!(balance(&w2, &asset_id), 132);
    assert_eq!(balance(&w1, &asset_id), 868);
    // send 4 goes back
    let rid = blind(&mut w1, &o1, 66, PROXY_URL).await;
    let map = HashMap::from([(asset_id.clone(), vec![recipient(&rid, 66, None, PROXY_URL)])]);
    let (_, signed, _) = begin(&mut w2, &o2, map, false, false).await;
    end(&mut w2, &o2, &signed).await.unwrap();
    refresh(&mut w1, &o1).await;
    refresh(&mut w2, &o2).await;
    settle(&mut w1, &o1, &[rid.clone()]).await;
    settle(&mut w2, &o2, &[rid]).await;
    assert_eq!(balance(&w2, &asset_id), 66);
    assert_eq!(balance(&w1, &asset_id), 934);
}

#[wasm_bindgen_test]
async fn blinded_change_send_begin_only() {
    blinded_change_impl(false).await;
}

#[wasm_bindgen_test]
async fn blinded_change_failed_xfer() {
    blinded_change_impl(true).await;
}

#[wasm_bindgen_test]
async fn batch_donation_success() {
    let (mut wallet, online) = sender().await;
    let asset_a = issue(&wallet, "TSTA", 1000);
    let asset_b = issue(&wallet, "TSTB", 1000);
    let (mut rcv1, rcv1_online) = sender().await;
    let (mut rcv2, rcv2_online) = sender().await;
    let a1 = blind(&mut rcv1, &rcv1_online, 11, PROXY_URL).await;
    let b1 = blind(&mut rcv1, &rcv1_online, 25, PROXY_URL).await;
    let a2 = blind(&mut rcv2, &rcv2_online, 12, PROXY_URL).await;
    let b2 = blind(&mut rcv2, &rcv2_online, 22, PROXY_URL).await;
    let map = HashMap::from([
        (
            asset_a.clone(),
            vec![
                recipient(&a1, 11, None, PROXY_URL),
                recipient(&a2, 12, None, PROXY_URL),
            ],
        ),
        (
            asset_b.clone(),
            vec![
                recipient(&b1, 25, None, PROXY_URL),
                recipient(&b2, 22, None, PROXY_URL),
            ],
        ),
    ]);
    let (_, signed, txid) = begin(&mut wallet, &online, map, true, false).await;
    end(&mut wallet, &online, &signed).await.unwrap();
    // a donation cannot be ended twice
    assert_eq!(
        end(&mut wallet, &online, &signed).await,
        Err(Error::CannotEndTransfer { txid: txid.clone() })
    );
    assert!(
        sends(&wallet, &txid)
            .iter()
            .all(|t| t.status == TransferStatus::WaitingConfirmations)
    );

    // a donation skips WaitingBroadcast
    assert_eq!(
        transfer_of(&rcv1, &a1).status,
        TransferStatus::WaitingCounterparty
    );
    refresh(&mut rcv1, &rcv1_online).await;
    refresh(&mut rcv2, &rcv2_online).await;
    for (w, rid) in [(&rcv1, &a1), (&rcv1, &b1), (&rcv2, &a2), (&rcv2, &b2)] {
        assert_eq!(
            transfer_of(w, rid).status,
            TransferStatus::WaitingConfirmations
        );
    }

    settle(&mut rcv1, &rcv1_online, &[a1.clone(), b1.clone()]).await;
    settle(&mut rcv2, &rcv2_online, &[a2.clone(), b2.clone()]).await;
    settle(&mut wallet, &online, &[a1, a2, b1, b2]).await;
    assert_eq!(balance(&rcv1, &asset_a), 11);
    assert_eq!(balance(&rcv1, &asset_b), 25);
    assert_eq!(balance(&rcv2, &asset_a), 12);
    assert_eq!(balance(&rcv2, &asset_b), 22);
    assert_eq!(balance(&wallet, &asset_a), 977);
    assert_eq!(balance(&wallet, &asset_b), 953);
}

// Settled amount of an asset on each colorable UTXO that holds some.
async fn amounts(wallet: &mut Wallet, asset_id: &str) -> Vec<(Outpoint, u64)> {
    wallet
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .into_iter()
        .filter(|u| u.utxo.colorable)
        .map(|u| {
            let amount = u
                .rgb_allocations
                .iter()
                .filter(|a| a.settled && a.asset_id.as_deref() == Some(asset_id))
                .map(|a| match a.assignment {
                    Assignment::Fungible(n) => n,
                    _ => 0,
                })
                .sum::<u64>();
            (u.utxo.outpoint, amount)
        })
        .filter(|(_, amount)| *amount > 0)
        .collect()
}

#[wasm_bindgen_test]
async fn batch_send_keeps_allocations_on_inputs_selected_for_other_assets() {
    let (mut wallet, online) = new_wallet().await;
    fund_and_sync(&mut wallet, &online, "1.0").await;
    create_utxos(&mut wallet, &online, false, Some(1), None).await;
    let asset_x = issue(&wallet, "TSTX", 1000);
    let asset_y = issue(&wallet, "TSTY", 2000);
    create_utxos(&mut wallet, &online, false, Some(1), None).await;
    let (mut rcv, rcv_online) = sender().await;

    // u2: X change and all of Y
    let rid = blind(&mut rcv, &rcv_online, 66, PROXY_URL).await;
    let map = HashMap::from([(asset_x.clone(), vec![recipient(&rid, 66, None, PROXY_URL)])]);
    let (_, signed, _) = begin(&mut wallet, &online, map, false, false).await;
    end(&mut wallet, &online, &signed).await.unwrap();
    refresh(&mut rcv, &rcv_online).await;
    refresh(&mut wallet, &online).await;
    settle(&mut rcv, &rcv_online, &[rid.clone()]).await;
    settle(&mut wallet, &online, &[rid]).await;
    create_utxos(&mut wallet, &online, false, Some(2), None).await;

    // u1: X only
    let rid = blind(&mut wallet, &online, 10, PROXY_URL).await;
    let map = HashMap::from([(asset_x.clone(), vec![recipient(&rid, 10, None, PROXY_URL)])]);
    let (_, signed, _) = begin(&mut rcv, &rcv_online, map, false, false).await;
    end(&mut rcv, &rcv_online, &signed).await.unwrap();
    refresh(&mut wallet, &online).await;
    refresh(&mut rcv, &rcv_online).await;
    settle(&mut wallet, &online, &[rid.clone()]).await;
    settle(&mut rcv, &rcv_online, &[rid]).await;

    let mut x = amounts(&mut wallet, &asset_x).await;
    x.sort_by_key(|(_, n)| *n);
    assert_eq!(x.iter().map(|(_, n)| *n).collect::<Vec<_>>(), vec![10, 934]);
    assert_eq!(
        amounts(&mut wallet, &asset_y).await,
        vec![(x[1].0.clone(), 2000)]
    );
    assert_eq!(balance(&wallet, &asset_x), 944);
    assert_eq!(balance(&wallet, &asset_y), 2000);

    // X selects u1, Y selects u2
    let rx = blind(&mut rcv, &rcv_online, 10, PROXY_URL).await;
    let ry = blind(&mut rcv, &rcv_online, 50, PROXY_URL).await;
    let map = HashMap::from([
        (asset_x.clone(), vec![recipient(&rx, 10, None, PROXY_URL)]),
        (asset_y.clone(), vec![recipient(&ry, 50, None, PROXY_URL)]),
    ]);
    let (_, signed, _) = begin(&mut wallet, &online, map, false, false).await;
    end(&mut wallet, &online, &signed).await.unwrap();
    refresh(&mut rcv, &rcv_online).await;
    refresh(&mut wallet, &online).await;
    settle(&mut rcv, &rcv_online, &[rx.clone(), ry.clone()]).await;
    settle(&mut wallet, &online, &[rx, ry]).await;

    assert_eq!(balance(&rcv, &asset_x), 66);
    assert_eq!(balance(&rcv, &asset_y), 50);
    assert_eq!(balance(&wallet, &asset_y), 1950);
    assert_eq!(balance(&wallet, &asset_x), 934);
}

fn now_secs() -> u64 {
    (js_sys::Date::now() / 1000.0) as u64
}

/// Shift the clock the wallet reads (`Date.now`) by `secs` seconds. Zero restores it.
fn shift_clock(secs: i64) {
    js_sys::Function::new_with_args(
        "secs",
        "if (!globalThis.__rgbDateNow) globalThis.__rgbDateNow = Date.now;
        const real = globalThis.__rgbDateNow;
        Date.now = secs === 0 ? real : () => real.call(Date) + secs * 1000;",
    )
    .call1(&JsValue::NULL, &JsValue::from_f64(secs as f64))
    .unwrap();
}

/// Begin a send that expires at `expiration`, under the clock-skew margin from now.
/// The wallet clock runs the margin behind during the begin, so the begin accepts it.
async fn begin_short(
    wallet: &mut Wallet,
    online: &Online,
    map: HashMap<String, Vec<Recipient>>,
    expiration: u64,
) -> (SendBeginResult, String, String) {
    shift_clock(-300);
    let res = begin_with(wallet, online, map, false, false, expiration).await;
    shift_clock(0);
    res
}

async fn sleep_until(timestamp: u64) {
    let now = js_sys::Date::now() as u64;
    if timestamp * 1000 > now {
        sleep_ms((timestamp * 1000 - now) as u32).await;
    }
}

// The transfer ID of the first transfer registered by the last `ack.prepare`.
fn prepared_transfer_id() -> String {
    let params = rpc_capture("ack.prepare");
    let data = js_sys::Reflect::get(&params, &"transfer_data".into()).unwrap();
    js_sys::Object::keys(&data.into())
        .get(0)
        .as_string()
        .unwrap()
}

// A funded sender, a recipient and the signed PSBT of a send of 66 from one to the other.
async fn pending_send() -> (Wallet, Online, Wallet, Online, String, String, String, i32) {
    let (mut wallet, online) = sender().await;
    let (mut rcv, rcv_online) = sender().await;
    let (asset_id, rid, signed, idx) =
        begin_send_to(&mut wallet, &online, &mut rcv, &rcv_online, None).await;
    (wallet, online, rcv, rcv_online, asset_id, rid, signed, idx)
}

// Issue a new asset and begin a send of 66 of it to a new invoice of `rcv`.
async fn begin_send_to(
    wallet: &mut Wallet,
    online: &Online,
    rcv: &mut Wallet,
    rcv_online: &Online,
    encryption: Option<Encryption>,
) -> (String, String, String, i32) {
    let asset_id = issue(wallet, "TST", 1000);
    let rid = blind_rcv_enc(
        rcv,
        rcv_online,
        None,
        Assignment::Fungible(66),
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
        encryption,
    )
    .await
    .unwrap()
    .recipient_id;
    let map = HashMap::from([(asset_id.clone(), vec![recipient(&rid, 66, None, PROXY_URL)])]);
    let (res, signed, _) = begin(wallet, online, map, false, false).await;
    let idx = res.batch_transfer_idx.unwrap();
    (asset_id, rid, signed, idx)
}

fn txid_of(signed: &str) -> String {
    Psbt::from_str(signed)
        .unwrap()
        .unsigned_tx
        .compute_txid()
        .to_string()
}

#[wasm_bindgen_test]
async fn encryption_variants() {
    let (mut wallet, online) = sender().await;
    let (mut rcv, rcv_online) = sender().await;
    for encryption in [
        Encryption::Required,
        Encryption::Unsupported,
        Encryption::Optional,
    ] {
        let (asset_id, rid, signed, _) = begin_send_to(
            &mut wallet,
            &online,
            &mut rcv,
            &rcv_online,
            Some(encryption),
        )
        .await;
        end(&mut wallet, &online, &signed).await.unwrap();
        let plaintext = wallet
            .get_consignment(sends(&wallet, &txid_of(&signed))[0].idx)
            .unwrap()
            .unwrap();
        rpc_hook(
            PROXY_URL,
            "consignment.get",
            "globalThis.__rgbConsignment = res.result.consignment; return res;",
        );
        refresh(&mut rcv, &rcv_online).await;
        clear_rpc_hooks();
        let posted = js_sys::Reflect::get(&js_sys::global(), &"__rgbConsignment".into())
            .unwrap()
            .as_string()
            .unwrap();
        let posted =
            base64::Engine::decode(&base64::engine::general_purpose::STANDARD, posted).unwrap();
        // only Unsupported sends the consignment in plaintext
        assert_eq!(
            posted == plaintext,
            encryption == Encryption::Unsupported,
            "{encryption:?}"
        );
        // the TX released by the sender proxy is broadcast by the recipient
        assert_eq!(
            transfer_of(&rcv, &rid).status,
            TransferStatus::WaitingConfirmations,
            "{encryption:?}"
        );
        refresh(&mut wallet, &online).await;
        settle(&mut rcv, &rcv_online, std::slice::from_ref(&rid)).await;
        settle(&mut wallet, &online, std::slice::from_ref(&rid)).await;
        assert_eq!(balance(&rcv, &asset_id), 66, "{encryption:?}");
        assert_eq!(balance(&wallet, &asset_id), 934, "{encryption:?}");
    }
}

#[wasm_bindgen_test]
async fn forged_ack_signature_rejected() {
    spy_rpc();
    clear_rpc_hooks();
    let (mut wallet, online, _rcv, _rcv_online, _, _, signed, idx) = pending_send().await;
    let txid = end(&mut wallet, &online, &signed).await.unwrap().0;

    // a third party cannot forge an ACK: the proxy verifies its signature against the recipient
    // pubkey registered by the sender
    let forged = rpc_post(
        PROXY_URL,
        "ack.post",
        serde_json::json!({
            "transfer_id": prepared_transfer_id(),
            "ack": true,
            "signature": "00".repeat(64),
        }),
    )
    .await;
    assert_eq!(forged["error"]["code"], -503);

    // the forged ACK was not stored, so the sender is not tricked into broadcasting
    refresh(&mut wallet, &online).await;
    assert_eq!(
        sends(&wallet, &txid)[0].status,
        TransferStatus::WaitingCounterparty
    );
    assert_eq!(sends(&wallet, &txid)[0].batch_transfer_idx, idx);

    // the counterparty has not answered: fail changes nothing
    assert_eq!(
        wallet
            .fail_transfers(online.clone(), None, false, false)
            .await,
        Ok(false)
    );
    assert_eq!(sends(&wallet, &txid)[0].batch_transfer_idx, idx);
    assert_eq!(
        sends(&wallet, &txid)[0].status,
        TransferStatus::WaitingCounterparty
    );
}

// A consignment altered on the way fails the decryption, or the plaintext hash check when it is
// not encrypted.
#[wasm_bindgen_test]
async fn recipient_refuses_ciphertext_altered_in_transit() {
    let (mut wallet, online) = sender().await;
    let (mut rcv, rcv_online) = sender().await;
    for encryption in [Encryption::Unsupported, Encryption::Required] {
        let (_, rid, signed, _) = begin_send_to(
            &mut wallet,
            &online,
            &mut rcv,
            &rcv_online,
            Some(encryption),
        )
        .await;
        let txid = end(&mut wallet, &online, &signed).await.unwrap().0;
        rpc_hook(
            PROXY_URL,
            "consignment.get",
            "const c = res.result.consignment; \
             res.result.consignment = c.slice(0, -8) + (c.endsWith('AAAAAAAA') ? 'BBBBBBBB' : 'AAAAAAAA'); \
             return res;",
        );
        refresh(&mut rcv, &rcv_online).await;
        clear_rpc_hooks();
        assert_eq!(
            transfer_of(&rcv, &rid).status,
            TransferStatus::Failed,
            "{encryption:?}"
        );
        // the sender sees the NACK
        refresh(&mut wallet, &online).await;
        assert_eq!(
            sends(&wallet, &txid)[0].status,
            TransferStatus::Failed,
            "{encryption:?}"
        );
    }
}

// The sender proxy already holds a NACK for the recipient.
#[wasm_bindgen_test]
async fn nack_pre_existing_receiver_fails() {
    let (mut wallet, online, mut rcv, rcv_online, _, rid, signed, _) = pending_send().await;
    end(&mut wallet, &online, &signed).await.unwrap();
    rpc_hook(
        PROXY_URL,
        "ack.post",
        "res.error = { code: -100, message: 'cannot change' }; delete res.result; return res;",
    );
    refresh(&mut rcv, &rcv_online).await;
    clear_rpc_hooks();
    assert_eq!(transfer_of(&rcv, &rid).status, TransferStatus::Failed);
}

#[wasm_bindgen_test]
async fn recipient_operation_expired() {
    let (mut wallet, online) = sender().await;
    let asset_id = issue(&wallet, "TST", 1000);
    let (mut rcv1, o1) = sender().await;
    let (mut rcv2, o2) = sender().await;
    let rid1 = blind(&mut rcv1, &o1, 66, PROXY_URL).await;
    let rid2 = blind(&mut rcv2, &o2, 34, PROXY_URL).await;
    let map = HashMap::from([(
        asset_id,
        vec![
            recipient(&rid1, 66, None, PROXY_URL),
            recipient(&rid2, 34, None, PROXY_URL),
        ],
    )]);
    let expiration = now_secs() + 20;
    let (_, signed, _) = begin_short(&mut wallet, &online, map, expiration).await;
    end(&mut wallet, &online, &signed).await.unwrap();

    // recipient 1 ACKs, recipient 2 never does, so the TX is not released
    refresh(&mut rcv1, &o1).await;
    assert_eq!(
        transfer_of(&rcv1, &rid1).status,
        TransferStatus::WaitingBroadcast
    );
    sleep_until(expiration + 2).await;
    refresh(&mut rcv1, &o1).await;
    assert_eq!(transfer_of(&rcv1, &rid1).status, TransferStatus::Failed);
}

#[wasm_bindgen_test]
async fn send_end_after_expiration() {
    spy_rpc();
    clear_rpc_hooks();
    let (mut wallet, online2) = sender().await;
    let asset_id = issue(&wallet, "TST", 1000);
    let (mut rcv, rcv_online) = sender().await;
    let rid = blind(&mut rcv, &rcv_online, 66, PROXY_URL).await;
    let map = HashMap::from([(asset_id, vec![recipient(&rid, 66, None, PROXY_URL)])]);

    // an operation that expired before its registration cannot start
    let (mut other, other_online) = sender().await;
    let other_asset = issue(&other, "TST", 1000);
    let other_rid = blind(&mut rcv, &rcv_online, 66, PROXY_URL).await;
    let other_map = HashMap::from([(
        other_asset,
        vec![recipient(&other_rid, 66, None, PROXY_URL)],
    )]);
    let other_expiration = now_secs() + 10;
    let (_, other_signed, _) =
        begin_short(&mut other, &other_online, other_map, other_expiration).await;

    // the sender proxy registers the operation but its answer is lost: the send fails before any
    // post
    let expiration = now_secs() + 10;
    let (_, signed, txid) = begin_short(&mut wallet, &online2, map, expiration).await;
    rpc_hook(
        PROXY_URL,
        "ack.prepare",
        "throw new TypeError('injected failure')",
    );
    assert!(matches!(
        end(&mut wallet, &online2, &signed).await,
        Err(Error::Proxy { .. })
    ));
    assert_eq!(rpc_count("consignment.post"), 0);
    clear_rpc_hooks();
    let saved = sends(&wallet, &txid);
    assert!(!saved.is_empty());
    assert!(saved.iter().all(|t| t.status == TransferStatus::Initiated));

    // both operations expire in one wait
    sleep_until(other_expiration.max(expiration) + 1).await;
    assert!(matches!(
        end(&mut other, &other_online, &other_signed).await,
        Err(Error::ExpirationInvalid)
    ));

    // once expired, a retry only completes the local state, without posting again
    assert!(end(&mut wallet, &online2, &signed).await.is_ok());
    assert_eq!(rpc_count("consignment.post"), 0);
    assert_eq!(
        sends(&wallet, &txid)[0].status,
        TransferStatus::WaitingCounterparty
    );
}

#[wasm_bindgen_test]
async fn fail_before_ack_revokes_operation() {
    let (mut wallet, online, mut rcv, rcv_online, asset_id, rid, signed, idx) =
        pending_send().await;
    let txid = end(&mut wallet, &online, &signed).await.unwrap().0;
    assert!(
        wallet
            .fail_transfers(online.clone(), Some(idx), false, false)
            .await
            .unwrap()
    );
    assert_eq!(sends(&wallet, &txid)[0].status, TransferStatus::Failed);
    // the operation is revoked, so the recipient's ACK is refused
    refresh(&mut rcv, &rcv_online).await;
    assert_ne!(
        transfer_of(&rcv, &rid).status,
        TransferStatus::WaitingConfirmations
    );
    // the single-use invoice has had its transfer
    let map = HashMap::from([(asset_id, vec![recipient(&rid, 66, None, PROXY_URL)])]);
    assert!(matches!(
        begin_dry(&mut wallet, &online, map, default_send_expiration()).await,
        Err(Error::InvoiceQuotaExceeded)
    ));
}

#[wasm_bindgen_test]
async fn fail_after_recipient_ack_refused() {
    let (mut wallet, online, mut rcv, rcv_online, _, _, signed, idx) = pending_send().await;
    let txid = end(&mut wallet, &online, &signed).await.unwrap().0;
    refresh(&mut rcv, &rcv_online).await;
    assert_eq!(
        wallet
            .fail_transfers(online.clone(), Some(idx), false, false)
            .await,
        Err(Error::CannotFailBatchTransfer)
    );
    assert_ne!(sends(&wallet, &txid)[0].status, TransferStatus::Failed);

    // the sender expires after the recipient ACK: the released TX still settles
    let (mut wallet, online) = sender().await;
    let asset_id = issue(&wallet, "TST", 1000);
    let rid = blind(&mut rcv, &rcv_online, 66, PROXY_URL).await;
    let map = HashMap::from([(asset_id.clone(), vec![recipient(&rid, 66, None, PROXY_URL)])]);
    let expiration = now_secs() + 20;
    let (res, signed, _) = begin_short(&mut wallet, &online, map, expiration).await;
    let idx = res.batch_transfer_idx.unwrap();
    end(&mut wallet, &online, &signed).await.unwrap();
    refresh(&mut rcv, &rcv_online).await;
    assert_eq!(
        transfer_of(&rcv, &rid).status,
        TransferStatus::WaitingConfirmations
    );
    sleep_until(expiration + 2).await;
    assert_eq!(
        wallet
            .fail_transfers(online.clone(), Some(idx), false, false)
            .await,
        Err(Error::CannotFailBatchTransfer)
    );
    settle(&mut rcv, &rcv_online, std::slice::from_ref(&rid)).await;
    settle(&mut wallet, &online, std::slice::from_ref(&rid)).await;
    assert_eq!(balance(&wallet, &asset_id), 934);
}

// The sender proxy lost the operation after the recipient broadcast its TX.
#[wasm_bindgen_test]
async fn sender_proxy_lost_operation() {
    let (mut wallet, online, mut rcv, rcv_online, asset_id, rid, signed, _) = pending_send().await;
    end(&mut wallet, &online, &signed).await.unwrap();
    refresh(&mut rcv, &rcv_online).await;
    assert_eq!(
        transfer_of(&rcv, &rid).status,
        TransferStatus::WaitingConfirmations
    );
    rpc_hook(
        PROXY_URL,
        "ack.get",
        "res.error = { code: -104, message: 'not found' }; delete res.result; return res;",
    );
    settle(&mut rcv, &rcv_online, std::slice::from_ref(&rid)).await;
    settle(&mut wallet, &online, std::slice::from_ref(&rid)).await;
    clear_rpc_hooks();
    assert_eq!(balance(&wallet, &asset_id), 934);
}

#[wasm_bindgen_test]
async fn invoice_not_reserved_fail() {
    let (mut wallet, online) = sender().await;
    let asset_id = issue(&wallet, "TST", 1000);
    let (mut rcv, rcv_online) = sender().await;
    let rid = blind(&mut rcv, &rcv_online, 66, PROXY_URL).await;
    let exp = default_send_expiration();
    let with = |edit: fn(&mut Recipient)| {
        let mut rcpt = recipient(&rid, 66, None, PROXY_URL);
        edit(&mut rcpt);
        HashMap::from([(asset_id.clone(), vec![rcpt])])
    };

    // invalid recipients
    for map in [HashMap::new(), HashMap::from([(asset_id.clone(), vec![])])] {
        assert!(matches!(
            begin_dry(&mut wallet, &online, map, exp).await,
            Err(Error::InvalidRecipientMap)
        ));
    }
    let map = with(|r| r.public_key = Some("not hex".to_string()));
    assert!(matches!(
        begin_dry(&mut wallet, &online, map, exp).await,
        Err(Error::InvalidPubkey { .. })
    ));
    let map = with(|r| r.expiration_timestamp = None);
    assert!(matches!(
        begin_dry(&mut wallet, &online, map, exp).await,
        Err(Error::InvalidRecipientData { details }) if details == "missing invoice expiration"
    ));
    let map = with(|r| r.expiration_timestamp = Some(1));
    assert!(matches!(
        begin_dry(&mut wallet, &online, map, exp).await,
        Err(Error::InvoiceExpired)
    ));
    // the checks that need no network come before any proxy call
    let map = with(|r| {
        r.transport_endpoints = vec![DOWN.to_string()];
        r.expiration_timestamp = Some(default_send_expiration() + 100);
    });
    assert!(matches!(
        begin_dry(&mut wallet, &online, map, exp).await,
        Err(Error::InvalidExpiration)
    ));

    // an invoice with another pubkey was never reserved on the proxy
    let map = with(|r| {
        r.public_key =
            Some("0738ae88b5bfc7f915b809937573aa51d3bf00cce2edb5795b99f682d4065f07".to_string())
    });
    assert!(matches!(
        begin_dry(&mut wallet, &online, map, exp).await,
        Err(Error::InvoiceNotReserved)
    ));

    // the invoice is full
    rpc_hook(
        PROXY_URL,
        "invoice.check",
        "for (const k in res.result) res.result[k].status = 'full'; return res;",
    );
    let res = begin_dry(&mut wallet, &online, with(|_| {}), exp).await;
    clear_rpc_hooks();
    assert!(matches!(res, Err(Error::InvoiceQuotaExceeded)));
}

#[wasm_bindgen_test]
async fn proxy_auth() {
    let (wd, keys) = test_wallet_data(vec![AssetSchema::Nia], WitnessVersion::Taproot);
    let mut wallet = Wallet::new(wd, keys).await.unwrap();
    let endpoint = transport_endpoint(PROXY_AUTH_URL);
    let mut options = go_online_options(false);
    let online = wallet.go_online(options.clone()).await.unwrap();

    // no key
    fund_and_sync(&mut wallet, &online, "1.0").await;
    create_utxos(&mut wallet, &online, true, Some(2), None).await;
    let res = wallet
        .blind_receive(
            Some(online.clone()),
            None,
            Assignment::Any,
            ReceiveAmountPolicy::Whatever,
            default_rcv_expiration(),
            vec![endpoint.clone()],
            1,
            None,
            None,
        )
        .await;
    assert!(res.is_err());

    // wrong key
    options
        .proxy_auth_keys
        .insert(endpoint.clone(), "11".repeat(32));
    let online = wallet.go_online(options.clone()).await.unwrap();
    let res = wallet
        .blind_receive(
            Some(online.clone()),
            None,
            Assignment::Any,
            ReceiveAmountPolicy::Whatever,
            default_rcv_expiration(),
            vec![endpoint.clone()],
            1,
            None,
            None,
        )
        .await;
    assert!(matches!(res, Err(Error::InvalidProxyAuthSignature)));

    // right key
    options
        .proxy_auth_keys
        .insert(endpoint.clone(), PROXY_AUTH_SEED.to_string());
    let online = wallet.go_online(options).await.unwrap();
    wallet
        .blind_receive(
            Some(online),
            None,
            Assignment::Any,
            ReceiveAmountPolicy::Whatever,
            default_rcv_expiration(),
            vec![endpoint.clone()],
            1,
            None,
            None,
        )
        .await
        .unwrap();

    // the sender signs ack.prepare on its own proxy
    let (mut payer, payer_online) = sender().await;
    let asset_id = issue(&payer, "TST", 1000);
    let (mut rcv, rcv_online) = sender().await;
    let rid = blind(&mut rcv, &rcv_online, 66, PROXY_URL).await;
    let map = HashMap::from([(asset_id, vec![recipient(&rid, 66, None, PROXY_URL)])]);
    let res = payer
        .send_begin(
            payer_online.clone(),
            map,
            false,
            1,
            1,
            default_send_expiration(),
            Some(endpoint.clone()),
            None,
            false,
        )
        .await
        .unwrap();
    let signed = payer.sign_psbt(res.psbt, None).unwrap();
    // no key
    assert!(matches!(
        end(&mut payer, &payer_online, &signed).await,
        Err(Error::Proxy { .. })
    ));
    // wrong key
    let mut options = go_online_options(false);
    options
        .proxy_auth_keys
        .insert(endpoint.clone(), "11".repeat(32));
    let payer_online = payer.go_online(options.clone()).await.unwrap();
    assert!(matches!(
        end(&mut payer, &payer_online, &signed).await,
        Err(Error::InvalidProxyAuthSignature)
    ));
    // right key
    options
        .proxy_auth_keys
        .insert(endpoint, PROXY_AUTH_SEED.to_string());
    let payer_online = payer.go_online(options).await.unwrap();
    let txid = end(&mut payer, &payer_online, &signed).await.unwrap().0;
    assert_eq!(
        sends(&payer, &txid)[0].status,
        TransferStatus::WaitingCounterparty
    );
}

#[wasm_bindgen_test]
async fn recipient_nacks_short_retention_grace() {
    let (mut wallet, online, mut rcv, rcv_online, _, rid, signed, _) = pending_send().await;
    let txid = end(&mut wallet, &online, &signed).await.unwrap().0;
    rpc_hook(
        PROXY_URL,
        "server.info",
        "res.result.retention_grace_secs = '10'; return res;",
    );
    refresh(&mut rcv, &rcv_online).await;
    clear_rpc_hooks();
    assert_eq!(transfer_of(&rcv, &rid).status, TransferStatus::Failed);
    refresh(&mut wallet, &online).await;
    assert_eq!(sends(&wallet, &txid)[0].status, TransferStatus::Failed);
}

#[wasm_bindgen_test]
async fn proxy_draining() {
    let (mut wallet, online) = sender().await;
    rpc_hook(
        PROXY_URL,
        "invoice.prepare",
        "res.error = { code: -115, message: 'draining' }; delete res.result; return res;",
    );
    let res = blind_rcv(
        &mut wallet,
        &online,
        None,
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await;
    clear_rpc_hooks();
    assert!(matches!(res, Err(Error::ProxyDraining)));

    let draining =
        "res.error = { code: -115, message: 'draining' }; delete res.result; return res;";
    let asset_id = issue(&wallet, "TST", 1000);
    let (mut rcv, rcv_online) = sender().await;

    // the only recipient proxy drains
    let rid = blind(&mut rcv, &rcv_online, 10, PROXY_URL).await;
    let map = HashMap::from([(asset_id.clone(), vec![recipient(&rid, 10, None, PROXY_URL)])]);
    let (_, signed, _) = begin(&mut wallet, &online, map, false, false).await;
    rpc_hook(PROXY_URL, "consignment.post", draining);
    let res = end(&mut wallet, &online, &signed).await;
    clear_rpc_hooks();
    assert!(matches!(res, Err(Error::ProxyDraining)));

    // the sender proxy drains
    let (mut wallet, online) = sender().await;
    let asset_id = issue(&wallet, "TST", 1000);
    let rid = blind(&mut rcv, &rcv_online, 10, PROXY_URL).await;
    let map = HashMap::from([(asset_id, vec![recipient(&rid, 10, None, PROXY_URL)])]);
    let (_, signed, _) = begin(&mut wallet, &online, map, false, false).await;
    rpc_hook(PROXY_URL, "ack.prepare", draining);
    let res = end(&mut wallet, &online, &signed).await;
    clear_rpc_hooks();
    assert!(matches!(res, Err(Error::ProxyDraining)));
}

#[wasm_bindgen_test]
async fn p2wpkh_send_receive_nia() {
    let (mut wallet, online) = sender_as(WitnessVersion::SegWitV0).await;
    let asset_id = issue(&wallet, "TST", 1000);
    let (mut rcv, rcv_online) = sender_as(WitnessVersion::SegWitV0).await;
    let b = blind(&mut rcv, &rcv_online, 40, PROXY_URL).await;
    let w = witness_rcv(
        &mut rcv,
        &rcv_online,
        None,
        Assignment::Fungible(26),
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap()
    .recipient_id;
    let map = HashMap::from([(
        asset_id.clone(),
        vec![
            recipient(&b, 40, None, PROXY_URL),
            recipient(&w, 26, Some(1000), PROXY_URL),
        ],
    )]);
    let (_, signed, _) = begin(&mut wallet, &online, map, false, false).await;
    end(&mut wallet, &online, &signed).await.unwrap();

    refresh(&mut rcv, &rcv_online).await;
    refresh(&mut wallet, &online).await;
    let ids = [b, w];
    settle(&mut rcv, &rcv_online, &ids).await;
    settle(&mut wallet, &online, &ids).await;
    assert_eq!(balance(&rcv, &asset_id), 66);
    assert_eq!(balance(&wallet, &asset_id), 934);
}

#[wasm_bindgen_test]
async fn cross_type_p2tr_to_p2wpkh() {
    let (mut wallet, online) = sender().await;
    let asset_id = issue(&wallet, "TST", 1000);
    let (mut rcv, rcv_online) = sender_as(WitnessVersion::SegWitV0).await;

    // P2TR to P2WPKH
    let rid = blind(&mut rcv, &rcv_online, 66, PROXY_URL).await;
    let map = HashMap::from([(asset_id.clone(), vec![recipient(&rid, 66, None, PROXY_URL)])]);
    let (_, signed, _) = begin(&mut wallet, &online, map, false, false).await;
    end(&mut wallet, &online, &signed).await.unwrap();
    refresh(&mut rcv, &rcv_online).await;
    refresh(&mut wallet, &online).await;
    settle(&mut rcv, &rcv_online, &[rid.clone()]).await;
    settle(&mut wallet, &online, &[rid]).await;
    assert_eq!(balance(&wallet, &asset_id), 934);
    assert_eq!(balance(&rcv, &asset_id), 66);

    // P2WPKH back to P2TR
    let rid = blind(&mut wallet, &online, 10, PROXY_URL).await;
    let map = HashMap::from([(asset_id.clone(), vec![recipient(&rid, 10, None, PROXY_URL)])]);
    let (_, signed, _) = begin(&mut rcv, &rcv_online, map, false, false).await;
    end(&mut rcv, &rcv_online, &signed).await.unwrap();
    refresh(&mut wallet, &online).await;
    refresh(&mut rcv, &rcv_online).await;
    settle(&mut wallet, &online, &[rid.clone()]).await;
    settle(&mut rcv, &rcv_online, &[rid]).await;
    assert_eq!(balance(&wallet, &asset_id), 944);
    assert_eq!(balance(&rcv, &asset_id), 56);
}

fn status_of_send(wallet: &Wallet, txid: &str) -> TransferStatus {
    sends(wallet, txid)[0].status.clone()
}

// the last ACK releases the TX, and the sender broadcasts it only when every recipient has ACKed
#[wasm_bindgen_test]
async fn ack() {
    let (mut wallet, online) = sender().await;
    let (mut rcv_1, online_1) = sender().await;
    let (mut rcv_2, online_2) = sender().await;
    let asset_id = issue(&wallet, "TST", 1000);
    let rid_1 = blind(&mut rcv_1, &online_1, 66, PROXY_URL).await;
    let rid_2 = blind(&mut rcv_2, &online_2, 66, PROXY_URL).await;
    let map = HashMap::from([(
        asset_id,
        vec![
            recipient(&rid_1, 66, None, PROXY_URL),
            recipient(&rid_2, 66, None, PROXY_URL),
        ],
    )]);
    let (_, signed, txid) = begin(&mut wallet, &online, map, false, false).await;
    end(&mut wallet, &online, &signed).await.unwrap();

    // no block is mined until the intermediate statuses are checked
    let waiting = TransferStatus::WaitingCounterparty;
    assert_eq!(transfer_of(&rcv_1, &rid_1).status, waiting);
    assert_eq!(transfer_of(&rcv_2, &rid_2).status, waiting);
    assert_eq!(status_of_send(&wallet, &txid), waiting);

    // the ACK of recipient 1 does not release the TX
    refresh(&mut rcv_1, &online_1).await;
    assert_eq!(
        transfer_of(&rcv_1, &rid_1).status,
        TransferStatus::WaitingBroadcast
    );
    refresh(&mut wallet, &online).await;
    assert_eq!(status_of_send(&wallet, &txid), waiting);

    // the last ACK releases it, and recipient 2 broadcasts it
    refresh(&mut rcv_2, &online_2).await;
    assert_eq!(
        transfer_of(&rcv_2, &rid_2).status,
        TransferStatus::WaitingConfirmations
    );
    refresh(&mut rcv_1, &online_1).await;
    assert_eq!(
        transfer_of(&rcv_1, &rid_1).status,
        TransferStatus::WaitingConfirmations
    );
    refresh(&mut wallet, &online).await;
    assert_eq!(
        status_of_send(&wallet, &txid),
        TransferStatus::WaitingConfirmations
    );
}

// the receive ignores a release of another TX and waits for its own
#[wasm_bindgen_test]
async fn recipient_ignores_a_release_of_another_tx() {
    clear_rpc_hooks();
    let (mut wallet, online) = sender().await;
    let (mut rcv, rcv_online) = sender().await;
    let (_, rid_a, signed_a, _) =
        begin_send_to(&mut wallet, &online, &mut rcv, &rcv_online, None).await;
    end(&mut wallet, &online, &signed_a).await.unwrap();
    let (_, rid_b, signed_b, _) =
        begin_send_to(&mut wallet, &online, &mut rcv, &rcv_online, None).await;
    end(&mut wallet, &online, &signed_b).await.unwrap();

    // the proxy answers every ACK with the first released TX
    rpc_hook(
        PROXY_URL,
        "ack.post",
        "const r = res.result; \
         if (r && r.signed_tx) { \
           const f = this.first; \
           if (!f) this.first = { t: r.signed_tx, h: r.signed_tx_hash, p: r.sender_pk }; \
           else if (r.signed_tx !== f.t) { r.signed_tx = f.t; r.signed_tx_hash = f.h; r.sender_pk = f.p; } \
         } \
         return res;",
    );
    let res = rcv
        .refresh(rcv_online.clone(), None, vec![], false)
        .await
        .unwrap();
    assert!(res.values().all(|r| r.failure.is_none()), "{res:?}");
    let mut statuses = [&rid_a, &rid_b].map(|rid| transfer_of(&rcv, rid).status);
    statuses.sort_unstable();
    assert_eq!(
        statuses,
        [
            TransferStatus::WaitingConfirmations,
            TransferStatus::WaitingBroadcast
        ]
    );

    clear_rpc_hooks();
    refresh(&mut rcv, &rcv_online).await;
    for rid in [&rid_a, &rid_b] {
        assert_eq!(
            transfer_of(&rcv, rid).status,
            TransferStatus::WaitingConfirmations
        );
    }
}

// a send at fee rate 1 pays the minimum fee
#[wasm_bindgen_test]
async fn min_fee_rate() {
    let (mut wallet, online) = sender().await;
    let (mut rcv, rcv_online) = new_wallet().await;
    let asset_id = issue(&wallet, "TST", 1000);
    let mut recipients = vec![];
    for _ in 0..5 {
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
        recipients.push(recipient_for(&data, 66, 698));
    }
    let map = HashMap::from([(asset_id, recipients)]);

    // five witness outputs pay 510 sats at fee rate 1
    let (_, signed, txid) = begin(&mut wallet, &online, map, false, false).await;
    let fee = Psbt::from_str(&signed).unwrap().fee().unwrap().to_sat();
    assert_eq!(fee, 510);
    end(&mut wallet, &online, &signed).await.unwrap();
    assert!(!txid.is_empty());
    // the last ACK releases the TX and the other receives get it from WaitingBroadcast: a refused
    // broadcast fails none of them
    reject_broadcasts("min relay fee not met");
    for _ in 0..2 {
        let res = rcv
            .refresh(rcv_online.clone(), None, vec![], false)
            .await
            .unwrap();
        assert!(res.values().all(|r| r.failure.is_none()), "{res:?}");
    }
    clear_rpc_hooks();
    let receives: Vec<_> = rcv
        .list_transfers(AssetFilter::AnyOrNone, TransferScope::All)
        .unwrap()
        .into_iter()
        .filter(|t| t.kind == TransferKind::ReceiveWitness)
        .collect();
    assert_eq!(receives.len(), 5);
    assert!(
        receives
            .iter()
            .all(|t| t.status == TransferStatus::WaitingConfirmations)
    );
    refresh(&mut wallet, &online).await;
    assert_eq!(
        status_of_send(&wallet, &txid),
        TransferStatus::WaitingConfirmations
    );
}

// The proxy stores each consignment it gets, then answers the post with the error `code`.
fn store_then_fail_posts(code: i64) {
    rpc_hook(
        PROXY_URL,
        "consignment.post",
        &format!(
            "res.error = {{ code: {code}, message: 'error' }}; delete res.result; return res;"
        ),
    );
}

async fn send_now(
    wallet: &mut Wallet,
    online: &Online,
    map: HashMap<String, Vec<Recipient>>,
    donation: bool,
) -> Result<String, Error> {
    wallet
        .send(
            online.clone(),
            map,
            donation,
            1,
            1,
            default_send_expiration(),
            Some(transport_endpoint(PROXY_URL)),
        )
        .await
        .map(|r| r.txid)
}

// The outpoint that holds an allocation of the asset.
async fn asset_outpoint(wallet: &mut Wallet, asset_id: &str) -> Outpoint {
    wallet
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .into_iter()
        .find(|u| {
            u.rgb_allocations
                .iter()
                .any(|a| a.asset_id.as_deref() == Some(asset_id))
        })
        .unwrap()
        .utxo
        .outpoint
}

async fn send_post_error_revoked_impl(code: i64, error: Error) {
    let (mut wallet, online) = sender().await;
    let asset_id = issue(&wallet, "TST", 1000);
    let outpoint = asset_outpoint(&mut wallet, &asset_id).await;
    let (mut rcv, rcv_online) = sender().await;
    let rid = blind(&mut rcv, &rcv_online, 66, PROXY_URL).await;
    let map = HashMap::from([(asset_id.clone(), vec![recipient(&rid, 66, None, PROXY_URL)])]);

    // the sender proxy revokes the signed TX, so the send fails and leaves nothing
    let (_, signed, txid) = begin(&mut wallet, &online, map, false, true).await;
    store_then_fail_posts(code);
    let res = end(&mut wallet, &online, &signed).await;
    clear_rpc_hooks();
    assert_eq!(res, Err(error));

    // the operation can no longer complete: ending it again tells that it was cancelled
    assert_eq!(
        end(&mut wallet, &online, &signed).await,
        Err(Error::SendCancelled)
    );
    assert!(sends(&wallet, &txid).is_empty());

    // the recipient gets the consignment and ACKs, but cannot get the signed TX
    for _ in 0..2 {
        refresh(&mut rcv, &rcv_online).await;
        assert_eq!(
            transfer_of(&rcv, &rid).status,
            TransferStatus::WaitingBroadcast
        );
    }
    assert!(!outpoint_spent(&outpoint).await);
    assert_eq!(
        wallet.get_asset_balance(asset_id).unwrap(),
        Balance {
            settled: 1000,
            future: 1000,
            spendable: 1000,
        }
    );
}

#[wasm_bindgen_test]
async fn send_post_error_revoked() {
    send_post_error_revoked_impl(-32000, Error::NoValidTransportEndpoint).await;
}

// the refusal is not trusted: the signed TX is revoked before the send fails
#[wasm_bindgen_test]
async fn send_post_error_refused_but_stored() {
    send_post_error_revoked_impl(-111, Error::InvoiceExpired).await;
}

#[wasm_bindgen_test]
async fn send_post_error_unreachable_revoked() {
    let (mut wallet, online) = sender().await;
    let asset_id = issue(&wallet, "TST", 1000);
    let outpoint = asset_outpoint(&mut wallet, &asset_id).await;
    let (mut rcv, rcv_online) = sender().await;
    let rid = blind(&mut rcv, &rcv_online, 66, PROXY_URL).await;
    let map = HashMap::from([(asset_id.clone(), vec![recipient(&rid, 66, None, PROXY_URL)])]);

    // the recipient proxy is unreachable: the end revokes the signed TX, then fails
    let (_, signed, txid) = begin(&mut wallet, &online, map.clone(), false, true).await;
    rpc_fail(PROXY_URL, "consignment.post");
    let res = end(&mut wallet, &online, &signed).await;
    clear_rpc_hooks();
    assert!(matches!(res, Err(Error::Proxy { .. })));

    // the send is cancelled and leaves nothing
    assert_eq!(
        end(&mut wallet, &online, &signed).await,
        Err(Error::SendCancelled)
    );
    assert_eq!(rpc_count("ack.prepare"), 0);
    assert!(sends(&wallet, &txid).is_empty());
    assert!(!outpoint_spent(&outpoint).await);
    assert_eq!(
        wallet.get_asset_balance(asset_id.clone()).unwrap(),
        Balance {
            settled: 1000,
            future: 1000,
            spendable: 1000,
        }
    );

    // the invoice is unused: a new send completes
    send_now(&mut wallet, &online, map, false).await.unwrap();
    refresh(&mut rcv, &rcv_online).await;
    settle(&mut rcv, &rcv_online, &[rid.clone()]).await;
    settle(&mut wallet, &online, &[rid]).await;
    assert_eq!(balance(&wallet, &asset_id), 934);
    assert_eq!(balance(&rcv, &asset_id), 66);
}

#[wasm_bindgen_test]
async fn send_post_error_not_revoked() {
    let (mut wallet, online) = sender().await;
    let asset_id = issue(&wallet, "TST", 1000);
    let (mut rcv, rcv_online) = sender().await;
    let rid = blind(&mut rcv, &rcv_online, 66, PROXY_URL).await;
    let map = HashMap::from([(asset_id.clone(), vec![recipient(&rid, 66, None, PROXY_URL)])]);

    // the sender proxy cannot revoke the signed TX, so the send is saved
    store_then_fail_posts(-32000);
    rpc_fail(PROXY_URL, "ack.clean");
    let res = send_now(&mut wallet, &online, map, false).await;
    clear_rpc_hooks();
    let txid = res.unwrap();
    assert_eq!(
        sends(&wallet, &txid)[0].status,
        TransferStatus::WaitingCounterparty
    );

    // the recipient ACKs, gets the TX and broadcasts it, the sender tracks it and its change
    refresh(&mut rcv, &rcv_online).await;
    assert_eq!(
        transfer_of(&rcv, &rid).status,
        TransferStatus::WaitingConfirmations
    );
    settle(&mut rcv, &rcv_online, &[rid.clone()]).await;
    settle(&mut wallet, &online, &[rid]).await;
    assert_eq!(
        wallet.get_asset_balance(asset_id.clone()).unwrap(),
        Balance {
            settled: 934,
            future: 934,
            spendable: 934,
        }
    );
    assert_eq!(balance(&rcv, &asset_id), 66);
}

async fn send_post_error_donation_impl(code: i64) {
    let (mut wallet, online) = sender().await;
    let asset_id = issue(&wallet, "TST", 1000);
    let (mut rcv, rcv_online) = sender().await;
    let rid = blind(&mut rcv, &rcv_online, 66, PROXY_URL).await;
    let map = HashMap::from([(asset_id.clone(), vec![recipient(&rid, 66, None, PROXY_URL)])]);

    // the consignment carries the signed TX, so the donation is saved and broadcast
    store_then_fail_posts(code);
    let res = send_now(&mut wallet, &online, map, true).await;
    clear_rpc_hooks();
    let txid = res.unwrap();
    assert_eq!(
        sends(&wallet, &txid)[0].status,
        TransferStatus::WaitingConfirmations
    );

    refresh(&mut rcv, &rcv_online).await;
    settle(&mut rcv, &rcv_online, &[rid.clone()]).await;
    settle(&mut wallet, &online, &[rid]).await;
    assert_eq!(balance(&wallet, &asset_id), 934);
    assert_eq!(balance(&rcv, &asset_id), 66);
}

#[wasm_bindgen_test]
async fn send_post_error_donation() {
    send_post_error_donation_impl(-32000).await;
}

#[wasm_bindgen_test]
async fn send_post_error_donation_refused_but_stored() {
    send_post_error_donation_impl(-111).await;
}

#[wasm_bindgen_test]
async fn send_post_error_not_revoked_batch() {
    let (mut wallet, online) = sender().await;
    let asset_id = issue(&wallet, "TST", 1000);
    let outpoint = asset_outpoint(&mut wallet, &asset_id).await;
    let (mut rcv1, rcv1_online) = sender().await;
    let (mut rcv2, rcv2_online) = sender().await;
    let rid1 = blind(&mut rcv1, &rcv1_online, 66, PROXY_URL).await;
    let rid2 = blind(&mut rcv2, &rcv2_online, 66, PROXY_B_URL).await;
    let map = HashMap::from([(
        asset_id,
        vec![
            recipient(&rid1, 66, None, PROXY_URL),
            recipient(&rid2, 66, None, PROXY_B_URL),
        ],
    )]);

    // the 1st recipient has its consignment; the sender proxy cannot revoke the signed TX,
    // so the send is saved
    rpc_fail(PROXY_B_URL, "consignment.post");
    rpc_fail(PROXY_URL, "ack.clean");
    let res = send_now(&mut wallet, &online, map, false).await;
    clear_rpc_hooks();
    let txid = res.unwrap();

    // the signed TX is not released without the ACK of the 2nd recipient, which has no
    // consignment
    refresh(&mut rcv1, &rcv1_online).await;
    assert_eq!(
        transfer_of(&rcv1, &rid1).status,
        TransferStatus::WaitingBroadcast
    );
    refresh(&mut rcv2, &rcv2_online).await;
    assert_eq!(
        transfer_of(&rcv2, &rid2).status,
        TransferStatus::WaitingCounterparty
    );
    refresh(&mut rcv1, &rcv1_online).await;
    assert_eq!(
        transfer_of(&rcv1, &rid1).status,
        TransferStatus::WaitingBroadcast
    );

    // the TX is not broadcast, and the sender keeps track of the send
    refresh(&mut wallet, &online).await;
    let sent = sends(&wallet, &txid);
    let mut ids: Vec<_> = sent
        .iter()
        .filter_map(|t| t.recipient_id.as_deref())
        .collect();
    ids.sort();
    let mut expected = vec![rid1.as_str(), rid2.as_str()];
    expected.sort();
    assert_eq!(ids, expected);
    assert!(
        sent.iter()
            .all(|t| t.status == TransferStatus::WaitingCounterparty)
    );
    assert!(!outpoint_spent(&outpoint).await);
}

async fn oob_begin(
    wallet: &mut Wallet,
    online: &Online,
    map: HashMap<String, Vec<Recipient>>,
    endpoint: Option<&str>,
    dry_run: bool,
) -> Result<SendBeginResult, Error> {
    let exp = default_send_expiration();
    let endpoint = endpoint.map(str::to_string);
    let online = online.clone();
    wallet
        .send_begin(online, map, false, 1, 1, exp, endpoint, None, dry_run)
        .await
}

// An out-of-band send needs no proxy: the sender hands over the consignment and records the ACKs.
#[wasm_bindgen_test]
async fn out_of_band_send_ack_and_consignment() {
    let (mut s, s_on) = sender().await;
    let asset_id = issue(&s, "OOB", 1000);
    let (mut r, _) = sender().await;
    let mut r_on;
    let exp = default_rcv_expiration();
    let any = || Assignment::Any;
    let w = ReceiveAmountPolicy::Whatever;
    // the blind receive needs two confirmations
    let blind = r.blind_receive(None, None, any(), w, exp, vec![], 2, None, None);
    let blind = blind.await.unwrap();
    let witness = r.witness_receive(None, None, any(), w, exp, vec![], 1, None, None, None);
    let witness = witness.await.unwrap();
    let unpaid = r.blind_receive(None, None, any(), w, exp, vec![], 1, None, None);
    let unpaid = unpaid.await.unwrap();
    // a malformed key and a past expiry are ignored
    let blind_recipient = Recipient {
        recipient_id: blind.recipient_id.clone(),
        witness_data: None,
        assignment: Assignment::Fungible(100),
        transport_endpoints: vec![],
        public_key: Some("zz".to_string()),
        encryption: Encryption::Required,
        expiration_timestamp: Some(1),
    };
    let witness_recipient = Recipient {
        recipient_id: witness.recipient_id.clone(),
        witness_data: Some(WitnessData {
            amount_sat: 1000,
            blinding: Some(7777),
        }),
        assignment: Assignment::Fungible(200),
        transport_endpoints: vec![],
        public_key: None,
        encryption: Encryption::Required,
        expiration_timestamp: None,
    };
    let proxy_recipient = |blinding| Recipient {
        transport_endpoints: vec![transport_endpoint(PROXY_URL)],
        public_key: Some(witness.public_key.clone()),
        expiration_timestamp: Some(exp),
        witness_data: Some(WitnessData {
            amount_sat: 1000,
            blinding,
        }),
        ..witness_recipient.clone()
    };
    let map = |recipients: Vec<Recipient>| HashMap::from([(asset_id.clone(), recipients)]);
    let oob = || map(vec![blind_recipient.clone(), witness_recipient.clone()]);

    let res = oob_begin(
        &mut s,
        &s_on,
        map(vec![proxy_recipient(Some(1))]),
        Some(&transport_endpoint(PROXY_URL)),
        true,
    )
    .await;
    assert!(matches!(res, Err(Error::InvalidRecipientData { details })
        if details == "cannot provide a blinding for a witness recipient with transport endpoints"));
    let res = oob_begin(&mut s, &s_on, oob(), Some("not an endpoint"), true).await;
    assert!(
        matches!(res, Err(Error::InvalidTransportEndpoint { .. })),
        "{res:?}"
    );
    let mixed = map(vec![blind_recipient.clone(), proxy_recipient(None)]);
    let res = oob_begin(
        &mut s,
        &s_on,
        mixed,
        Some(&transport_endpoint(PROXY_URL)),
        true,
    )
    .await;
    assert!(
        matches!(res, Err(Error::InvalidTransportEndpoints { details })
        if details == "proxy and out-of-band recipients cannot be mixed in the same transfer")
    );

    // a dry run keeps the consignment and stores no transfer
    let dry = oob_begin(&mut s, &s_on, oob(), None, true).await.unwrap();
    let signed = s.sign_psbt(dry.psbt, None).unwrap();
    s.create_consignments(signed.clone()).await.unwrap();
    let dry_txid = txid_of(&signed);
    assert!(s.get_send_consignment(&asset_id, &dry_txid).is_some());
    assert!(sends(&s, &dry_txid).is_empty());
    assert_eq!(s.get_send_consignment(&asset_id, &"00".repeat(32)), None);

    spy_rpc();
    clear_rpc_hooks();
    let begin = oob_begin(&mut s, &s_on, oob(), None, false).await.unwrap();
    let signed = s.sign_psbt(begin.psbt, None).unwrap();
    let sent = s.send_end(s_on.clone(), signed).await.unwrap();
    assert_eq!(rpc_total(), 0);
    let transfers = sends(&s, &sent.txid);
    assert_eq!(transfers.len(), 2);
    for t in &transfers {
        assert_eq!(t.status, TransferStatus::WaitingCounterparty);
        assert!(t.transport_endpoints.is_empty());
        assert_eq!(t.sender_transport_endpoint, None);
    }
    let bytes = s.get_send_consignment(&asset_id, &sent.txid).unwrap();
    assert_eq!(
        s.get_consignment(transfers[0].idx).unwrap(),
        Some(bytes.clone())
    );
    let (saved, _) = saved_wallet(&s).await;
    assert_eq!(
        saved.get_send_consignment(&asset_id, &sent.txid),
        Some(bytes.clone())
    );
    assert_eq!(
        saved.get_consignment(transfers[0].idx).unwrap(),
        Some(bytes.clone())
    );
    drop(saved);
    // the witness seal keeps the blinding of the sender
    let inspection = inspect_consignment(&bytes, BundleFilter::Terminals).unwrap();
    let blindings: Vec<Option<u64>> = inspection
        .witnesses
        .iter()
        .flat_map(|w| &w.operations)
        .flat_map(|o| &o.transitions)
        .flat_map(|t| &t.outputs)
        .filter(|o| o.vout.is_some())
        .map(|o| o.blinding)
        .collect();
    assert!(blindings.contains(&Some(7777)), "{blindings:?}");

    // a reload while waiting for the consignment changes nothing
    (r, r_on) = saved_wallet(&r).await;
    clear_rpc_hooks();
    let res = r.refresh(r_on.clone(), None, vec![], false).await.unwrap();
    assert!(
        res.values()
            .all(|t| t.updated_status.is_none() && t.failure.is_none())
    );
    for rcv in [&blind, &witness, &unpaid] {
        let status = transfer_at(&r, rcv.batch_transfer_idx).status;
        assert_eq!(status, TransferStatus::WaitingCounterparty);
    }
    assert_eq!(rpc_total(), 0);

    // the receiver matches the bytes to both paid receives
    r.backup("pw").unwrap();
    assert!(!r.backup_info().unwrap());
    clear_rpc_hooks();
    let provided = r
        .provide_out_of_band_consignment(r_on.clone(), &bytes, vec![])
        .await
        .unwrap();
    assert_eq!(provided.len(), 2);
    for idx in [blind.batch_transfer_idx, witness.batch_transfer_idx] {
        assert_eq!(
            provided[&idx].updated_status,
            Some(TransferStatus::WaitingBroadcast)
        );
        assert!(provided[&idx].failure.is_none());
    }
    assert!(r.backup_info().unwrap());
    let unpaid_status = transfer_at(&r, unpaid.batch_transfer_idx).status;
    assert_eq!(unpaid_status, TransferStatus::WaitingCounterparty);
    assert_eq!(rpc_total(), 0);
    let res = r.provide_out_of_band_consignment(r_on.clone(), &bytes, vec![]);
    assert!(
        matches!(res.await, Err(Error::CannotProvideOutOfBandConsignment { details })
        if details == "no pending receive transfer matches the provided consignment")
    );
    let res = r.provide_out_of_band_consignment(r_on.clone(), &[1, 2, 3], vec![]);
    assert_eq!(res.await, Err(Error::InvalidConsignment));

    // a reload before the broadcast changes nothing
    (r, r_on) = saved_wallet(&r).await;
    clear_rpc_hooks();
    let res = r.refresh(r_on.clone(), None, vec![], false).await.unwrap();
    assert!(
        res.values()
            .all(|t| t.updated_status.is_none() && t.failure.is_none())
    );
    for rcv in [&blind, &witness] {
        let status = transfer_at(&r, rcv.batch_transfer_idx).status;
        assert_eq!(status, TransferStatus::WaitingBroadcast);
    }
    assert_eq!(rpc_total(), 0);

    // the sender records the ACKs and broadcasts at the last one
    let ack_err = |details: &str| {
        Err(Error::CannotProvideOutOfBandAck {
            details: details.to_string(),
        })
    };
    let res = s
        .provide_out_of_band_ack(s_on.clone(), "unknown".to_string())
        .await;
    assert_eq!(
        res.map(|_| ()),
        ack_err("no transfer found for the provided recipient ID")
    );
    let res = r.provide_out_of_band_ack(r_on.clone(), unpaid.recipient_id.clone());
    assert_eq!(
        res.await.map(|_| ()),
        ack_err("only outgoing transfers can be ACKed")
    );
    s.backup("pw").unwrap();
    assert!(!s.backup_info().unwrap());
    clear_rpc_hooks();
    let ack = s.provide_out_of_band_ack(s_on.clone(), blind.recipient_id.clone());
    assert!(ack.await.unwrap().is_none());
    assert!(s.backup_info().unwrap());
    let status = sends(&s, &sent.txid)[0].status;
    assert_eq!(status, TransferStatus::WaitingCounterparty);
    let ack = s.provide_out_of_band_ack(s_on.clone(), witness.recipient_id.clone());
    let acked = ack.await.unwrap().unwrap();
    assert_eq!(acked.txid, sent.txid);
    assert_eq!(rpc_total(), 0);
    let res = s.provide_out_of_band_ack(s_on.clone(), witness.recipient_id.clone());
    assert_eq!(
        res.await.map(|_| ()),
        ack_err("only WaitingCounterparty transfers can be ACKed")
    );

    // the witness receive settles at one confirmation, the blind receive needs two
    mine_until_confirmed(&sent.txid).await;
    full_sync(&mut r, &r_on).await;
    clear_rpc_hooks();
    let res = r.refresh(r_on.clone(), None, vec![], false).await.unwrap();
    assert_eq!(
        res[&witness.batch_transfer_idx].updated_status,
        Some(TransferStatus::Settled)
    );
    assert_eq!(
        res[&blind.batch_transfer_idx].updated_status,
        Some(TransferStatus::WaitingConfirmations)
    );
    assert_eq!(rpc_total(), 0);
    mine_blocks(1).await;
    clear_rpc_hooks();
    let res = r.refresh(r_on.clone(), None, vec![], false).await.unwrap();
    assert_eq!(
        res[&blind.batch_transfer_idx].updated_status,
        Some(TransferStatus::Settled)
    );
    for id in [&blind.recipient_id, &witness.recipient_id] {
        assert_eq!(transfer_of(&r, id).status, TransferStatus::Settled);
    }
    assert_eq!(balance(&r, &asset_id), 300);
    assert_eq!(rpc_total(), 0);
}
