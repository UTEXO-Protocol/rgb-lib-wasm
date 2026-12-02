//! Persistence E2E tests: verify wallet state survives simulated page reloads.
//!
//! Each test simulates a browser reload by:
//! 1. Performing operations on a wallet
//! 2. Saving the wallet to IndexedDB, by flush or by the call itself
//! 3. Dropping the wallet
//! 4. Restoring through the production IndexedDB API
//! 5. Verifying state survived

use std::collections::HashMap;
use std::str::FromStr;
use wasm_bindgen_test::*;

wasm_bindgen_test_configure!(run_in_browser);

mod utils;

use rgb_lib_wasm::bitcoin::psbt::Psbt;
use rgb_lib_wasm::keys::{WitnessVersion, generate_keys};
use rgb_lib_wasm::wallet::{
    AssetFilter, Online, Recipient, SyncKeychain, SyncOptions, SyncStrategy, TransferScope, Wallet,
    WalletData, WitnessData,
};
use rgb_lib_wasm::{
    AssetSchema, Assignment, BitcoinNetwork, Encryption, Error, ReceiveAmountPolicy, TransferStatus,
};
use utils::*;

fn transport_endpoint() -> String {
    format!("rpc://{}", PROXY_URL.trim_start_matches("http://"))
}

async fn fund_and_sync(wallet: &mut Wallet, online: &rgb_lib_wasm::wallet::Online, amount: &str) {
    let addr = wallet.get_address().unwrap();
    fund_address(&addr, amount).await;
    wait_for_esplora_sync().await;
    full_sync(wallet, &online).await;
}

/// Simulate a browser page reload through the production restore API.
async fn simulate_reload(wallet: Wallet, wd: &WalletData) -> Wallet {
    let keys = wallet.get_keys();
    wallet.flush().await.unwrap();
    drop(wallet);
    Wallet::new(wd.clone(), keys).await.unwrap()
}

/// A wallet restored with a thin BDK state (no revealed SPKs) cannot recover its BTC balance
/// through a `FullSync`; a vanilla `FullScan` rebuilds it from the indexer.
#[wasm_bindgen_test]
async fn test_btc_balance_recovers_via_full_scan_after_thin_restore() {
    let unique = js_sys::Date::now().to_string();
    let keys = generate_keys(BitcoinNetwork::Regtest, WitnessVersion::Taproot);

    // Fund a vanilla address and confirm a non-zero BTC balance.
    let (wd1, sk1) = test_wallet_data(
        &keys,
        vec![AssetSchema::Nia],
        &format!("/tmp/fullscan-funded-{unique}"),
    );
    let mut funded = Wallet::new(wd1.clone(), sk1.clone()).await.unwrap();
    let funded_online = funded.go_online(go_online_options(false)).await.unwrap();
    let addr = funded.get_address().unwrap();
    fund_address(&addr, "1.0").await;
    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    full_sync(&mut funded, &funded_online).await;
    let funded_balance = funded.get_btc_balance(None, true).await.unwrap();
    assert!(funded_balance.vanilla.settled > 0);

    // Same keys, fresh BDK store (distinct data_dir): a thin state with no revealed SPKs.
    let (wd2, sk2) = test_wallet_data(
        &keys,
        vec![AssetSchema::Nia],
        &format!("/tmp/fullscan-thin-{unique}"),
    );
    let mut thin = Wallet::new(wd2, sk2).await.unwrap();
    // no scan: keep the thin state
    let online = thin.go_online(go_online_options(true)).await.unwrap();

    full_sync(&mut thin, &online).await;
    let after_incremental = thin.get_btc_balance(None, true).await.unwrap();
    assert_eq!(
        after_incremental.vanilla.settled, 0,
        "incremental sync cannot recover a thin BDK state"
    );

    let options = SyncOptions {
        keychain: SyncKeychain::Vanilla {
            lookback: INDEXER_SYNC_LOOKBACK,
        },
        strategy: SyncStrategy::FullScan,
    };
    thin.sync(online.clone(), options).await.unwrap();
    let after_full_scan = thin.get_btc_balance(None, true).await.unwrap();
    assert_eq!(
        after_full_scan.vanilla.settled, funded_balance.vanilla.settled,
        "full_scan recovers the BTC balance"
    );
    // full_scan saves the balance with no flush
    let (mut saved, _) = saved_wallet(&thin).await;
    assert_eq!(
        saved.get_btc_balance(None, true).await.unwrap(),
        after_full_scan
    );

    // go_online with the check on scans both keychains of a thin state
    create_utxos(&mut funded, &funded_online, 1).await;
    let funded_balance = funded.get_btc_balance(None, true).await.unwrap();
    assert!(funded_balance.vanilla.settled > 0 && funded_balance.colored.settled > 0);
    let (wd3, sk3) = test_wallet_data(
        &keys,
        vec![AssetSchema::Nia],
        &format!("/tmp/fullscan-checked-{unique}"),
    );
    let mut checked = Wallet::new(wd3, sk3).await.unwrap();
    checked.go_online(go_online_options(false)).await.unwrap();
    assert_eq!(
        checked.get_btc_balance(None, true).await.unwrap(),
        funded_balance
    );
}

