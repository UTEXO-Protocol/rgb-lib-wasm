//! Persistence and backup store tests that use crate internals.

mod persistence {
    use crate::wallet::test_bfa::utils;
    use std::collections::HashMap;
    use wasm_bindgen_test::*;

    use rgb_lib_wasm::keys::{WitnessVersion, generate_keys, restore_keys};
    use rgb_lib_wasm::wallet::idb_store::{load_snapshot, save_snapshot};
    use rgb_lib_wasm::wallet::{SinglesigKeys, Wallet, WalletData};
    use rgb_lib_wasm::{AssetSchema, Assignment, BitcoinNetwork, Error, TransferStatus};
    use utils::*;

    /// Test: a save at or below the stored sequence fails and keeps the snapshot.
    #[wasm_bindgen_test]
    async fn test_stale_save_errors_and_keeps_snapshot() {
        let (wd, sk) = flushed_empty_wallet("flush-stale").await;
        let key = Wallet::new(wd, sk).await.unwrap().idb_key();
        let mut s = load_snapshot(&key).await.unwrap().unwrap();
        let (w, seq) = (s.writer, s.sequence);
        assert!(save_snapshot(&key, &s, Some((w, seq))).await.is_err());
        s.sequence = seq - 1;
        assert!(save_snapshot(&key, &s, Some((w, seq))).await.is_err());
        let after = load_snapshot(&key).await.unwrap().unwrap();
        assert_eq!((after.writer, after.sequence), (w, seq));
    }

    /// Test: of two wallets that load the same snapshot, only the first to save writes.
    #[wasm_bindgen_test]
    async fn test_second_loader_cannot_overwrite_winner() {
        let (wd, sk) = flushed_empty_wallet("flush-two-loaders").await;
        let first = Wallet::new(wd.clone(), sk.clone()).await.unwrap();
        let second = Wallet::new(wd, sk).await.unwrap();
        first.flush().await.unwrap();
        let won = load_snapshot(&first.idb_key()).await.unwrap().unwrap();
        let (ww, ws) = (won.writer, won.sequence);
        for _ in 0..=ws {
            assert!(matches!(second.flush().await, Err(Error::Database { .. })));
        }
        let after = load_snapshot(&first.idb_key()).await.unwrap().unwrap();
        assert_eq!((after.writer, after.sequence), (ww, ws));

        // The writer saves again after a loader loads its snapshot.
        let keys = generate_keys(BitcoinNetwork::Regtest, WitnessVersion::Taproot);
        let (wd, sk) = test_wallet_data(
            &keys,
            vec![AssetSchema::Nia],
            &format!("/tmp/flush-writer-again-{}", js_sys::Date::now()),
        );
        let writer = Wallet::new(wd.clone(), sk.clone()).await.unwrap();
        writer.flush().await.unwrap();
        let loader = Wallet::new(wd, sk).await.unwrap();
        writer.flush().await.unwrap();
        let newer = load_snapshot(&writer.idb_key()).await.unwrap().unwrap();
        let (nw, ns) = (newer.writer, newer.sequence);
        for _ in 0..=ns {
            assert!(matches!(loader.flush().await, Err(Error::Database { .. })));
        }
        let after = load_snapshot(&writer.idb_key()).await.unwrap().unwrap();
        assert_eq!((after.writer, after.sequence), (nw, ns));
    }

