use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use wasm_bindgen_test::*;

wasm_bindgen_test_configure!(run_in_browser);

mod utils;

use rgb_lib_wasm::keys::{WitnessVersion, generate_keys};
use rgb_lib_wasm::no_wallet::{
    IndexerConfig, ValidationOptions, WitnessValidationStatus, validate_consignment,
};
use rgb_lib_wasm::wallet::TransferKind;
use rgb_lib_wasm::wallet::{
    AssetFilter, DatabaseType, Outpoint, Recipient, SinglesigKeys, SyncKeychain, SyncOptions,
    SyncStrategy, TransferScope, Wallet, WalletData, WitnessData,
};
use rgb_lib_wasm::{
    AssetSchema, Assignment, BitcoinNetwork, Encryption, Error, TransferStatus, bitcoin::Psbt,
};
use utils::*;

fn test_wallet_data(schemas: Vec<AssetSchema>) -> (WalletData, SinglesigKeys) {
    let keys = generate_keys(BitcoinNetwork::Regtest, WitnessVersion::Taproot);
    (
        WalletData {
            data_dir: "/tmp/rgb_integration".to_string(),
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

#[derive(Clone, Copy)]
enum End {
    Send,
    SendBtc,
    CreateUtxos,
    Drain,
    Inflate,
}

const VANILLA_ENDS: [End; 3] = [End::SendBtc, End::CreateUtxos, End::Drain];

fn psbt_txid(signed: &str) -> String {
    signed
        .parse::<Psbt>()
        .unwrap()
        .unsigned_tx
        .compute_txid()
        .to_string()
}

async fn assert_refused(
    wallet: &mut Wallet,
    online: &rgb_lib_wasm::wallet::Online,
    ends: &[End],
    signed: &str,
    error: Error,
) {
    for end in ends {
        let (online, signed) = (online.clone(), signed.to_string());
        let res = match end {
            End::Send => wallet.send_end(online, signed).await.map(|_| ()),
            End::SendBtc => wallet.send_btc_end(online, signed).await.map(|_| ()),
            End::CreateUtxos => wallet.create_utxos_end(online, signed).await.map(|_| ()),
            End::Drain => wallet.drain_to_end(online, signed).await.map(|_| ()),
            End::Inflate => wallet.inflate_end(online, signed).await.map(|_| ()),
        };
        assert_eq!(res, Err(error.clone()));
    }
}

fn transport_endpoint() -> String {
    format!("rpc://{}", PROXY_URL.trim_start_matches("http://"))
}

async fn fund_and_sync(wallet: &mut Wallet, online: &rgb_lib_wasm::wallet::Online, amount: &str) {
    let addr = wallet.get_address().unwrap();
    fund_address(&addr, amount).await;
    wait_for_esplora_sync().await;
    full_sync(wallet, &online).await;
}

async fn create_utxos(wallet: &mut Wallet, online: &rgb_lib_wasm::wallet::Online, num: u8) {
    let unsigned = wallet
        .create_utxos_begin(online.clone(), true, false, Some(num), None, 1, true, false)
        .await
        .unwrap();
    let signed = wallet.sign_psbt(unsigned, None).unwrap();
    wallet
        .create_utxos_end(online.clone(), signed)
        .await
        .unwrap();
    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    full_sync(wallet, &online).await;
}

#[wasm_bindgen_test]
async fn test_no_receive_on_pending_send_input() {
    let transport = transport_endpoint();
    let (wd, keys) = test_wallet_data(vec![AssetSchema::Nia]);
    let mut wallet = Wallet::new(wd, keys).await.unwrap();
    let online = wallet.go_online(go_online_options(false)).await.unwrap();
    fund_and_sync(&mut wallet, &online, "1.0").await;
    let (rcv_wd, rcv_keys) = test_wallet_data(vec![AssetSchema::Nia]);
    let mut rcv_wallet = Wallet::new(rcv_wd, rcv_keys).await.unwrap();
    let rcv_online = rcv_wallet
        .go_online(go_online_options(false))
        .await
        .unwrap();

    // issue an NIA asset on a UTXO with not enough bitcoins for a send
    let unsigned = wallet
        .create_utxos_begin(
            online.clone(),
            false,
            false,
            Some(1),
            Some(330),
            1,
            true,
            false,
        )
        .await
        .unwrap();
    let signed = wallet.sign_psbt(unsigned, None).unwrap();
    wallet
        .create_utxos_end(online.clone(), signed)
        .await
        .unwrap();
    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    full_sync(&mut wallet, &online).await;
    let asset = wallet
        .issue_asset_nia(
            "PSI".to_string(),
            "Pending send input".to_string(),
            0,
            vec![1000],
        )
        .unwrap();

    // create 1 UTXO with no allocations, to be used as additional bitcoin input
    let unsigned = wallet
        .create_utxos_begin(
            online.clone(),
            false,
            false,
            Some(1),
            Some(5000),
            1,
            true,
            false,
        )
        .await
        .unwrap();
    let signed = wallet.sign_psbt(unsigned, None).unwrap();
    let txid = psbt_txid(&signed);
    assert_refused(
        &mut wallet,
        &online,
        &[End::SendBtc, End::Drain],
        &signed,
        Error::WrongOperation { txid: txid.clone() },
    )
    .await;
    wallet
        .create_utxos_end(online.clone(), signed)
        .await
        .unwrap();
    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    full_sync(&mut wallet, &online).await;

    let colored: HashSet<Outpoint> = wallet
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .into_iter()
        .filter(|u| u.utxo.colorable)
        .map(|u| u.utxo.outpoint)
        .collect();
    assert_eq!(colored.len(), 2);

    // begin a witness send, without ending it
    let receive_data = witness_rcv(
        &mut rcv_wallet,
        &rcv_online,
        None,
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport.clone()],
    )
    .await
    .unwrap();
    let recipient_map = HashMap::from([(
        asset.asset_id.clone(),
        vec![recipient(
            &receive_data.recipient_id,
            1,
            Some(1000),
            PROXY_URL,
        )],
    )]);
    let psbt = wallet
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
        .psbt
        .parse::<Psbt>()
        .unwrap();
    let inputs: HashSet<Outpoint> = psbt
        .unsigned_tx
        .input
        .iter()
        .map(|i| Outpoint::from(i.previous_output))
        .collect();
    assert_eq!(inputs, colored);

    // the UTXO with no allocations is being spent by the pending send, so it cannot receive
    let result = blind_rcv(
        &mut wallet,
        &online,
        None,
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport.clone()],
    )
    .await;
    assert!(
        matches!(result, Err(Error::InsufficientAllocationSlots)),
        "a receive must not use an input of a pending send, got: {:?}",
        result.map(|r| r.recipient_id)
    );
    // an issuance cannot use them either
    assert!(matches!(
        wallet.issue_asset_nia("PSI2".into(), "Pending send input 2".into(), 0, vec![1000]),
        Err(Error::InsufficientAllocationSlots)
    ));

    // another send cannot use the asset input of the pending send
    let receive_data = witness_rcv(
        &mut rcv_wallet,
        &rcv_online,
        None,
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport.clone()],
    )
    .await
    .unwrap();
    let recipient_map = HashMap::from([(
        asset.asset_id.clone(),
        vec![recipient(
            &receive_data.recipient_id,
            1,
            Some(1000),
            PROXY_URL,
        )],
    )]);
    let result = wallet
        .send_begin(
            online.clone(),
            recipient_map.clone(),
            false,
            1,
            1,
            default_send_expiration(),
            Some(transport.clone()),
            None,
            false,
        )
        .await;
    assert!(
        matches!(result, Err(Error::InsufficientAssignments { .. })),
        "a send must not use an input of a pending send, got: {result:?}"
    );

    // a pending send can be ended only by send_end
    let txid = psbt.unsigned_tx.compute_txid().to_string();
    let signed = wallet.sign_psbt(psbt.to_string(), None).unwrap();
    assert_refused(
        &mut wallet,
        &online,
        &[End::SendBtc, End::CreateUtxos, End::Drain, End::Inflate],
        &signed,
        Error::WrongOperation { txid: txid.clone() },
    )
    .await;

    // a failed send cannot be ended and frees its inputs, also after it is deleted
    let transfers = wallet
        .list_transfers(
            AssetFilter::Id(asset.asset_id.clone()),
            TransferScope::Txid(txid.clone()),
        )
        .unwrap();
    assert_eq!(transfers.len(), 1);
    assert_eq!(transfers[0].status, TransferStatus::Initiated);
    let batch_transfer_idx = transfers[0].batch_transfer_idx;
    assert!(
        wallet
            .fail_transfers(online.clone(), Some(batch_transfer_idx), false, false)
            .await
            .unwrap()
    );
    assert_refused(
        &mut wallet,
        &online,
        &[End::Send],
        &signed,
        Error::CannotEndTransfer { txid },
    )
    .await;
    assert!(
        wallet
            .delete_transfers(Some(batch_transfer_idx), false)
            .unwrap()
    );
    blind_rcv(
        &mut wallet,
        &online,
        None,
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport.clone()],
    )
    .await
    .unwrap();

    // an expired send fails with no index
    let unsigned = wallet
        .create_utxos_begin(
            online.clone(),
            false,
            false,
            Some(1),
            Some(5000),
            1,
            true,
            false,
        )
        .await
        .unwrap();
    let signed = wallet.sign_psbt(unsigned, None).unwrap();
    wallet
        .create_utxos_end(online.clone(), signed)
        .await
        .unwrap();
    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    full_sync(&mut wallet, &online).await;
    let txid = wallet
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
        .psbt
        .parse::<Psbt>()
        .unwrap()
        .unsigned_tx
        .compute_txid()
        .to_string();
    js_sys::eval("globalThis.realDateNow = Date.now; Date.now = () => realDateNow() + 7200000")
        .unwrap();
    let result = wallet
        .fail_transfers(online.clone(), None, false, false)
        .await;
    js_sys::eval("Date.now = realDateNow").unwrap();
    assert!(result.unwrap());
    let transfers = wallet
        .list_transfers(
            AssetFilter::Id(asset.asset_id.clone()),
            TransferScope::Txid(txid),
        )
        .unwrap();
    assert_eq!(transfers.len(), 1);
    assert_eq!(transfers[0].status, TransferStatus::Failed);
}