/// Test: BDK wallet state (BTC balance) survives page reload.
/// Test: Issued RGB asset survives reload — list_assets, get_asset_balance,
///       get_asset_metadata, and send_begin all work after reload.
/// Test: Backup restore state persists to IndexedDB across reload.
/// Test: Signed PSBT survives reload during two-wallet send flow.
#[wasm_bindgen_test]
async fn test_persistence_across_reload() {
    // Generate keys once — reused across reloads (same wallet identity)
    let keys_a = generate_keys(BitcoinNetwork::Regtest, WitnessVersion::Taproot);
    let keys_b = generate_keys(BitcoinNetwork::Regtest, WitnessVersion::Taproot);
    let (wd_a, sk_a) = test_wallet_data(&keys_a, vec![AssetSchema::Nia], "/tmp/persist_a");
    let mut wallet = Wallet::new(wd_a.clone(), sk_a.clone()).await.unwrap();
    let online = wallet.go_online(go_online_options(false)).await.unwrap();

    // Fund, create UTXOs, and issue asset — all in one session
    fund_and_sync(&mut wallet, &online, "1.0").await;
    create_utxos(&mut wallet, &online, 7).await;

    let nia = wallet
        .issue_asset_nia(
            "PRST".to_string(),
            "Persist Token".to_string(),
            0,
            vec![1000],
        )
        .unwrap();
    assert_eq!(nia.balance.settled, 1000);
    let asset_id = nia.asset_id.clone();
    let btc_balance = wallet.get_btc_balance(None, true).await.unwrap();

    // Reload
    let mut wallet = simulate_reload(wallet, &wd_a).await;
    // No sync yet, so the balance comes from the BDK changeset only
    assert_eq!(
        wallet.get_btc_balance(None, true).await.unwrap(),
        btc_balance
    );
    let online = wallet.go_online(go_online_options(true)).await.unwrap();
    full_sync(&mut wallet, &online).await;

    // list_assets: asset should exist
    let assets = wallet.list_assets(vec![AssetSchema::Nia]).unwrap();
    let nia_list = assets.nia.unwrap();
    assert!(
        nia_list.iter().any(|a| a.asset_id == asset_id),
        "Issued asset should survive reload in list_assets"
    );

    // get_asset_balance: balance should match
    let balance = wallet.get_asset_balance(asset_id.clone()).unwrap();
    assert_eq!(balance.settled, 1000, "Asset balance should survive reload");

    // get_asset_metadata: metadata should be available
    let metadata = wallet.get_asset_metadata(asset_id.clone()).unwrap();
    assert_eq!(metadata.name, "Persist Token");
    assert_eq!(metadata.ticker, Some("PRST".to_string()));

    // send_begin: Stock should have the contract (this was Bug 2)
    let (wd_b, sk_b) = test_wallet_data(&keys_b, vec![AssetSchema::Nia], "/tmp/persist_b");
    let mut wallet_b = Wallet::new(wd_b, sk_b).await.unwrap();
    let online_b = wallet_b.go_online(go_online_options(false)).await.unwrap();
    fund_and_sync(&mut wallet_b, &online_b, "1.0").await;
    create_utxos(&mut wallet_b, &online_b, 5).await;

    let transport = transport_endpoint();
    let recv_b = witness_rcv(
        &mut wallet_b,
        &online_b,
        None,
        Assignment::Fungible(100),
        default_rcv_expiration(),
        vec![transport.clone()],
    )
    .await
    .unwrap();

    let recipient = Recipient {
        recipient_id: recv_b.recipient_id.clone(),
        witness_data: Some(WitnessData {
            amount_sat: 2000,
            blinding: None,
        }),
        assignment: Assignment::Fungible(100),
        transport_endpoints: vec![transport.clone()],
        public_key: Some(recv_b.public_key.clone()),
        encryption: Encryption::Required,
        expiration_timestamp: Some(recv_b.expiration_timestamp),
    };
    let mut recipient_map = HashMap::new();
    recipient_map.insert(asset_id.clone(), vec![recipient]);

    // send_begin must succeed — proves Stock has the contract after reload
    let unsigned_psbt = wallet
        .send_begin(
            online.clone(),
            recipient_map,
            false,
            1,
            1,
            default_send_expiration(),
            Some(transport.clone()),
            None,
            false,
        )
        .await
        .unwrap()
        .psbt;
    assert!(
        !unsigned_psbt.is_empty(),
        "send_begin should succeed after reload (Stock has contract)"
    );

    // Complete the send
    let signed_psbt = wallet.sign_psbt(unsigned_psbt, None).unwrap();
    let send_result = wallet.send_end(online.clone(), signed_psbt).await.unwrap();
    assert!(!send_result.txid.is_empty());

    // === Section 3: Signed PSBT survives reload during send ===
    // Reload wallet A after send_end but before refresh, with no flush
    drop(wallet);
    let mut wallet = Wallet::new(wd_a.clone(), sk_a.clone()).await.unwrap();
    let online = wallet.go_online(go_online_options(true)).await.unwrap();
    full_sync(&mut wallet, &online).await;
    full_sync(&mut wallet_b, &online_b).await;

    // Receiver refreshes: picks up consignment, ACKs
    let recv_refresh = wallet_b
        .refresh(online_b.clone(), None, vec![], false)
        .await
        .unwrap();
    for (idx, refreshed) in &recv_refresh {
        assert!(
            refreshed.failure.is_none(),
            "Receiver refresh failed for transfer {idx}: {:?}",
            refreshed.failure,
        );
    }

    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    full_sync(&mut wallet, &online).await;

    // Sender (reloaded) refreshes: sees ACK, broadcasts — needs signed PSBT from IDB
    let send_refresh = wallet
        .refresh(online.clone(), None, vec![], false)
        .await
        .unwrap();
    for (idx, refreshed) in &send_refresh {
        assert!(
            refreshed.failure.is_none(),
            "Sender refresh after reload failed for transfer {idx}: {:?}",
            refreshed.failure,
        );
    }

    // === Section 4: Backup restore persists to IndexedDB ===
    // Create a witness receive to add more state
    let _recv = witness_rcv(
        &mut wallet,
        &online,
        None,
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport.clone()],
    )
    .await
    .unwrap();

    // Backup
    let transfers = |w: &Wallet| {
        serde_json::to_value(
            w.list_transfers(AssetFilter::AnyOrNone, TransferScope::All)
                .unwrap(),
        )
        .unwrap()
    };
    let expected = transfers(&wallet);
    let btc_balance = wallet.get_btc_balance(None, true).await.unwrap();
    let asset_balance = wallet.get_asset_balance(asset_id.clone()).unwrap();
    let password = "persist_test_pw";
    let backup_bytes = wallet.backup(password).unwrap();
    assert!(!backup_bytes.is_empty());

    // Restore into an empty data directory, then load it as a page reload does
    let mut reloaded = restore_and_load(
        &backup_bytes,
        password,
        &format!("/tmp/persist_a_restored-{}", js_sys::Date::now()),
        &wallet.get_keys(),
    )
    .await;
    assert_eq!(transfers(&reloaded), expected);
    // No sync yet, so the balance comes from the BDK changeset only
    assert_eq!(
        reloaded.get_btc_balance(None, true).await.unwrap(),
        btc_balance
    );
    assert_eq!(
        reloaded.get_asset_balance(asset_id.clone()).unwrap(),
        asset_balance
    );

    let assets_after_reload = reloaded.list_assets(vec![AssetSchema::Nia]).unwrap();
    assert!(
        assets_after_reload
            .nia
            .unwrap()
            .iter()
            .any(|a| a.asset_id == asset_id),
        "Issued asset should survive reload after backup restore"
    );

    // the restored wallet sends, and settles the send, then issues
    let online_r = reloaded.go_online(go_online_options(true)).await.unwrap();
    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    full_sync(&mut reloaded, &online_r).await;
    reloaded
        .refresh(online_r.clone(), None, vec![], false)
        .await
        .unwrap();
    let before = reloaded.get_asset_balance(asset_id.clone()).unwrap();
    let recv_b = witness_rcv(
        &mut wallet_b,
        &online_b,
        None,
        Assignment::Fungible(50),
        default_rcv_expiration(),
        vec![transport.clone()],
    )
    .await
    .unwrap();
    let recipient = Recipient {
        recipient_id: recv_b.recipient_id.clone(),
        witness_data: Some(WitnessData {
            amount_sat: 2000,
            blinding: None,
        }),
        assignment: Assignment::Fungible(50),
        transport_endpoints: vec![transport.clone()],
        public_key: Some(recv_b.public_key.clone()),
        encryption: Encryption::Required,
        expiration_timestamp: Some(recv_b.expiration_timestamp),
    };
    let unsigned = reloaded
        .send_begin(
            online_r.clone(),
            HashMap::from([(asset_id.clone(), vec![recipient])]),
            false,
            1,
            1,
            default_send_expiration(),
            Some(transport.clone()),
            None,
            false,
        )
        .await
        .unwrap()
        .psbt;
    let signed = reloaded.sign_psbt(unsigned, None).unwrap();
    let txid = reloaded
        .send_end(online_r.clone(), signed)
        .await
        .unwrap()
        .txid;
    for _ in 0..3 {
        wallet_b
            .refresh(online_b.clone(), None, vec![], false)
            .await
            .unwrap();
        reloaded
            .refresh(online_r.clone(), None, vec![], false)
            .await
            .unwrap();
        mine_blocks(1).await;
        wait_for_esplora_sync().await;
        full_sync(&mut wallet_b, &online_b).await;
        full_sync(&mut reloaded, &online_r).await;
    }
    refresh(&mut wallet_b, &online_b).await;
    reloaded
        .refresh(online_r.clone(), None, vec![], false)
        .await
        .unwrap();
    let sent = reloaded
        .list_transfers(AssetFilter::Id(asset_id.clone()), TransferScope::All)
        .unwrap()
        .into_iter()
        .find(|t| t.txid.as_deref() == Some(txid.as_str()))
        .unwrap();
    assert_eq!(sent.status, TransferStatus::Settled);
    let received = transfer_of(&wallet_b, &recv_b.recipient_id);
    assert_eq!(received.status, TransferStatus::Settled);
    assert_eq!(received.assignments, vec![Assignment::Fungible(50)]);
    assert_eq!(
        reloaded.get_asset_balance(asset_id).unwrap().settled,
        before.settled - 50
    );
    reloaded
        .issue_asset_nia("PRS2".to_string(), "Persist 2".to_string(), 0, vec![10])
        .unwrap();
}