    /// Test: `load` needs no network, and `new` with another network on the same key refuses.
    #[wasm_bindgen_test]
    async fn new_on_other_network_refuses() {
        let keys = generate_keys(BitcoinNetwork::Regtest, WitnessVersion::Taproot);
        let (regtest, sk) = test_wallet_data(
            &keys,
            vec![AssetSchema::Nia],
            &format!("/tmp/two-networks-{}", js_sys::Date::now()),
        );
        let testnet = WalletData {
            bitcoin_network: BitcoinNetwork::Testnet,
            ..regtest.clone()
        };
        let fp = &keys.master_fingerprint;

        let mut wallet = Wallet::new(regtest.clone(), sk.clone()).await.unwrap();
        wallet.get_address().unwrap();
        wallet.flush().await.unwrap();
        let key = format!("{}/{fp}", regtest.data_dir);
        drop(wallet);
        let stored = |s: rgb_lib_wasm::wallet::idb_store::WalletSnapshot| (s.writer, s.sequence);
        let before = stored(load_snapshot(&key).await.unwrap().unwrap());

        let loaded = Wallet::load(&regtest.data_dir, fp, None).await.unwrap();
        assert_eq!(
            loaded.get_wallet_data().bitcoin_network,
            BitcoinNetwork::Regtest
        );
        drop(loaded);

        // the same mnemonic on mainnet has the same key, and IFA is not allowed there
        let mainnet = WalletData {
            bitcoin_network: BitcoinNetwork::Mainnet,
            supported_schemas: vec![AssetSchema::Nia, AssetSchema::Ifa],
            ..regtest.clone()
        };
        let mainnet_keys = restore_keys(
            BitcoinNetwork::Mainnet,
            keys.mnemonic.to_string(),
            WitnessVersion::Taproot,
        )
        .unwrap();
        let mainnet_sk = SinglesigKeys::from_keys(&mainnet_keys, None);

        for (wd, sk) in [(testnet, sk), (mainnet, mainnet_sk)] {
            let res = Wallet::new(wd, sk).await;
            assert!(
                matches!(res, Err(Error::BitcoinNetworkMismatch)),
                "{:?}",
                res.err()
            );
        }
        assert_eq!(stored(load_snapshot(&key).await.unwrap().unwrap()), before);
    }

    /// Test: after the accepting refresh is flushed, IndexedDB holds the received contract.
    #[wasm_bindgen_test]
    async fn test_received_contract_survives_reload() {
        let keys_a = generate_keys(BitcoinNetwork::Regtest, WitnessVersion::Taproot);
        let keys_b = generate_keys(BitcoinNetwork::Regtest, WitnessVersion::Taproot);
        let (wd_a, sk_a) =
            test_wallet_data(&keys_a, vec![AssetSchema::Nia], "/tmp/persist_accept_a");
        let (wd_b, sk_b) =
            test_wallet_data(&keys_b, vec![AssetSchema::Nia], "/tmp/persist_accept_b");
        let mut wallet_a = Wallet::new(wd_a, sk_a).await.unwrap();
        let mut wallet_b = Wallet::new(wd_b.clone(), sk_b.clone()).await.unwrap();
        let online_a = wallet_a.go_online(go_online_options(false)).await.unwrap();
        let online_b = wallet_b.go_online(go_online_options(false)).await.unwrap();

        fund_and_sync(&mut wallet_a, &online_a, "1.0").await;
        fund_and_sync(&mut wallet_b, &online_b, "1.0").await;
        create_utxos(&mut wallet_a, &online_a, 5).await;
        create_utxos(&mut wallet_b, &online_b, 5).await;

        let asset = wallet_a
            .issue_asset_nia(
                "LDKT".to_string(),
                "LDK Transfer".to_string(),
                0,
                vec![1000],
            )
            .unwrap();
        let receive = witness_rcv(
            &mut wallet_b,
            &online_b,
            None,
            Assignment::Fungible(100),
            default_rcv_expiration(),
            vec![transport_endpoint(PROXY_URL)],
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
                Some(transport_endpoint(PROXY_URL)),
                None,
                false,
            )
            .await
            .unwrap()
            .psbt;
        let signed = wallet_a.sign_psbt(unsigned, None).unwrap();
        wallet_a.send_end(online_a, signed).await.unwrap();

        // the ACK post fails after the download
        rpc_fail(PROXY_URL, "ack.post");
        let _ = wallet_b.refresh(online_b, None, vec![], false).await;
        clear_rpc_hooks();
        drop(wallet_b);

        // after a reload the cached consignment completes the receive, with no download
        let mut wallet_b = Wallet::new(wd_b.clone(), sk_b.clone()).await.unwrap();
        let online_b = wallet_b.go_online(go_online_options(false)).await.unwrap();
        rpc_fail(PROXY_URL, "consignment.get");
        let refresh = wallet_b
            .refresh(online_b, None, vec![], false)
            .await
            .unwrap();
        clear_rpc_hooks();
        assert!(refresh.values().all(|r| r.failure.is_none()));
        assert_eq!(
            transfer_of(&wallet_b, &receive.recipient_id).status,
            TransferStatus::WaitingConfirmations
        );
        // the refresh imports the contract of the consignment
        let contract_ids = wallet_b.rgb_contract_ids().unwrap();
        assert_eq!(contract_ids.len(), 1);

        wallet_b.flush().await.unwrap();
        drop(wallet_b);
        let restored = Wallet::new(wd_b, sk_b).await.unwrap();
        assert_eq!(restored.rgb_contract_ids().unwrap(), contract_ids);
    }