#[wasm_bindgen_test]
async fn test_no_inflate_end_after_fail() {
    let transport = transport_endpoint();
    let (wd, keys) = test_wallet_data(vec![AssetSchema::Ifa]);
    let mut wallet = Wallet::new(wd, keys).await.unwrap();
    let online = wallet.go_online(go_online_options(false)).await.unwrap();
    fund_and_sync(&mut wallet, &online, "1.0").await;

    // issue IFA inflation rights on a UTXO with not enough bitcoins for an inflation
    let unsigned = wallet
        .create_utxos_begin(
            online.clone(),
            false,
            false,
            Some(1),
            Some(330),
            1,
            true,
            false,
        )
        .await
        .unwrap();
    let signed = wallet.sign_psbt(unsigned, None).unwrap();
    wallet
        .create_utxos_end(online.clone(), signed)
        .await
        .unwrap();
    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    full_sync(&mut wallet, &online).await;
    let asset = wallet
        .issue_asset_ifa(
            Some("FIN".to_string()),
            "Failed inflation".to_string(),
            0,
            vec![],
            vec![1000],
            None,
            false,
            None,
            false,
        )
        .unwrap();

    // create 1 UTXO with no allocations, to be used as additional bitcoin input
    let unsigned = wallet
        .create_utxos_begin(
            online.clone(),
            false,
            false,
            Some(1),
            Some(5000),
            1,
            true,
            false,
        )
        .await
        .unwrap();
    let signed = wallet.sign_psbt(unsigned, None).unwrap();
    wallet
        .create_utxos_end(online.clone(), signed)
        .await
        .unwrap();
    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    full_sync(&mut wallet, &online).await;

    let colored: HashSet<Outpoint> = wallet
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .into_iter()
        .filter(|u| u.utxo.colorable)
        .map(|u| u.utxo.outpoint)
        .collect();
    assert_eq!(colored.len(), 2);

    // begin an inflation, without ending it
    let res = wallet
        .inflate_begin(
            online.clone(),
            asset.asset_id.clone(),
            vec![500],
            1,
            1,
            false,
        )
        .await
        .unwrap();
    let idx = res.batch_transfer_idx.unwrap();
    let unsigned = res.psbt;
    let psbt = unsigned.parse::<Psbt>().unwrap();
    let signed = wallet.sign_psbt(unsigned, None).unwrap();
    let (mut saved, saved_online) = saved_wallet(&wallet).await;
    assert_refused(
        &mut saved,
        &saved_online,
        &[End::SendBtc],
        &signed,
        Error::WrongOperation {
            txid: psbt_txid(&signed),
        },
    )
    .await;
    let inputs: HashSet<Outpoint> = psbt
        .unsigned_tx
        .input
        .iter()
        .map(|i| Outpoint::from(i.previous_output))
        .collect();
    assert_eq!(inputs, colored);
    // an initiated inflation does not expire
    js_sys::eval("globalThis.realDateNow = Date.now; Date.now = () => realDateNow() + 7200000")
        .unwrap();
    let result = blind_rcv(
        &mut wallet,
        &online,
        None,
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport.clone()],
    )
    .await;
    js_sys::eval("Date.now = realDateNow").unwrap();
    assert!(
        matches!(result, Err(Error::InsufficientAllocationSlots)),
        "a receive must not use an input of an initiated inflation, got: {:?}",
        result.map(|r| r.recipient_id)
    );

    // fail the inflation and receive on one of its inputs
    assert!(
        wallet
            .fail_transfers(online.clone(), Some(idx), false, false)
            .await
            .unwrap()
    );
    let receive_data = blind_rcv(
        &mut wallet,
        &online,
        None,
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport.clone()],
    )
    .await
    .unwrap();
    let txid = psbt_txid(&signed);
    let result = wallet.inflate_end(online.clone(), signed).await;
    assert!(
        matches!(result, Err(Error::CannotEndTransfer { txid: ref t }) if t == &txid),
        "a failed inflation must not be ended, got: {:?}",
        result.map(|r| r.txid)
    );
    let status = wallet
        .list_transfers(AssetFilter::AnyOrNone, TransferScope::All)
        .unwrap()
        .into_iter()
        .find(|t| t.batch_transfer_idx == idx)
        .unwrap()
        .status;
    assert_eq!(status, TransferStatus::Failed);

    // the received allocation is intact
    let receive = wallet
        .list_transfers(AssetFilter::AnyOrNone, TransferScope::All)
        .unwrap()
        .into_iter()
        .find(|t| t.recipient_id.as_ref() == Some(&receive_data.recipient_id))
        .unwrap();
    assert_eq!(receive.status, TransferStatus::WaitingCounterparty);
    assert!(inputs.contains(&receive.receive_utxo.unwrap()));
    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    full_sync(&mut wallet, &online).await;
    let unspents: HashSet<Outpoint> = wallet
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .into_iter()
        // the outputs of the failed inflation never exist
        .filter(|u| u.utxo.colorable && u.utxo.exists)
        .map(|u| u.utxo.outpoint)
        .collect();
    assert_eq!(unspents, colored);
}