/// Test: an Initiated send survives a browser reload and completes with its operation key.
#[wasm_bindgen_test]
async fn test_initiated_send_completes_after_reload() {
    let unique = js_sys::Date::now().to_string();
    let keys_a = generate_keys(BitcoinNetwork::Regtest, WitnessVersion::Taproot);
    let keys_b = generate_keys(BitcoinNetwork::Regtest, WitnessVersion::Taproot);
    let (wd_a, sk_a) = test_wallet_data(
        &keys_a,
        vec![AssetSchema::Nia],
        &format!("/tmp/persist-initiated-a-{unique}"),
    );
    let (wd_b, sk_b) = test_wallet_data(
        &keys_b,
        vec![AssetSchema::Nia],
        &format!("/tmp/persist-initiated-b-{unique}"),
    );
    let mut wallet_a = Wallet::new(wd_a.clone(), sk_a.clone()).await.unwrap();
    let mut wallet_b = Wallet::new(wd_b, sk_b).await.unwrap();
    let online_a = wallet_a.go_online(go_online_options(false)).await.unwrap();
    let online_b = wallet_b.go_online(go_online_options(false)).await.unwrap();

    fund_and_sync(&mut wallet_a, &online_a, "1.0").await;
    create_utxos(&mut wallet_a, &online_a, 5).await;
    let asset = wallet_a
        .issue_asset_nia("LDKF".to_string(), "LDK Funding".to_string(), 0, vec![1000])
        .unwrap();

    let receive = witness_rcv(
        &mut wallet_b,
        &online_b,
        None,
        Assignment::Fungible(100),
        default_rcv_expiration(),
        vec![transport_endpoint()],
    )
    .await
    .unwrap();
    let recipient_map = HashMap::from([(
        asset.asset_id,
        vec![utils::recipient(
            &receive.recipient_id,
            100,
            Some(2000),
            PROXY_URL,
        )],
    )]);
    let unsigned = wallet_a
        .send_begin(
            online_a.clone(),
            recipient_map,
            false,
            1,
            1,
            default_send_expiration(),
            Some(transport_endpoint()),
            None,
            false,
        )
        .await
        .unwrap()
        .psbt;
    let signed = wallet_a.sign_psbt(unsigned, None).unwrap();
    let txid = Psbt::from_str(&signed)
        .unwrap()
        .unsigned_tx
        .compute_txid()
        .to_string();

    let mut wallet_a = simulate_reload(wallet_a, &wd_a).await;
    let restored_online = wallet_a.go_online(go_online_options(true)).await.unwrap();
    let completed = wallet_a
        .send_end(restored_online.clone(), signed)
        .await
        .unwrap();
    assert_eq!(completed.txid, txid);

    wallet_b
        .refresh(online_b.clone(), None, vec![], false)
        .await
        .unwrap();
    settle(&mut wallet_b, &online_b, &[receive.recipient_id.clone()]).await;
    wallet_a.flush().await.unwrap();
}