    /// Test: a backup returns its bytes when only the save fails, and the save error stays.
    #[wasm_bindgen_test]
    async fn test_backup_returns_bytes_when_save_fails() {
        let keys = generate_keys(BitcoinNetwork::Regtest, WitnessVersion::Taproot);
        let (wd, sk) = test_wallet_data(
            &keys,
            vec![AssetSchema::Nia],
            &format!("/tmp/persist-bfail-{}", js_sys::Date::now()),
        );
        let mut wallet = Wallet::new(wd.clone(), sk.clone()).await.unwrap();
        wallet.flush().await.unwrap();
        let key = wallet.idb_key();
        let mut own = load_snapshot(&key).await.unwrap().unwrap();
        // another wallet saves, so IndexedDB refuses the writes of this one
        Wallet::new(wd, sk).await.unwrap().flush().await.unwrap();
        wallet.get_address().unwrap();
        assert!(
            poll_until(3000, || std::future::ready(
                wallet.last_save_error().is_some()
            ))
            .await,
            "the queued save did not fail"
        );
        let res = wallet.backup("pw");
        assert!(res.is_ok(), "backup returned {res:?} after a failed save");
        assert!(!wallet.backup_info().unwrap(), "backup time did not move");
        assert!(
            wallet.last_save_error().is_some(),
            "backup cleared the save error"
        );
        let res = wallet.get_address();
        assert!(
            matches!(res, Err(Error::Database { .. })),
            "get_address returned {res:?} after a failed save"
        );
        crate::utils::FAULT.with(|f| f.set(Some("get_address")));
        let res = wallet.get_address();
        assert!(
            matches!(&res, Err(Error::Database { details })
                if details.contains("IndexedDB keeps snapshot")
                    && details.contains("fault injected in get_address")),
            "{res:?}"
        );

        // put back a snapshot of this wallet, so its next save commits
        let stored = load_snapshot(&key).await.unwrap().unwrap();
        own.sequence = stored.sequence + 1;
        save_snapshot(&key, &own, Some((stored.writer, stored.sequence)))
            .await
            .unwrap();
        wallet.flush().await.unwrap();
        assert_eq!(wallet.last_save_error(), None);
    }
}

mod backup_store {
    use crate::wallet::test_bfa::utils;
    use wasm_bindgen_test::*;

    use BitcoinNetwork::Regtest;
    use bdk_wallet::bitcoin::secp256k1::{Secp256k1, SecretKey, rand::rngs::OsRng};
    use rgb_lib_wasm::keys::{WitnessVersion, generate_keys};
    use rgb_lib_wasm::wallet::backup_store::{BACKUP_NAMESPACE, KvStore, backup_key};
    use rgb_lib_wasm::wallet::idb_store::{load_snapshot, save_snapshot};
    use rgb_lib_wasm::wallet::vss::{VssBackupConfig, VssStore};
    use rgb_lib_wasm::wallet::{AssetFilter, SinglesigKeys, TransferScope, Wallet};
    use rgb_lib_wasm::{Assignment, BitcoinNetwork, Error, ReceiveAmountPolicy};
    use utils::{
        PROXY_URL, VSS_SERVER_URL, config_data, default_rcv_expiration, go_online_options,
        transport_endpoint,
    };