#[wasm_bindgen_test]
async fn test_full_wallet_flow() {
    let (wd, keys) = test_wallet_data(vec![AssetSchema::Nia, AssetSchema::Ifa]);
    let mut wallet = Wallet::new(wd.clone(), keys.clone()).await.unwrap();
    let online = wallet.go_online(go_online_options(false)).await.unwrap();

    fund_and_sync(&mut wallet, &online, "1.0").await;

    let balance = wallet.get_btc_balance(None, true).await.unwrap();
    let total = balance.vanilla.settled
        + balance.vanilla.future
        + balance.colored.settled
        + balance.colored.future;
    assert!(total > 0);

    let txs = wallet.list_transactions(None, true).await.unwrap();
    assert!(!txs.is_empty());
    assert!(txs[0].received > 0);

    create_utxos(&mut wallet, &online, 7).await;

    let nia = wallet
        .issue_asset_nia("TEST".to_string(), "Test NIA".to_string(), 0, vec![1000])
        .unwrap();
    assert!(!nia.asset_id.is_empty());
    assert_eq!(nia.ticker, "TEST");
    assert_eq!(nia.name, "Test NIA");
    assert_eq!(nia.balance.settled, 1000);

    let assets = wallet.list_assets(vec![AssetSchema::Nia]).unwrap();
    let nia_assets = assets.nia.unwrap();
    assert!(nia_assets.iter().any(|a| a.ticker == "TEST"));

    // get_asset_balance: verify matches list_assets
    let nia_balance = wallet.get_asset_balance(nia.asset_id.clone()).unwrap();
    assert_eq!(
        nia_balance.settled, 1000,
        "get_asset_balance settled should be 1000 after issuance"
    );

    // get_wallet_data: verify round-trip
    let wd_returned = wallet.get_wallet_data();
    assert_eq!(wd_returned.bitcoin_network, BitcoinNetwork::Regtest);
    assert_eq!(wd_returned.max_allocations_per_utxo, 5);

    // list_unspents (colored): verify UTXOs exist after issuance
    let colored_unspents = wallet.list_unspents(None, false, true).await.unwrap();
    assert!(
        !colored_unspents.is_empty(),
        "Should have colored unspents after issuance"
    );

    let ifa = wallet
        .issue_asset_ifa(
            Some("TIFA".to_string()),
            "Test IFA".to_string(),
            0,
            vec![1000],
            vec![5000],
            None,
            false,
            None,
            false,
        )
        .unwrap();
    assert!(!ifa.asset_id.is_empty());
    assert_eq!(ifa.ticker.as_deref(), Some("TIFA"));
    assert_eq!(ifa.balance.settled, 1000);

    let transport = transport_endpoint();

    // Two-wallet NIA send: wallet A → wallet B
    // Must happen before blind_receive which locks the NIA UTXO via pending_blinded
    let (wd_b, keys_b) = test_wallet_data(vec![AssetSchema::Nia, AssetSchema::Ifa]);
    let mut wallet_b = Wallet::new(wd_b.clone(), keys_b.clone()).await.unwrap();
    let online_b = wallet_b.go_online(go_online_options(false)).await.unwrap();

    fund_and_sync(&mut wallet_b, &online_b, "1.0").await;
    create_utxos(&mut wallet_b, &online_b, 5).await;

    let recv_b = witness_rcv(
        &mut wallet_b,
        &online_b,
        None,
        Assignment::Fungible(200),
        default_rcv_expiration(),
        vec![transport.clone()],
    )
    .await
    .unwrap();

    // 2000 sats witness amount covers the dust output for the RGB transfer
    let recipient = Recipient {
        recipient_id: recv_b.recipient_id.clone(),
        witness_data: Some(WitnessData {
            amount_sat: 2000,
            blinding: None,
        }),
        assignment: Assignment::Fungible(200),
        transport_endpoints: vec![transport.clone()],
        public_key: Some(recv_b.public_key.clone()),
        encryption: Encryption::Required,
        expiration_timestamp: Some(recv_b.expiration_timestamp),
    };
    let mut recipient_map = HashMap::new();
    recipient_map.insert(nia.asset_id.clone(), vec![recipient]);

    let send_exp = default_send_expiration() + 1800;
    let unsigned_psbt = wallet
        .send_begin(
            online.clone(),
            recipient_map,
            false,
            1,
            1,
            send_exp,
            Some(transport.clone()),
            None,
            false,
        )
        .await
        .unwrap()
        .psbt;
    let begin_psbt = unsigned_psbt.parse::<Psbt>().unwrap();
    let begin_txid = begin_psbt.unsigned_tx.compute_txid().to_string();
    let unsigned_psbt_bytes = begin_psbt.serialize();
    let begun = wallet
        .list_transfers(AssetFilter::AnyOrNone, TransferScope::Txid(begin_txid))
        .unwrap();
    assert!(!begun.is_empty());
    assert!(begun.iter().all(|t| t.status == TransferStatus::Initiated));
    assert!(
        begun
            .iter()
            .all(|t| t.psbt.as_ref() == Some(&unsigned_psbt_bytes))
    );
    // A signer that never synced has no chain data
    let signer = Wallet::new(
        WalletData {
            data_dir: format!("{}-2", wd.data_dir),
            ..wd.clone()
        },
        keys.clone(),
    )
    .await
    .unwrap();
    let signed_psbt = signer.sign_psbt(unsigned_psbt, None).unwrap();
    let signed_txid = rgb_lib_wasm::bitcoin::psbt::Psbt::from_str(&signed_psbt)
        .unwrap()
        .unsigned_tx
        .compute_txid()
        .to_string();
    let send_result = wallet.send_end(online.clone(), signed_psbt).await.unwrap();
    assert!(!send_result.txid.is_empty());
    let sent = wallet
        .list_transfers(
            AssetFilter::Id(nia.asset_id.clone()),
            TransferScope::Txid(send_result.txid.clone()),
        )
        .unwrap();
    let sent = sent.iter().find(|t| t.kind == TransferKind::Send).unwrap();
    // the consignment is validated before the broadcast
    let consignment_bytes = wallet.get_consignment(sent.idx).unwrap().unwrap();
    assert_eq!(sent.expiration_timestamp, Some(send_exp));
    // send_end updates the begun records and adds none
    let ended = wallet
        .list_transfers(
            AssetFilter::AnyOrNone,
            TransferScope::Txid(send_result.txid.clone()),
        )
        .unwrap();
    assert_eq!(
        ended.iter().map(|t| t.idx).collect::<Vec<_>>(),
        begun.iter().map(|t| t.idx).collect::<Vec<_>>()
    );
    assert!(
        ended
            .iter()
            .all(|t| t.status == TransferStatus::WaitingCounterparty
                && t.batch_transfer_idx == begun[0].batch_transfer_idx)
    );

    // validate the consignment before broadcast
    assert!(!consignment_bytes.is_empty());
    assert_eq!(signed_txid, send_result.txid);
    let validation = validate_consignment(
        &consignment_bytes,
        &IndexerConfig::Esplora {
            url: ESPLORA_URL.to_string(),
        },
        &HashMap::new(),
        None,
        &ValidationOptions {
            bitcoin_network: BitcoinNetwork::Regtest,
            offchain_txid: Some(send_result.txid.clone()),
            expected_asset_id: None,
            inspect: None,
        },
    )
    .await
    .unwrap();
    let witness = validation
        .witnesses
        .iter()
        .find(|w| w.txid == send_result.txid)
        .unwrap();
    assert_eq!(witness.status, WitnessValidationStatus::Tentative);
    assert!(witness.from_consignment);

    full_sync(&mut wallet, &online).await;
    full_sync(&mut wallet_b, &online_b).await;

    // Receiver refreshes first: picks up consignment from proxy, validates, ACKs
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

    // Mine the ACK so sender can see it
    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    full_sync(&mut wallet, &online).await;

    // Sender refreshes: sees ACK, broadcasts TX → WaitingConfirmations
    // This is the exact flow that failed with "signed PSBT not found in transfer artifacts"
    let send_refresh = wallet
        .refresh(online.clone(), None, vec![], false)
        .await
        .unwrap();
    for (idx, refreshed) in &send_refresh {
        assert!(
            refreshed.failure.is_none(),
            "Sender refresh failed for transfer {idx}: {:?}",
            refreshed.failure,
        );
    }

    let a_assets = wallet.list_assets(vec![AssetSchema::Nia]).unwrap();
    let a_nia = a_assets
        .nia
        .unwrap()
        .into_iter()
        .find(|a| a.asset_id == nia.asset_id)
        .unwrap();
    // spendable excludes UTXOs locked by pending transfers
    assert!(
        a_nia.balance.spendable < 1000,
        "Sender spendable NIA should decrease, got: {:?}",
        a_nia.balance,
    );

    // list_transfers: verify NIA send created transfer records
    let a_transfers = wallet
        .list_transfers(AssetFilter::Id(nia.asset_id.clone()), TransferScope::All)
        .unwrap();
    assert!(
        !a_transfers.is_empty(),
        "Sender should have NIA transfer records"
    );

    // txid filter: the send tx's transfers
    let by_txid = wallet
        .list_transfers(
            AssetFilter::AnyOrNone,
            TransferScope::Txid(send_result.txid.clone()),
        )
        .unwrap();
    assert!(!by_txid.is_empty(), "Send txid should resolve to transfers");
    assert!(
        by_txid
            .iter()
            .all(|t| t.txid == Some(send_result.txid.clone()))
    );
    // the unsigned PSBT outlives the broadcast
    assert!(
        by_txid
            .iter()
            .filter(|t| t.kind == TransferKind::Send)
            .all(|t| t.psbt.as_ref() == Some(&unsigned_psbt_bytes))
    );
    let received = wallet_b
        .list_transfers(
            AssetFilter::AnyOrNone,
            TransferScope::Txid(send_result.txid.clone()),
        )
        .unwrap();
    assert!(!received.is_empty());
    assert!(received.iter().all(|t| t.psbt.is_none()));

    // asset + txid intersection
    let nia_by_txid = wallet
        .list_transfers(
            AssetFilter::Id(nia.asset_id.clone()),
            TransferScope::Txid(send_result.txid.clone()),
        )
        .unwrap();
    assert!(!nia_by_txid.is_empty(), "NIA + send txid should intersect");

    // unknown txid: empty
    let unknown = "0000000000000000000000000000000000000000000000000000000000000000";
    assert!(
        wallet
            .list_transfers(
                AssetFilter::AnyOrNone,
                TransferScope::Txid(unknown.to_string())
            )
            .unwrap()
            .is_empty()
    );
    // At least one transfer should be settled or waiting confirmations
    assert!(
        a_transfers
            .iter()
            .any(|t| t.status == TransferStatus::Settled
                || t.status == TransferStatus::WaitingConfirmations),
        "Should have a settled or confirming NIA transfer, got: {:?}",
        a_transfers.iter().map(|t| &t.status).collect::<Vec<_>>(),
    );

    // get_asset_balance after send: verify sender balance decreased
    let nia_bal_after_send = wallet.get_asset_balance(nia.asset_id.clone()).unwrap();
    assert!(
        nia_bal_after_send.spendable < 1000,
        "get_asset_balance spendable should decrease after send, got: {}",
        nia_bal_after_send.spendable,
    );

    let b_assets = wallet_b.list_assets(vec![AssetSchema::Nia]).unwrap();
    let b_nia = b_assets.nia.unwrap();
    assert!(!b_nia.is_empty(), "Receiver should have NIA asset");
    let b_balance = &b_nia[0].balance;
    assert!(
        b_balance.settled > 0 || b_balance.future > 0 || b_balance.spendable > 0,
        "Receiver should have NIA balance, got: {:?}",
        b_balance,
    );

    // BTC send: wallet A → wallet B
    let addr_b2 = wallet_b.get_address().unwrap();
    let btc_before = wallet.get_btc_balance(None, true).await.unwrap();
    let total_before = btc_before.vanilla.settled + btc_before.vanilla.future;

    // 50_000 sats
    wallet.backup("pw").unwrap();
    assert!(!wallet.backup_info().unwrap());
    let unsigned_btc = wallet
        .send_btc_begin(online.clone(), addr_b2, 50_000, 1, false, false)
        .await
        .unwrap();
    assert!(wallet.backup_info().unwrap());
    let signed_btc = signer.sign_psbt(unsigned_btc, None).unwrap();
    let txid = psbt_txid(&signed_btc);
    assert_refused(
        &mut wallet,
        &online,
        &[End::CreateUtxos, End::Drain],
        &signed_btc,
        Error::WrongOperation { txid: txid.clone() },
    )
    .await;
    let (mut saved, saved_online) = saved_wallet(&wallet).await;
    assert_refused(
        &mut saved,
        &saved_online,
        &[End::CreateUtxos],
        &signed_btc,
        Error::WrongOperation { txid: txid.clone() },
    )
    .await;
    wallet.backup("pw").unwrap();
    assert!(!wallet.backup_info().unwrap());
    wallet.flush().await.unwrap();
    // backup saves its time
    let (saved, _) = saved_wallet(&wallet).await;
    assert!(!saved.backup_info().unwrap());
    drop(saved);
    let btc_txid = wallet
        .send_btc_end(online.clone(), signed_btc.clone())
        .await
        .unwrap();
    assert_eq!(btc_txid, txid);
    // send_btc_end saves the end before it returns
    let (mut saved, _) = saved_wallet(&wallet).await;
    let saved_txs = saved.list_transactions(None, true).await.unwrap();
    assert!(saved_txs.iter().any(|t| t.txid == txid));
    let pending = saved.list_pending_vanilla_txs().unwrap();
    assert!(pending.iter().all(|t| t.txid != txid));
    drop(saved);
    assert!(wallet.backup_info().unwrap());

    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    full_sync(&mut wallet, &online).await;

    let btc_after = wallet.get_btc_balance(None, true).await.unwrap();
    let total_after = btc_after.vanilla.settled + btc_after.vanilla.future;
    assert!(
        total_after < total_before,
        "Sender BTC should decrease after send"
    );

    // Fee estimation: the regtest fee map can be empty or have no key at or below the target.
    // rgb-lib also reports this as an internal error.
    let fee_result = wallet.get_fee_estimation(online.clone(), 1).await;
    assert!(
        match &fee_result {
            Ok(_) | Err(Error::CannotEstimateFees) => true,
            Err(Error::Internal { details }) => {
                details.contains("esplora map doesn't contain the expected keys")
            }
            Err(_) => false,
        },
        "unexpected fee estimation result: {fee_result:?}"
    );

    // IFA inflation: inflate the IFA asset by 500
    let ifa_balance_before = ifa.balance.settled;
    let inflate_begin = wallet
        .inflate_begin(online.clone(), ifa.asset_id.clone(), vec![500], 1, 1, false)
        .await
        .unwrap();
    let unsigned_inflate = inflate_begin.psbt.clone();
    let signed_inflate = wallet.sign_psbt(unsigned_inflate, None).unwrap();
    let txid = psbt_txid(&signed_inflate);
    assert_refused(
        &mut wallet,
        &online,
        &[End::Send, End::SendBtc, End::CreateUtxos, End::Drain],
        &signed_inflate,
        Error::WrongOperation { txid: txid.clone() },
    )
    .await;
    let inflate_result = wallet
        .inflate_end(online.clone(), signed_inflate.clone())
        .await
        .unwrap();
    assert!(!inflate_result.txid.is_empty());
    assert_eq!(inflate_result.entropy, inflate_begin.details.entropy);
    assert_refused(
        &mut wallet,
        &online,
        &[End::Inflate, End::Send],
        &signed_inflate,
        Error::CannotEndTransfer { txid: txid.clone() },
    )
    .await;
    assert_refused(
        &mut wallet,
        &online,
        &VANILLA_ENDS,
        &signed_inflate,
        Error::WrongOperation { txid },
    )
    .await;
    let inflation = wallet
        .list_transfers(
            AssetFilter::Id(ifa.asset_id.clone()),
            TransferScope::Txid(inflate_result.txid.clone()),
        )
        .unwrap();
    let inflation = inflation
        .iter()
        .find(|t| t.kind == TransferKind::Inflation)
        .unwrap();
    assert_eq!(inflation.expiration_timestamp, None);

    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    full_sync(&mut wallet, &online).await;

    let ifa_assets = wallet.list_assets(vec![AssetSchema::Ifa]).unwrap();
    let ifa_after = ifa_assets
        .ifa
        .unwrap()
        .into_iter()
        .find(|a| a.asset_id == ifa.asset_id)
        .unwrap();
    assert!(
        ifa_after.balance.settled > ifa_balance_before
            || ifa_after.balance.future > 0
            || ifa_after.balance.spendable > ifa_balance_before,
        "IFA balance should increase after inflation, got: {:?}",
        ifa_after.balance,
    );
    assert_eq!(
        ifa_after.known_circulating_supply,
        ifa.known_circulating_supply + 500
    );

    // Two-wallet IFA send: wallet A → wallet B via a blank blinded invoice.
    // Regression test for UTEXO-Protocol/rgb-lightning-node#126: the receiver
    // must recognize the IFA schema, accept the consignment and post the ack.
    let recv_ifa = blind_rcv(
        &mut wallet_b,
        &online_b,
        None,
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport.clone()],
    )
    .await
    .unwrap();

    let ifa_recipient = Recipient {
        recipient_id: recv_ifa.recipient_id.clone(),
        witness_data: None,
        assignment: Assignment::Fungible(5),
        transport_endpoints: vec![transport.clone()],
        public_key: Some(recv_ifa.public_key.clone()),
        encryption: Encryption::Required,
        expiration_timestamp: Some(recv_ifa.expiration_timestamp),
    };
    let mut ifa_recipient_map = HashMap::new();
    ifa_recipient_map.insert(ifa.asset_id.clone(), vec![ifa_recipient]);

    let unsigned_ifa = wallet
        .send_begin(
            online.clone(),
            ifa_recipient_map,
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
    let signed_ifa = wallet.sign_psbt(unsigned_ifa, None).unwrap();
    let ifa_send = wallet.send_end(online.clone(), signed_ifa).await.unwrap();
    assert!(!ifa_send.txid.is_empty());

    full_sync(&mut wallet, &online).await;
    full_sync(&mut wallet_b, &online_b).await;

    // Receiver refreshes: must accept the IFA consignment and ACK it
    let ifa_recv_refresh = wallet_b
        .refresh(online_b.clone(), None, vec![], false)
        .await
        .unwrap();
    for (idx, refreshed) in &ifa_recv_refresh {
        assert!(
            refreshed.failure.is_none(),
            "Receiver refresh failed for IFA transfer {idx}: {:?}",
            refreshed.failure,
        );
    }

    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    full_sync(&mut wallet, &online).await;

    // Sender refreshes: must see the ACK and leave WaitingCounterparty
    let ifa_send_refresh = wallet
        .refresh(online.clone(), None, vec![], false)
        .await
        .unwrap();
    for (idx, refreshed) in &ifa_send_refresh {
        assert!(
            refreshed.failure.is_none(),
            "Sender refresh failed for IFA transfer {idx}: {:?}",
            refreshed.failure,
        );
    }
    let ifa_transfers = wallet
        .list_transfers(
            AssetFilter::Id(ifa.asset_id.clone()),
            TransferScope::Txid(ifa_send.txid.clone()),
        )
        .unwrap();
    assert!(!ifa_transfers.is_empty(), "Sender should have IFA transfer");
    assert!(
        ifa_transfers
            .iter()
            .all(|t| t.status != TransferStatus::WaitingCounterparty),
        "Sender IFA transfer must leave WaitingCounterparty, got: {:?}",
        ifa_transfers.iter().map(|t| &t.status).collect::<Vec<_>>(),
    );

    // Receiver must see the received IFA asset in list_assets and its balance
    let b_ifa_assets = wallet_b.list_assets(vec![AssetSchema::Ifa]).unwrap();
    let b_ifa = b_ifa_assets
        .ifa
        .unwrap()
        .into_iter()
        .find(|a| a.asset_id == ifa.asset_id)
        .expect("receiver must list the received IFA asset");
    assert_eq!(b_ifa.ticker.as_deref(), Some("TIFA"));
    let b_ifa_balance = wallet_b.get_asset_balance(ifa.asset_id.clone()).unwrap();
    assert!(
        b_ifa_balance.settled + b_ifa_balance.future + b_ifa_balance.spendable >= 5,
        "Receiver IFA balance should include the received amount, got: {:?}",
        b_ifa_balance,
    );

    // List unspents vanilla
    let unspents = wallet
        .list_unspents_vanilla(online.clone(), 0, false)
        .await
        .unwrap();
    assert!(!unspents.is_empty(), "Should have vanilla unspents");

    // Drain: wallet B drains to wallet A
    let ifa_units = |w: &Wallet| {
        let b = w.get_asset_balance(ifa.asset_id.clone()).unwrap();
        b.settled + b.future
    };
    assert_eq!(ifa_units(&wallet_b), 5);
    let drain_addr = wallet.get_address().unwrap();
    let unsigned_drain = wallet_b
        .drain_to_begin(online_b.clone(), drain_addr, 1, false)
        .await
        .unwrap();
    let colorable: Vec<Outpoint> = wallet_b
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .into_iter()
        .filter(|u| u.utxo.colorable)
        .map(|u| u.utxo.outpoint)
        .collect();
    assert!(!colorable.is_empty());
    let drain_inputs: Vec<Outpoint> = unsigned_drain
        .parse::<Psbt>()
        .unwrap()
        .unsigned_tx
        .input
        .iter()
        .map(|i| i.previous_output.into())
        .collect();
    assert!(colorable.iter().all(|o| drain_inputs.contains(o)));
    let signer_b = Wallet::new(
        WalletData {
            data_dir: format!("{}-2", wd_b.data_dir),
            ..wd_b
        },
        keys_b,
    )
    .await
    .unwrap();
    let signed_drain = signer_b.sign_psbt(unsigned_drain, None).unwrap();
    let txid = psbt_txid(&signed_drain);
    assert_refused(
        &mut wallet_b,
        &online_b,
        &[End::SendBtc, End::CreateUtxos],
        &signed_drain,
        Error::WrongOperation { txid: txid.clone() },
    )
    .await;
    let drain_txid = wallet_b
        .drain_to_end(online_b.clone(), signed_drain.clone())
        .await
        .unwrap();
    assert_eq!(drain_txid, txid);

    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    full_sync(&mut wallet, &online).await;
    full_sync(&mut wallet_b, &online_b).await;
    assert!(
        wallet_b
            .list_unspents(None, false, true)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(ifa_units(&wallet_b), 0);

    // Drain verification: wallet_b vanilla balance should be ~0
    let b_balance_after_drain = wallet_b.get_btc_balance(None, true).await.unwrap();
    let b_vanilla_after =
        b_balance_after_drain.vanilla.settled + b_balance_after_drain.vanilla.future;
    assert!(
        b_vanilla_after < 1000,
        "Wallet B vanilla BTC should be near-zero after drain, got: {}",
        b_vanilla_after,
    );

    // wallet_a should have received the drained funds
    let a_balance_after_drain = wallet.get_btc_balance(None, true).await.unwrap();
    let a_total_after_drain =
        a_balance_after_drain.vanilla.settled + a_balance_after_drain.vanilla.future;
    assert!(
        a_total_after_drain > 0,
        "Wallet A should have received drained BTC"
    );

    // check_proxy_url
    rgb_lib_wasm::wallet::rust_only::check_proxy_url(PROXY_URL)
        .await
        .unwrap();

    // get_tx_height: btc_txid was mined earlier
    let height = wallet
        .get_tx_height(online.clone(), btc_txid.clone())
        .await
        .unwrap();
    assert!(height.is_some(), "Mined TX should have a height");

    // Backup / restore round-trip
    // backup_info before backup
    let needs_backup = wallet.backup_info().unwrap();
    // Wallet has state, so backup should be required
    assert!(needs_backup, "backup_info should indicate backup needed");

    let ifa_before_backup = wallet
        .list_assets(vec![AssetSchema::Ifa])
        .unwrap()
        .ifa
        .unwrap()
        .into_iter()
        .find(|a| a.asset_id == ifa.asset_id)
        .unwrap();

    let password = "test_password_123";
    let backup_bytes = wallet.backup(password).unwrap();
    assert!(!backup_bytes.is_empty(), "Backup should produce bytes");

    // backup_info after backup: should no longer need backup
    let needs_backup_after = wallet.backup_info().unwrap();
    assert!(
        !needs_backup_after,
        "backup_info should indicate no backup needed after backup"
    );

    // Wrong password should fail
    let restored_dir = format!("/tmp/rgb_integration_restored-{}", js_sys::Date::now());
    let bad_restore =
        rgb_lib_wasm::wallet::restore_backup(&backup_bytes, "wrong_password", &restored_dir).await;
    assert!(bad_restore.is_err(), "Wrong password should fail");

    // Correct password should succeed
    let mut restored = restore_and_load(&backup_bytes, password, &restored_dir, &keys).await;

    // Verify state after restore
    let assets_after = restored.list_assets(vec![AssetSchema::Nia]).unwrap();
    let nia_after = assets_after.nia.unwrap();
    assert!(
        nia_after.iter().any(|a| a.ticker == "TEST"),
        "NIA asset should survive backup/restore"
    );

    let balance_after = restored.get_btc_balance(None, true).await.unwrap();
    let total_after_restore = balance_after.vanilla.settled
        + balance_after.vanilla.future
        + balance_after.colored.settled
        + balance_after.colored.future;
    assert!(
        total_after_restore > 0,
        "BTC balance should survive backup/restore"
    );

    // IFA units and inflation rights survive the restore
    let restored_ifa = restored
        .list_assets(vec![AssetSchema::Ifa])
        .unwrap()
        .ifa
        .unwrap()
        .into_iter()
        .find(|a| a.asset_id == ifa.asset_id)
        .expect("IFA asset should survive backup/restore");
    assert_eq!(restored_ifa.balance, ifa_before_backup.balance);
    assert_eq!(restored_ifa.max_supply, ifa_before_backup.max_supply);
    assert_eq!(
        restored_ifa.known_circulating_supply,
        ifa_before_backup.known_circulating_supply
    );

    // The restored RGB state must allow a new inflation
    let online_r = restored.go_online(go_online_options(false)).await.unwrap();
    full_sync(&mut restored, &online_r).await;
    let unsigned_inflate = restored
        .inflate_begin(
            online_r.clone(),
            ifa.asset_id.clone(),
            vec![200],
            1,
            1,
            false,
        )
        .await
        .unwrap()
        .psbt;
    let signed_inflate = restored.sign_psbt(unsigned_inflate, None).unwrap();
    restored
        .inflate_end(online_r.clone(), signed_inflate)
        .await
        .unwrap();
    let restored_ifa_balance = restored.get_asset_balance(ifa.asset_id.clone()).unwrap();
    assert_eq!(
        restored_ifa_balance.future,
        ifa_before_backup.balance.future + 200
    );

    // VSS Cloud Backup: full round-trip against real server
    use bdk_wallet::bitcoin::secp256k1::{Secp256k1 as Secp, rand::rngs::OsRng as SecpRng};
    use rgb_lib_wasm::wallet::vss::VssBackupConfig;

    let secp = Secp::new();
    let (signing_key, _) = secp.generate_keypair(&mut SecpRng);
    let (encryption_key, _) = secp.generate_keypair(&mut SecpRng);
    let store_id = format!("test-wallet-{}", js_sys::Date::now() as u64);

    let vss_config = VssBackupConfig::new(
        utils::VSS_SERVER_URL.to_string(),
        store_id.clone(),
        signing_key,
        encryption_key,
    );
    wallet.configure_vss_backup(&vss_config);

    // Check info before backup
    wallet.get_address().unwrap();
    let info_before = wallet.backup_store_info().await.unwrap();
    assert!(!info_before.backup_exists, "No backup should exist yet");
    assert!(info_before.backup_required, "Backup should be required");

    // Upload backup
    let version = wallet.backup_to_store().await.unwrap();
    assert!(version > 0, "Backup version should be positive");
    // backup_to_store saves its time
    let (saved, _) = saved_wallet(&wallet).await;
    assert!(!saved.backup_info().unwrap());
    drop(saved);

    // Check info after backup
    let info_after = wallet.backup_store_info().await.unwrap();
    assert!(info_after.backup_exists, "Backup should exist after upload");
    assert!(info_after.server_version.is_some());

    // Restore from VSS into a fresh wallet with the same keys
    let mut vss_restored = Wallet::new(
        WalletData {
            data_dir: "/tmp/rgb_integration_vss_restored".to_string(),
            ..wd
        },
        keys.clone(),
    )
    .await
    .unwrap();
    let has_test_nia = |w: &Wallet| {
        w.list_assets(vec![AssetSchema::Nia])
            .unwrap()
            .nia
            .is_some_and(|nia| nia.iter().any(|a| a.ticker == "TEST"))
    };
    let btc_total = async |w: &mut Wallet| {
        let b = w.get_btc_balance(None, true).await.unwrap();
        b.vanilla.settled + b.vanilla.future + b.colored.settled + b.colored.future
    };
    assert!(!has_test_nia(&vss_restored));
    assert_eq!(btc_total(&mut vss_restored).await, 0);
    vss_restored.configure_vss_backup(&vss_config);
    // The restore asks for persistent storage
    js_sys::Function::new_no_args(
        "globalThis.__persistCalls = 0;
        navigator.storage.persist = function () {
            globalThis.__persistCalls += 1;
            return Promise.resolve(false);
        };",
    )
    .call0(&wasm_bindgen::JsValue::NULL)
    .unwrap();
    vss_restored.restore_from_store().await.unwrap();
    let persist_calls = js_sys::Reflect::get(&js_sys::global(), &"__persistCalls".into())
        .unwrap()
        .as_f64()
        .unwrap();
    js_sys::Function::new_no_args("delete navigator.storage.persist;")
        .call0(&wasm_bindgen::JsValue::NULL)
        .unwrap();
    assert_eq!(
        persist_calls, 1.0,
        "restore_from_store should request persistent storage"
    );

    assert!(
        has_test_nia(&vss_restored),
        "NIA asset should survive VSS backup/restore"
    );
    assert!(
        btc_total(&mut vss_restored).await > 0,
        "BTC balance should survive VSS backup/restore"
    );

    // A wrong encryption key fails to decrypt
    let (wrong_key, _) = secp.generate_keypair(&mut SecpRng);
    let wrong_config = VssBackupConfig::new(
        utils::VSS_SERVER_URL.to_string(),
        store_id.clone(),
        signing_key,
        wrong_key,
    );
    wallet.configure_vss_backup(&wrong_config);
    let err = wallet.restore_from_store().await.unwrap_err();
    assert_eq!(
        err,
        Error::BackupStoreError {
            details: "Decryption failed: wrong encryption key or corrupted data".to_string()
        }
    );

    // Restore correct config for cleanup
    wallet.configure_vss_backup(&vss_config);

    // ensure_initial_backup: uploads when the wallet has unsaved changes,
    // no-ops when it does not.
    let fresh_store_id = format!("test-wallet-init-{}", js_sys::Date::now() as u64);
    let fresh_config = VssBackupConfig::new(
        utils::VSS_SERVER_URL.to_string(),
        fresh_store_id,
        signing_key,
        encryption_key,
    );
    vss_restored.configure_vss_backup(&fresh_config);
    vss_restored.get_address().unwrap();
    let initial = vss_restored.ensure_initial_backup().await.unwrap();
    assert!(
        initial.is_some(),
        "ensure_initial_backup must upload when changes are pending"
    );
    let noop = vss_restored.ensure_initial_backup().await.unwrap();
    assert!(
        noop.is_none(),
        "ensure_initial_backup must no-op right after a backup"
    );

    // A failed upload is recorded and surfaces in backup_store_info; the next
    // successful one clears it.
    let dead_config = VssBackupConfig::new(
        "http://127.0.0.1:9/vss".to_string(),
        "dead-store".to_string(),
        signing_key,
        encryption_key,
    );
    wallet.configure_vss_backup(&dead_config);
    assert!(wallet.backup_to_store().await.is_err());
    // a failed upload saves its backup times
    let (saved, _) = saved_wallet(&wallet).await;
    assert_eq!(saved.backup_info(), wallet.backup_info());
    drop(saved);
    wallet.configure_vss_backup(&vss_config);
    let info_err = wallet.backup_store_info().await.unwrap();
    assert!(
        info_err.last_backup_error.is_some(),
        "failed upload must be visible in backup_store_info"
    );
    let _ = wallet.backup_to_store().await.unwrap();
    let info_ok = wallet.backup_store_info().await.unwrap();
    assert!(
        info_ok.last_backup_error.is_none(),
        "successful upload must clear the recorded error"
    );

    // disable_backup_store: verify it doesn't crash
    wallet.disable_backup_store();

    // Receive API tests (after send, since blind_receive locks NIA UTXO)
    let blind_exp = default_rcv_expiration();
    let blind_recv = blind_rcv(
        &mut wallet,
        &online,
        Some(nia.asset_id.clone()),
        Assignment::Fungible(100),
        blind_exp,
        vec![transport.clone()],
    )
    .await
    .unwrap();
    assert!(!blind_recv.invoice.is_empty());
    assert!(!blind_recv.recipient_id.is_empty());
    assert_eq!(blind_recv.expiration_timestamp, blind_exp);

    let witness_exp = default_rcv_expiration();
    let witness_recv = witness_rcv(
        &mut wallet,
        &online,
        None,
        Assignment::Any,
        witness_exp,
        vec![transport.clone()],
    )
    .await
    .unwrap();
    assert!(!witness_recv.invoice.is_empty());
    assert_eq!(witness_recv.expiration_timestamp, witness_exp);

    // fail_transfers: no pending transfers to fail — should succeed with false
    let failed = wallet
        .fail_transfers(online.clone(), None, false, true)
        .await
        .unwrap();
    assert!(!failed, "No pending transfers to fail should return false");

    // delete_transfers: no failed transfers to delete — should succeed with false
    let deleted = wallet.delete_transfers(None, false).unwrap();
    assert!(
        !deleted,
        "No failed transfers to delete should return false"
    );
}

#[wasm_bindgen_test]
async fn test_go_online_other_network() {
    let (wd, keys) = test_wallet_data(vec![AssetSchema::Nia]);
    let mut wallet = Wallet::new(
        WalletData {
            bitcoin_network: BitcoinNetwork::Testnet,
            ..wd
        },
        keys,
    )
    .await
    .unwrap();
    let result = wallet.go_online(go_online_options(false)).await;
    assert!(
        matches!(&result, Err(Error::InvalidIndexer { details }) if details == "resolver is for another chain-network pair"),
        "a testnet wallet must be refused by a regtest indexer, got: {result:?}"
    );
}

#[wasm_bindgen_test]
async fn test_sync_after_block_sees_new_utxo() {
    spy_esplora_cache();
    let (wd, keys) = test_wallet_data(vec![AssetSchema::Nia]);
    let mut wallet = Wallet::new(wd, keys).await.unwrap();
    let online = wallet.go_online(go_online_options(false)).await.unwrap();
    let addr = wallet.get_address().unwrap();
    full_sync(&mut wallet, &online).await;

    fund_address(&addr, "0.001").await;
    wait_for_esplora_sync().await;
    full_sync(&mut wallet, &online).await;
    assert_eq!(
        wallet
            .get_btc_balance(None, true)
            .await
            .unwrap()
            .vanilla
            .settled,
        100_000
    );

    let modes = esplora_cache_modes();
    assert!(
        !modes.is_empty() && modes.iter().all(|m| m == "no-store"),
        "esplora fetch cache modes: {modes:?}"
    );
}

#[wasm_bindgen_test]
async fn test_restored_wallet_inflates_after_inflation() {
    let (wd, keys) = test_wallet_data(vec![AssetSchema::Ifa]);
    let mut wallet = Wallet::new(wd.clone(), keys.clone()).await.unwrap();
    let online = wallet.go_online(go_online_options(false)).await.unwrap();
    fund_and_sync(&mut wallet, &online, "1.0").await;
    create_utxos(&mut wallet, &online, 5).await;
    let ifa = wallet
        .issue_asset_ifa(
            Some("TIFA".to_string()),
            "Test IFA".to_string(),
            0,
            vec![1000],
            vec![5000],
            None,
            false,
            None,
            false,
        )
        .unwrap();

    let unsigned = wallet
        .inflate_begin(online.clone(), ifa.asset_id.clone(), vec![500], 1, 1, false)
        .await
        .unwrap()
        .psbt;
    let signed = wallet.sign_psbt(unsigned, None).unwrap();
    let inflate_txid = wallet
        .inflate_end(online.clone(), signed)
        .await
        .unwrap()
        .txid;
    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    full_sync(&mut wallet, &online).await;
    refresh(&mut wallet, &online).await;
    let height = wallet
        .get_tx_height(online.clone(), inflate_txid)
        .await
        .unwrap();

    let states = |w: &Wallet| -> Vec<(TransferKind, TransferStatus)> {
        w.list_transfers(AssetFilter::Id(ifa.asset_id.clone()), TransferScope::All)
            .unwrap()
            .into_iter()
            .map(|t| (t.kind, t.status))
            .collect()
    };
    let original = states(&wallet);
    let password = "test_password_123";
    let backup_bytes = wallet.backup(password).unwrap();

    let mut restored = restore_and_load(
        &backup_bytes,
        password,
        "/tmp/rgb_integration_restored_inflate",
        &keys,
    )
    .await;
    assert_eq!(
        states(&restored),
        original,
        "restored transfers must match the original"
    );

    let online_r = restored.go_online(go_online_options(false)).await.unwrap();
    full_sync(&mut restored, &online_r).await;
    let r = restored
        .inflate_begin(
            online_r.clone(),
            ifa.asset_id.clone(),
            vec![200],
            1,
            1,
            false,
        )
        .await;
    assert!(
        r.is_ok(),
        "restored inflate_begin: {:?}; inflation tx height: {height:?}; transfers: {original:?}",
        r.as_ref().err()
    );
    let signed_r = restored.sign_psbt(r.unwrap().psbt, None).unwrap();
    restored
        .inflate_end(online_r.clone(), signed_r)
        .await
        .unwrap();
    assert!(height.is_some(), "the inflation transaction must be mined");
}

#[wasm_bindgen_test]
async fn test_inflate_end_needs_no_indexer_after_broadcast() {
    let (wd, keys) = test_wallet_data(vec![AssetSchema::Ifa]);
    let mut wallet = Wallet::new(wd, keys).await.unwrap();
    let online = wallet.go_online(go_online_options(false)).await.unwrap();
    fund_and_sync(&mut wallet, &online, "1.0").await;
    create_utxos(&mut wallet, &online, 5).await;
    let ifa = wallet
        .issue_asset_ifa(
            Some("TIFA".to_string()),
            "Test IFA".to_string(),
            0,
            vec![1000],
            vec![5000],
            None,
            false,
            None,
            false,
        )
        .unwrap();
    let unsigned = wallet
        .inflate_begin(online.clone(), ifa.asset_id.clone(), vec![500], 1, 1, false)
        .await
        .unwrap()
        .psbt;
    let signed = wallet.sign_psbt(unsigned, None).unwrap();

    // esplora fails every call after the broadcast
    js_sys::Function::new_with_args(
        "url",
        "const orig = globalThis.fetch;
        globalThis.__failAfterBroadcast = { orig, seen: false };
        globalThis.fetch = function (input, init) {
            const href = input instanceof Request ? input.url : String(input);
            const method = (init && init.method) || (input instanceof Request ? input.method : 'GET');
            if (href.startsWith(url)) {
                if (globalThis.__failAfterBroadcast.seen) {
                    return Promise.reject(new TypeError('injected failure'));
                }
                if (method === 'POST' && href.endsWith('/tx')) {
                    globalThis.__failAfterBroadcast.seen = true;
                }
            }
            return orig.call(this, input, init);
        };",
    )
    .call1(&wasm_bindgen::JsValue::NULL, &ESPLORA_URL.into())
    .unwrap();
    let res = wallet.inflate_end(online.clone(), signed).await;
    js_sys::eval("globalThis.fetch = globalThis.__failAfterBroadcast.orig").unwrap();
    assert!(res.is_ok(), "{res:?}");
    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    full_sync(&mut wallet, &online).await;
    refresh(&mut wallet, &online).await;
    assert_eq!(
        wallet.get_asset_balance(ifa.asset_id).unwrap().settled,
        1500
    );
}

#[wasm_bindgen_test]
async fn test_go_online_checks_outputs_spent_after_backup() {
    let (wd, keys) = test_wallet_data(vec![AssetSchema::Nia]);
    let mut wallet = Wallet::new(wd.clone(), keys.clone()).await.unwrap();
    let online = wallet.go_online(go_online_options(false)).await.unwrap();
    fund_and_sync(&mut wallet, &online, "1.0").await;
    create_utxos(&mut wallet, &online, 1).await;
    wallet.go_online(go_online_options(false)).await.unwrap();
    let colored: Vec<String> = wallet
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .into_iter()
        .filter(|u| u.utxo.colorable && u.utxo.exists)
        .map(|u| u.utxo.outpoint.to_string())
        .collect();
    assert!(!colored.is_empty());
    let password = "test_password_123";
    let backup_bytes = wallet.backup(password).unwrap();

    // spend every output after the backup
    let (addr_wd, addr_keys) = test_wallet_data(vec![AssetSchema::Nia]);
    let addr = Wallet::new(addr_wd, addr_keys)
        .await
        .unwrap()
        .get_address()
        .unwrap();
    let unsigned = wallet
        .drain_to_begin(online.clone(), addr, 1, false)
        .await
        .unwrap();
    let signed = wallet.sign_psbt(unsigned, None).unwrap();
    let inputs: HashSet<String> = signed
        .parse::<Psbt>()
        .unwrap()
        .unsigned_tx
        .input
        .iter()
        .map(|i| i.previous_output.to_string())
        .collect();
    assert!(
        colored.iter().all(|o| inputs.contains(o)),
        "{colored:?} {inputs:?}"
    );
    wallet.drain_to_end(online.clone(), signed).await.unwrap();
    mine_blocks(1).await;

    let mut restored = restore_and_load(
        &backup_bytes,
        password,
        "/tmp/rgb_integration_restored_consistency",
        &keys,
    )
    .await;
    for _ in 0..2 {
        let res = restored.go_online(go_online_options(false)).await;
        assert!(
            matches!(res, Err(Error::Inconsistency { ref details })
                if details.starts_with("spent bitcoins with another wallet: ")
                    && colored.iter().all(|o| details.contains(o.as_str()))),
            "{res:?}"
        );
    }
    restored.go_online(go_online_options(true)).await.unwrap();
}

#[wasm_bindgen_test]
async fn test_go_online_skips_inputs_of_waiting_sends() {
    let transport = transport_endpoint();
    let (wd, keys) = test_wallet_data(vec![AssetSchema::Nia]);
    let mut wallet = Wallet::new(wd.clone(), keys.clone()).await.unwrap();
    let online = wallet.go_online(go_online_options(false)).await.unwrap();
    fund_and_sync(&mut wallet, &online, "1.0").await;
    create_utxos(&mut wallet, &online, 2).await;
    let asset = wallet
        .issue_asset_nia("OWN".to_string(), "Own spends".to_string(), 0, vec![1000])
        .unwrap();
    let (rcv_wd, rcv_keys) = test_wallet_data(vec![AssetSchema::Nia]);
    let mut rcv_wallet = Wallet::new(rcv_wd, rcv_keys).await.unwrap();
    let rcv_online = rcv_wallet
        .go_online(go_online_options(false))
        .await
        .unwrap();
    let receive_data = witness_rcv(
        &mut rcv_wallet,
        &rcv_online,
        None,
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport.clone()],
    )
    .await
    .unwrap();
    let recipient_map = HashMap::from([(
        asset.asset_id.clone(),
        vec![recipient(
            &receive_data.recipient_id,
            100,
            Some(1000),
            PROXY_URL,
        )],
    )]);
    let unsigned = wallet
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
    let signed = wallet.sign_psbt(unsigned, None).unwrap();
    let send_txid = psbt_txid(&signed);
    wallet.send_end(online.clone(), signed).await.unwrap();
    let password = "test_password_123";
    let backup_bytes = wallet.backup(password).unwrap();

    // the recipient broadcasts the send before the sender refreshes
    refresh(&mut rcv_wallet, &rcv_online).await;
    assert_eq!(
        transfer_of(&rcv_wallet, &receive_data.recipient_id).status,
        TransferStatus::WaitingConfirmations
    );
    mine_blocks(1).await;
    assert_eq!(
        transfer_of(&wallet, &receive_data.recipient_id).status,
        TransferStatus::WaitingCounterparty
    );
    wallet.go_online(go_online_options(false)).await.unwrap();

    // a drain before the refresh spends the send's change
    let addr = rcv_wallet.get_address().unwrap();
    let unsigned = wallet
        .drain_to_begin(online.clone(), addr, 1, false)
        .await
        .unwrap();
    let signed = wallet.sign_psbt(unsigned, None).unwrap();
    assert!(
        signed
            .parse::<Psbt>()
            .unwrap()
            .unsigned_tx
            .input
            .iter()
            .any(|i| i.previous_output.txid.to_string() == send_txid)
    );
    wallet.drain_to_end(online.clone(), signed).await.unwrap();
    mine_blocks(1).await;
    assert_eq!(
        transfer_of(&wallet, &receive_data.recipient_id).status,
        TransferStatus::WaitingCounterparty
    );
    wallet.go_online(go_online_options(false)).await.unwrap();

    // the check skips the inputs of a waiting send and does not check its change
    let mut restored = restore_and_load(
        &backup_bytes,
        password,
        "/tmp/rgb_integration_restored_own_spends",
        &keys,
    )
    .await;
    restored.go_online(go_online_options(false)).await.unwrap();
}