/// Settled balance of a NIA asset; 0 when the wallet does not know the asset.
fn settled_nia(wallet: &Wallet, asset_id: &str) -> u64 {
    wallet
        .list_assets(vec![AssetSchema::Nia])
        .unwrap()
        .nia
        .unwrap_or_default()
        .iter()
        .find(|a| a.asset_id == asset_id)
        .map_or(0, |a| a.balance.settled)
}

/// Send 100 NIA units from a new sender to a new receiver up to the sender's send_end.
/// Return the receiver, its Online, the recipient id and the asset id.
async fn incoming_nia(case: &str) -> (Wallet, Online, String, String) {
    let now = js_sys::Date::now();
    let keys_a = generate_keys(BitcoinNetwork::Regtest, WitnessVersion::Taproot);
    let keys_b = generate_keys(BitcoinNetwork::Regtest, WitnessVersion::Taproot);
    let (wd_a, sk_a) = test_wallet_data(
        &keys_a,
        vec![AssetSchema::Nia],
        &format!("/tmp/persist-{case}-a-{now}"),
    );
    let (wd_b, sk_b) = test_wallet_data(
        &keys_b,
        vec![AssetSchema::Nia],
        &format!("/tmp/persist-{case}-b-{now}"),
    );
    let mut a = Wallet::new(wd_a, sk_a).await.unwrap();
    let mut b = Wallet::new(wd_b, sk_b).await.unwrap();
    let online_a = a.go_online(go_online_options(false)).await.unwrap();
    let online_b = b.go_online(go_online_options(false)).await.unwrap();
    fund_and_sync(&mut a, &online_a, "1.0").await;
    create_utxos(&mut a, &online_a, 5).await;
    let asset = a
        .issue_asset_nia("INC".into(), "Incoming".into(), 0, vec![1000])
        .unwrap();
    let rid = witness_rcv(
        &mut b,
        &online_b,
        None,
        Assignment::Fungible(100),
        default_rcv_expiration(),
        vec![transport_endpoint()],
    )
    .await
    .unwrap()
    .recipient_id;
    let recipient_map = HashMap::from([(
        asset.asset_id.clone(),
        vec![utils::recipient(&rid, 100, Some(2000), PROXY_URL)],
    )]);
    let unsigned = a
        .send_begin(
            online_a.clone(),
            recipient_map,
            false,
            1,
            1,
            default_send_expiration(),
            Some(transport_endpoint()),
            None,
            false,
        )
        .await
        .unwrap()
        .psbt;
    let signed = a.sign_psbt(unsigned, None).unwrap();
    a.send_end(online_a, signed).await.unwrap();
    (b, online_b, rid, asset.asset_id)
}