    struct VssFixture {
        store: VssStore,
        config: VssBackupConfig,
        key: SecretKey,
    }

    impl VssFixture {
        fn new() -> Self {
            let (key, public_key) = Secp256k1::new().generate_keypair(&mut OsRng);
            let config = VssBackupConfig::new(
                VSS_SERVER_URL.to_string(),
                format!("restore-checks-{public_key}"),
                key,
            );
            Self {
                store: VssStore::new(&config),
                config,
                key,
            }
        }

        async fn blob(&self, fingerprint: &str) -> Vec<u8> {
            let key = backup_key(fingerprint, BitcoinNetwork::Regtest);
            let stored = self.store.read(BACKUP_NAMESPACE, &key).await;
            stored.unwrap().unwrap().value
        }

        async fn put(&self, fingerprint: &str, blob: Vec<u8>) {
            let key = backup_key(fingerprint, BitcoinNetwork::Regtest);
            let stored = self.store.read(BACKUP_NAMESPACE, &key).await;
            let version = stored.unwrap().unwrap().version;
            self.store
                .write(BACKUP_NAMESPACE, &key, blob, Some(version))
                .await
                .unwrap();
        }

        async fn payload(&self, fingerprint: &str) -> serde_json::Value {
            let plain =
                vss_client_lib::backup::open(&self.blob(fingerprint).await, fingerprint, &self.key)
                    .unwrap();
            serde_json::from_slice(&plain).unwrap()
        }
    }

    async fn wallet_with_vss_backup() -> (Wallet, VssFixture) {
        let wd = config_data("vss", Regtest);
        let keys = generate_keys(Regtest, WitnessVersion::Taproot);
        let sk = SinglesigKeys::from_keys(&keys, None);
        let mut wallet = Wallet::new(wd, sk).await.unwrap();
        let store = VssFixture::new();
        wallet.configure_vss_backup(&store.config);
        wallet.backup_to_store().await.unwrap();
        (wallet, store)
    }

    async fn witness_receive_on(wallet: &mut Wallet) -> String {
        let online = wallet.go_online(go_online_options(true)).await.unwrap();
        wallet
            .witness_receive(
                Some(online),
                None,
                Assignment::Any,
                ReceiveAmountPolicy::Whatever,
                default_rcv_expiration(),
                vec![transport_endpoint(PROXY_URL)],
                1,
                None,
                None,
                None,
            )
            .await
            .unwrap()
            .recipient_id
    }

    fn has_transfer(wallet: &Wallet, recipient_id: &str) -> bool {
        wallet
            .list_transfers(AssetFilter::None, TransferScope::All)
            .unwrap()
            .iter()
            .any(|t| t.recipient_id.as_deref() == Some(recipient_id))
    }

    /// A VSS store that holds another wallet's state does not restore.
    #[wasm_bindgen_test]
    async fn test_vss_restore_refuses_other_wallet_state() {
        let (mut a, store_a) = wallet_with_vss_backup().await;
        let recv_id = witness_receive_on(&mut a).await;
        let (b, store_b) = wallet_with_vss_backup().await;

        let mut payload = store_b.payload(&b.get_keys().master_fingerprint).await;
        payload["bdk_changeset"] = serde_json::Value::Null;
        let fingerprint = a.get_keys().master_fingerprint;
        let plain = serde_json::to_vec(&payload).unwrap();
        let blob = vss_client_lib::backup::seal(&plain, &fingerprint, &store_a.key)
            .unwrap()
            .bytes;
        store_a.put(&fingerprint, blob).await;

        let result = a.restore_from_store().await;
        assert!(result.is_err(), "restore of a tampered store succeeded");
        assert!(has_transfer(&a, &recv_id));
    }