#[wasm_bindgen_test]
async fn test_sync_options_keychain_and_lookback() {
    let (wd, keys) = test_wallet_data(vec![AssetSchema::Nia]);
    let mut wallet = Wallet::new(wd, keys).await.unwrap();
    let online = wallet.go_online(go_online_options(true)).await.unwrap();
    let addresses: Vec<String> = (0..5).map(|_| wallet.get_address().unwrap()).collect();
    fund_address(&addresses[0], "0.001").await;
    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    let settled = async |wallet: &mut Wallet| {
        let balance = wallet.get_btc_balance(None, true).await.unwrap();
        balance.vanilla.settled
    };

    for strategy in [SyncStrategy::FullSync, SyncStrategy::FullScan] {
        let colored = SyncOptions {
            keychain: SyncKeychain::Colored,
            strategy,
        };
        wallet.sync(online.clone(), colored).await.unwrap();
        assert_eq!(settled(&mut wallet).await, 0);
    }
    // nothing is used yet: the lookback counts back from the last revealed address
    for (lookback, expected) in [(3, 0), (4, 100_000)] {
        let vanilla = SyncOptions {
            keychain: SyncKeychain::Vanilla { lookback },
            strategy: SyncStrategy::FastSync,
        };
        wallet.sync(online.clone(), vanilla).await.unwrap();
        assert_eq!(settled(&mut wallet).await, expected);
    }
}