/// Test: two changes in a row are both saved.
#[wasm_bindgen_test]
async fn test_issue_after_issue_is_saved() {
    let keys = generate_keys(BitcoinNetwork::Regtest, WitnessVersion::Taproot);
    let (wd, sk) = test_wallet_data(
        &keys,
        vec![AssetSchema::Nia],
        &format!("/tmp/persist-issues-{}", js_sys::Date::now()),
    );
    let mut wallet = Wallet::new(wd, sk).await.unwrap();
    let online = wallet.go_online(go_online_options(false)).await.unwrap();
    fund_and_sync(&mut wallet, &online, "1.0").await;
    create_utxos(&mut wallet, &online, 2).await;
    let one = wallet
        .issue_asset_nia("ONE".into(), "One".into(), 0, vec![100])
        .unwrap();
    let two = wallet
        .issue_asset_nia("TWO".into(), "Two".into(), 0, vec![200])
        .unwrap();
    let ids = std::cell::RefCell::new(vec![]);
    let saved = poll_until(3000, || async {
        let saved = Wallet::new(wallet.get_wallet_data(), wallet.get_keys())
            .await
            .unwrap();
        let got = saved
            .list_assets(vec![AssetSchema::Nia])
            .unwrap()
            .nia
            .unwrap_or_default()
            .into_iter()
            .map(|a| a.asset_id)
            .collect::<Vec<String>>();
        let done = got.contains(&one.asset_id) && got.contains(&two.asset_id);
        *ids.borrow_mut() = got;
        done
    })
    .await;
    assert!(
        saved,
        "saved assets {:?}, issued {} and {}",
        ids.borrow(),
        one.asset_id,
        two.asset_id
    );
}