    #[wasm_bindgen_test]
    async fn test_vss_restore_refuses_unencrypted_data() {
        let (mut wallet, store) = wallet_with_vss_backup().await;
        let payload = store.payload(&wallet.get_keys().master_fingerprint).await;
        let mut blob = vec![1];
        blob.extend([0; 51]);
        blob.extend(serde_json::to_vec(&payload).unwrap());
        store.put(&wallet.get_keys().master_fingerprint, blob).await;
        let err = wallet.restore_from_store().await.unwrap_err();
        assert!(
            matches!(err, Error::BackupStoreError { .. } | Error::InvalidBackup),
            "{err:?}"
        );
    }

    #[wasm_bindgen_test]
    async fn test_vss_restore_refuses_other_fingerprint() {
        let (mut wallet, store) = wallet_with_vss_backup().await;
        let payload = store.payload(&wallet.get_keys().master_fingerprint).await;
        let other =
            generate_keys(BitcoinNetwork::Regtest, WitnessVersion::Taproot).master_fingerprint;
        let plain = serde_json::to_vec(&payload).unwrap();
        store
            .put(
                &wallet.get_keys().master_fingerprint,
                vss_client_lib::backup::seal(&plain, &other, &store.key)
                    .unwrap()
                    .bytes,
            )
            .await;
        let err = wallet.restore_from_store().await.unwrap_err();
        assert!(matches!(err, Error::FingerprintMismatch), "{err:?}");
    }

    type Slot =
        std::rc::Rc<std::cell::RefCell<Option<rgb_lib_wasm::wallet::idb_store::WalletSnapshot>>>;

    fn js_err(e: Error) -> wasm_bindgen::JsValue {
        let err = js_sys::Error::new(&e.to_string());
        if matches!(e, Error::BackupStoreVersionConflict { .. }) {
            js_sys::Reflect::set(&err, &"code".into(), &"CONFLICT".into()).unwrap();
        }
        err.into()
    }

    /// A JS store over a VSS store. When `lose` is set, the next write loses its response.
    /// That write first copies the stored snapshot of `capture` into its slot.
    fn js_store(
        vss: std::rc::Rc<VssStore>,
        lose: std::rc::Rc<std::cell::Cell<bool>>,
        capture: Option<(String, Slot)>,
    ) -> wasm_bindgen::JsValue {
        use js_sys::{Object, Promise, Reflect, Uint8Array};
        use wasm_bindgen::JsValue;
        use wasm_bindgen::closure::Closure;
        use wasm_bindgen_futures::future_to_promise;

        let obj = Object::new();
        let v = vss.clone();
        let read =
            Closure::<dyn FnMut(String, String) -> Promise>::new(move |ns: String, key: String| {
                let v = v.clone();
                future_to_promise(async move {
                    let Some(s) = v.read(&ns, &key).await.map_err(js_err)? else {
                        return Ok(JsValue::NULL);
                    };
                    let o = Object::new();
                    Reflect::set(&o, &"value".into(), &Uint8Array::from(&s.value[..]))?;
                    Reflect::set(&o, &"version".into(), &(s.version as f64).into())?;
                    Ok(o.into())
                })
            });
        let v = vss.clone();
        let write = Closure::<dyn FnMut(String, String, Uint8Array, JsValue) -> Promise>::new(
            move |ns: String, key: String, value: Uint8Array, expected: JsValue| {
                let (v, lose, capture) = (v.clone(), lose.clone(), capture.clone());
                future_to_promise(async move {
                    if let Some((idb_key, slot)) = capture.filter(|_| lose.get()) {
                        *slot.borrow_mut() = load_snapshot(&idb_key).await.unwrap();
                    }
                    let expected = i64::try_from(expected).ok();
                    let version = v
                        .write(&ns, &key, value.to_vec(), expected)
                        .await
                        .map_err(js_err)?;
                    if lose.replace(false) {
                        return Err(js_sys::Error::new("response lost").into());
                    }
                    Ok((version as f64).into())
                })
            },
        );
        // The recovery tests never remove or list.
        let unused = js_sys::Function::new_no_args("throw new Error('unused')");
        for (name, f) in [
            ("read", read.into_js_value()),
            ("write", write.into_js_value()),
            ("remove", unused.clone().into()),
            ("list", unused.into()),
        ] {
            Reflect::set(&obj, &name.into(), &f).unwrap();
        }
        obj.into()
    }

    fn configure_js_store(wallet: &mut Wallet, store: wasm_bindgen::JsValue, key: SecretKey) {
        let store = rgb_lib_wasm::wallet::backup_store::JsKvStore::new(store).unwrap();
        wallet.configure_backup_store(Box::new(store), "js-vss", key);
    }

    /// Load the wallet again, check the unsettled attempt and the backup info, then upload.
    async fn reload_and_settle(
        data_dir: &str,
        fp: &str,
        vss: std::rc::Rc<VssStore>,
        key: SecretKey,
        (attempt, info): (&str, &serde_json::Value),
    ) {
        let mut wallet = Wallet::load(data_dir, fp, None).await.unwrap();
        let id = rgb_lib_wasm::wallet::backup_store::store_label("app", &["js-vss"]);
        configure_js_store(&mut wallet, js_store(vss, Default::default(), None), key);
        assert_eq!(wallet.backup_store.as_ref().unwrap().id, id);
        assert_eq!(wallet.backup_attempts.borrow()[&id], [attempt]);
        let saved = wallet.database.get_backup_info().unwrap();
        assert_eq!(&serde_json::to_value(saved).unwrap(), info);
        assert_eq!(wallet.backup_versions.borrow()[&id], 1);
        let info = wallet.backup_store_info().await.unwrap();
        assert!(info.backup_required);
        assert_eq!(info.server_version, Some(2));
        assert_eq!(wallet.backup_to_store().await.unwrap(), 3);
        assert!(!wallet.backup_store_info().await.unwrap().backup_required);
    }