/// Test: a sync is saved.
#[wasm_bindgen_test]
async fn test_synced_balance_is_saved() {
    let keys = generate_keys(BitcoinNetwork::Regtest, WitnessVersion::Taproot);
    let (wd, sk) = test_wallet_data(
        &keys,
        vec![AssetSchema::Nia],
        &format!("/tmp/persist-sync-{}", js_sys::Date::now()),
    );
    let mut wallet = Wallet::new(wd, sk).await.unwrap();
    let online = wallet.go_online(go_online_options(false)).await.unwrap();
    fund_and_sync(&mut wallet, &online, "1.0").await;
    let live = wallet.get_btc_balance(None, true).await.unwrap();
    assert!(live.vanilla.future > 0);
    let (mut saved, _) = saved_wallet(&wallet).await;
    let stored = saved.get_btc_balance(None, true).await.unwrap();
    assert_eq!(stored, live, "saved balance {stored:?}, live {live:?}");
}

/// Test: a refresh of an incoming transfer is saved.
#[wasm_bindgen_test]
async fn test_received_transfer_is_saved() {
    let (mut b, online_b, rid, asset_id) = incoming_nia("rcv").await;
    b.refresh(online_b.clone(), None, vec![], false)
        .await
        .unwrap();
    let live = transfer_of(&b, &rid).status;
    assert_eq!(live, TransferStatus::WaitingConfirmations);
    let (saved, _) = saved_wallet(&b).await;
    let stored = transfer_of(&saved, &rid).status;
    assert_eq!(stored, live, "saved status {stored:?}, live {live:?}");
    drop(saved);

    settle(&mut b, &online_b, &[rid]).await;
    let (saved, _) = saved_wallet(&b).await;
    assert_eq!(
        settled_nia(&saved, &asset_id),
        100,
        "saved balance, live {}",
        settled_nia(&b, &asset_id)
    );
}