    /// Upload once, then upload again with a lost write response.
    /// Return the stored attempt id and the backup info from before the second upload.
    async fn upload_with_lost_response(
        wallet: &mut Wallet,
        vss: &std::rc::Rc<VssStore>,
        key: SecretKey,
        capture: Option<(String, Slot)>,
    ) -> (String, serde_json::Value) {
        let lose: std::rc::Rc<std::cell::Cell<bool>> = Default::default();
        configure_js_store(wallet, js_store(vss.clone(), lose.clone(), capture), key);
        assert_eq!(wallet.backup_to_store().await.unwrap(), 1);
        wallet.update_backup_info(false).unwrap();
        let pre = serde_json::to_value(wallet.database.get_backup_info().unwrap()).unwrap();
        lose.set(true);
        let err = wallet.backup_to_store().await.unwrap_err();
        assert!(matches!(err, Error::BackupStoreError { .. }), "{err:?}");
        let fp = wallet.get_keys().master_fingerprint;
        let stored = vss
            .read(BACKUP_NAMESPACE, &backup_key(&fp, Regtest))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.version, 2);
        let attempt = vss_client_lib::backup::blob_id(&stored.value).unwrap();
        (attempt, pre)
    }

    #[wasm_bindgen_test]
    async fn test_vss_js_store_lost_write_response() {
        let fx = VssFixture::new();
        let vss = std::rc::Rc::new(fx.store);
        let wd = config_data("vss", Regtest);
        let keys = generate_keys(Regtest, WitnessVersion::Taproot);
        let mut wallet = Wallet::new(wd.clone(), SinglesigKeys::from_keys(&keys, None))
            .await
            .unwrap();
        let attempt = upload_with_lost_response(&mut wallet, &vss, fx.key, None).await;
        drop(wallet);
        reload_and_settle(
            &wd.data_dir,
            &keys.master_fingerprint,
            vss,
            fx.key,
            (&attempt.0, &attempt.1),
        )
        .await;
    }

    #[wasm_bindgen_test]
    async fn test_vss_js_store_reload_during_write() {
        let fx = VssFixture::new();
        let vss = std::rc::Rc::new(fx.store);
        let wd = config_data("vss", Regtest);
        let keys = generate_keys(Regtest, WitnessVersion::Taproot);
        let mut wallet = Wallet::new(wd.clone(), SinglesigKeys::from_keys(&keys, None))
            .await
            .unwrap();
        let idb_key = wallet.idb_key();
        let slot = Slot::default();
        let attempt = upload_with_lost_response(
            &mut wallet,
            &vss,
            fx.key,
            Some((idb_key.clone(), slot.clone())),
        )
        .await;
        drop(wallet);
        // The page reloads with the snapshot that was stored during the write.
        let mut captured = slot.borrow_mut().take().unwrap();
        captured.sequence = load_snapshot(&idb_key).await.unwrap().unwrap().sequence + 1;
        save_snapshot(&idb_key, &captured, None).await.unwrap();
        reload_and_settle(
            &wd.data_dir,
            &keys.master_fingerprint,
            vss,
            fx.key,
            (&attempt.0, &attempt.1),
        )
        .await;
    }

    #[wasm_bindgen_test]
    async fn test_vss_restores_b99ebfb_backup() {
        let key =
            SecretKey::from_slice(&std::array::from_fn::<u8, 32, _>(|i| i as u8 + 1)).unwrap();
        let (_, public_key) = Secp256k1::new().generate_keypair(&mut OsRng);
        let store_id = format!("b99ebfb-{public_key}");
        let cfg = VssBackupConfig::new(VSS_SERVER_URL.to_string(), store_id, key);
        let blob = include_bytes!("../../tests/fixtures/vss/b99ebfb-row-value.bin").to_vec();
        let written = VssStore::new(&cfg)
            .write("backup", "wallet/73c5da0a/Regtest", blob, None)
            .await
            .unwrap();
        assert_eq!(written, 1);
        let mnemonic = format!("{}about", "abandon ".repeat(11));
        let keys =
            rgb_lib_wasm::keys::restore_keys(Regtest, mnemonic, WitnessVersion::Taproot).unwrap();
        let mut wallet = Wallet::new(
            config_data("b99ebfb", Regtest),
            SinglesigKeys::from_keys(&keys, None),
        )
        .await
        .unwrap();
        wallet.configure_vss_backup(&cfg);
        wallet.restore_from_store().await.unwrap();
        let info = wallet.database.get_backup_info().unwrap().unwrap();
        assert_eq!(info.last_backup_timestamp, "1797284811099000000");
        assert_eq!(wallet.backup_to_store().await.unwrap(), 2);
    }

    #[wasm_bindgen_test]
    async fn test_vss_list_reads_every_page() {
        let store = VssFixture::new().store.with_list_page_size(1);
        for key in ["a", "b", "c"] {
            store.write("paging", key, vec![], None).await.unwrap();
        }
        let mut keys = store.list("paging").await.unwrap();
        keys.sort();
        assert_eq!(keys, ["a", "b", "c"]);
    }

    #[wasm_bindgen_test]
    async fn config_load_fingerprint_mismatch_fail() {
        let wd = config_data("fingerprint", Regtest);
        let (keys_1, keys_2) = (
            generate_keys(Regtest, WitnessVersion::Taproot),
            generate_keys(Regtest, WitnessVersion::Taproot),
        );
        let wallet_1 = Wallet::new(wd.clone(), SinglesigKeys::from_keys(&keys_1, None))
            .await
            .unwrap();
        let key_2 = format!("{}/{}", wd.data_dir, keys_2.master_fingerprint);
        let mut snapshot = load_snapshot(&wallet_1.idb_key()).await.unwrap().unwrap();
        save_snapshot(&key_2, &snapshot, None).await.unwrap();

        let err = Wallet::load(&wd.data_dir, &keys_2.master_fingerprint, None)
            .await
            .err()
            .unwrap();
        assert!(matches!(err, Error::FingerprintMismatch), "{err:?}");

        // the version check comes first
        snapshot.manifest.version = 2;
        snapshot.sequence += 1;
        save_snapshot(&key_2, &snapshot, None).await.unwrap();
        let err = Wallet::load(&wd.data_dir, &keys_2.master_fingerprint, None)
            .await
            .err()
            .unwrap();
        assert!(
            matches!(err, Error::UnsupportedWalletManifestVersion { ref version } if version == "2"),
            "{err:?}"
        );
    }

    /// The assets, the token and the media of a wallet, with its media directory masked.
    fn view(w: &Wallet, uda: &str) -> (String, std::collections::HashMap<String, Vec<u8>>) {
        let token = w.get_asset_metadata(uda.to_string()).unwrap().token;
        let json = serde_json::to_string(&(w.list_assets(vec![]).unwrap(), token)).unwrap();
        let dir = w.get_media_dir().to_string_lossy().to_string();
        (json.replace(&dir, "<media>"), w.media.borrow().clone())
    }

    // rgb-lib backup and restore, with a UDA and a CFA
    #[wasm_bindgen_test]
    async fn uda_cfa_recovery() {
        use crate::wallet::test_bfa::{funded_wallet, send, settle_both, wallet_data};
        use rgb_lib_wasm::AssetSchema::{Cfa, Nia, Uda};
        use rgb_lib_wasm::wallet::WalletData;
        let wd = WalletData {
            supported_schemas: vec![Nia, Uda, Cfa],
            ..config_data("udarec", Regtest)
        };
        let keys = generate_keys(Regtest, WitnessVersion::Taproot);
        let sk = SinglesigKeys::from_keys(&keys, None);
        let (mut w, _) = funded_wallet((wd.clone(), sk.clone()), 5).await;
        let uda = w
            .issue_asset_uda(
                "UDA".into(),
                "Unique".into(),
                Some("d".into()),
                0,
                Some(b"rc-p".to_vec()),
                vec![b"rc-a".to_vec()],
            )
            .unwrap()
            .asset_id;
        let cfa = w
            .issue_asset_cfa("C".into(), None, 0, vec![1000], Some(b"rc-c".to_vec()))
            .unwrap()
            .asset_id;
        let expected = view(&w, &uda);
        let token = w.get_asset_metadata(uda.clone()).unwrap().token.unwrap();
        assert_eq!(token.attachments.len(), 1);
        assert_eq!(expected.1[&token.attachments[&0].digest], b"rc-a");
        assert_eq!(expected.1.len(), 3);

        let bytes = w.backup("pw").unwrap();
        let store = VssFixture::new();
        w.configure_vss_backup(&store.config);
        w.backup_to_store().await.unwrap();
        w.flush().await.unwrap();

        let (c, _) = utils::saved_wallet(&w).await;
        assert_eq!(view(&c, &uda), expected);
        drop(c);
        let mut d =
            utils::restore_and_load(&bytes, "pw", &format!("{}-restored", wd.data_dir), &sk).await;
        assert_eq!(view(&d, &uda), expected);
        let mut e = Wallet::new(
            WalletData {
                data_dir: format!("{}-store", wd.data_dir),
                ..wd
            },
            sk,
        )
        .await
        .unwrap();
        e.configure_vss_backup(&store.config);
        e.restore_from_store().await.unwrap();
        assert_eq!(view(&e, &uda), expected);

        let d_on = d.go_online(go_online_options(false)).await.unwrap();
        let e_on = e.go_online(go_online_options(false)).await.unwrap();
        let (mut r, r_on) = funded_wallet(wallet_data(vec![Uda, Cfa]), 3).await;
        send(&mut d, &d_on, &mut r, &r_on, &uda, Assignment::NonFungible).await;
        settle_both(&mut d, &d_on, &mut r, &r_on).await;
        utils::full_sync(&mut e, &e_on).await;
        send(
            &mut e,
            &e_on,
            &mut r,
            &r_on,
            &cfa,
            Assignment::Fungible(400),
        )
        .await;
        settle_both(&mut e, &e_on, &mut r, &r_on).await;
        assert_eq!(r.get_asset_balance(uda).unwrap().settled, 1);
        assert_eq!(r.get_asset_balance(cfa.clone()).unwrap().settled, 400);
        assert_eq!(e.get_asset_balance(cfa).unwrap().settled, 600);
    }
}