/// Test: a transfer that a refused fail moves forward is saved.
#[wasm_bindgen_test]
async fn test_transfer_progressed_by_refused_fail_is_saved() {
    let (mut b, online_b, rid, _) = incoming_nia("fail").await;
    let idx = transfer_of(&b, &rid).batch_transfer_idx;
    let res = b.fail_transfers(online_b, Some(idx), false, false).await;
    assert_eq!(res, Err(Error::CannotFailBatchTransfer));
    let live = transfer_of(&b, &rid).status;
    assert_eq!(live, TransferStatus::WaitingConfirmations);
    let (saved, _) = saved_wallet(&b).await;
    let stored = transfer_of(&saved, &rid).status;
    assert_eq!(stored, live, "saved status {stored:?}, live {live:?}");
}

/// Test: a sync call returns the error of an earlier save that failed.
#[wasm_bindgen_test]
async fn test_failed_queued_save_is_an_error() {
    let (wd, sk) = flushed_empty_wallet("persist-qfail").await;
    let mut second = Wallet::new(wd.clone(), sk.clone()).await.unwrap();
    // another wallet saves, so IndexedDB refuses the writes of this one
    Wallet::new(wd.clone(), sk.clone())
        .await
        .unwrap()
        .flush()
        .await
        .unwrap();
    second.get_address().unwrap();
    assert!(
        poll_until(3000, || std::future::ready(
            second.last_save_error().is_some()
        ))
        .await,
        "the queued save did not fail"
    );
    let res = second.get_address();
    assert!(
        matches!(res, Err(Error::Database { .. })),
        "get_address returned {res:?} after a failed save"
    );
}

/// Test: an async call returns the error of its failed save.
#[wasm_bindgen_test]
async fn test_failed_save_of_an_async_call_is_an_error() {
    let (wd, sk) = flushed_empty_wallet("persist-afail").await;
    let mut second = Wallet::new(wd.clone(), sk.clone()).await.unwrap();
    // another wallet saves, so IndexedDB refuses the writes of this one
    Wallet::new(wd.clone(), sk.clone())
        .await
        .unwrap()
        .flush()
        .await
        .unwrap();
    // no check: its save fails here
    let online = second.go_online(go_online_options(true)).await.unwrap();
    let res = second
        .witness_receive(
            Some(online),
            None,
            Assignment::Fungible(100),
            ReceiveAmountPolicy::Whatever,
            default_rcv_expiration(),
            vec![transport_endpoint()],
            1,
            None,
            None,
            None,
        )
        .await;
    let Err(e @ Error::Database { details }) = &res else {
        panic!("witness_receive returned {res:?} with a failed save")
    };
    assert_eq!(e.to_string(), format!("Database error: {details}"));
}
