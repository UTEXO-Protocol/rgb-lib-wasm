use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_test::*;

wasm_bindgen_test_configure!(run_in_browser);

use rgb_lib_wasm::bdk_wallet::bitcoin::secp256k1::{Secp256k1, SecretKey, rand::rngs::OsRng};
use rgb_lib_wasm::keys::{WitnessVersion, generate_keys};
use rgb_lib_wasm::wallet::backup_store::{JsKvStore, KvStore, StoredValue};
use rgb_lib_wasm::wallet::vss::{VssBackupConfig, VssStore};
use rgb_lib_wasm::wallet::{
    AssetFilter, DatabaseType, ExportedContract, Online, ReceiveData, SinglesigKeys, TransferScope,
    WalletData, WalletDescriptors,
};
use rgb_lib_wasm::{AssetSchema, Assignment, BitcoinNetwork};
use rgb_lib_wasm_bindings::{
    JsAbortSignal, WasmAddress, WasmInvoice, WasmRecipientInfo, WasmTransportEndpoint, WasmWallet,
    check_indexer_url, check_proxy_url, exported_contract_to_js, fill_spv_proofs,
    inspect_consignment, inspect_fascia, max_expiration_secs, validate_consignment,
};

async fn wallet() -> WasmWallet {
    wallet_with_schemas(vec![AssetSchema::Nia]).await
}

async fn wallet_with_schemas(supported_schemas: Vec<AssetSchema>) -> WasmWallet {
    let (wd, keys) = wallet_json(supported_schemas);
    WasmWallet::create(js(&wd), js(&keys)).await.unwrap()
}

fn wallet_json(supported_schemas: Vec<AssetSchema>) -> (String, String) {
    let keys = generate_keys(BitcoinNetwork::Regtest, WitnessVersion::Taproot);
    let wd = WalletData {
        data_dir: "/tmp/rgb_bindings_test".to_string(),
        bitcoin_network: BitcoinNetwork::Regtest,
        database_type: DatabaseType::Sqlite,
        max_allocations_per_utxo: 5,
        supported_schemas,
        allow_reckless_schemas: false,
        address_reuse_vanilla: false,
        address_reuse_colored_auto: false,
    };
    (
        serde_json::to_string(&wd).unwrap(),
        serde_json::to_string(&SinglesigKeys::from_keys(&keys, None)).unwrap(),
    )
}

/// Parse a JSON string into a JS object.
fn js(json: &str) -> JsValue {
    js_sys::JSON::parse(json).unwrap()
}

/// Return an IndexerConfig object for an esplora URL.
fn config(url: &str) -> JsValue {
    js(&format!(r#"{{"Esplora":{{"url":"{url}"}}}}"#))
}

/// Return the JS class name of `v`.
fn class_name(v: &JsValue) -> String {
    prop(&prop(v, "constructor"), "name").as_string().unwrap()
}

/// Construct the JS class of `v` with `args`.
fn construct(v: &JsValue, args: &[JsValue]) -> Result<JsValue, JsValue> {
    let class: js_sys::Function = prop(v, "constructor").dyn_into().unwrap();
    js_sys::Reflect::construct(&class, &args.iter().collect())
}

/// Call the JS method `name` of `v` with `args`.
fn method(v: &JsValue, name: &str, args: &[JsValue]) -> Result<JsValue, JsValue> {
    let f: js_sys::Function = prop(v, name).dyn_into().unwrap();
    f.apply(v, &args.iter().collect())
}

fn now_secs() -> u64 {
    (js_sys::Date::now() / 1000.0) as u64
}

fn any() -> JsValue {
    serde_wasm_bindgen::to_value(&Assignment::Any).unwrap()
}

fn whatever() -> JsValue {
    JsValue::from_str("Whatever")
}

fn endpoints() -> JsValue {
    serde_wasm_bindgen::to_value(&vec!["rpc://127.0.0.1:3000/json-rpc"]).unwrap()
}

/// Check that `e` is a typed error and return its message.
fn err(e: JsValue) -> String {
    assert!(e.is_instance_of::<js_sys::Error>(), "not an Error: {e:?}");
    let c = code(&e);
    assert_eq!(
        js_sys::Reflect::get(&e, &"name".into()).unwrap(),
        c.as_str()
    );
    String::from(e.unchecked_into::<js_sys::Error>().message())
}

const TYPES: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/types.d.ts"));

/// Return the declaration of `name` in `types.d.ts`.
fn ts_decl(name: &str) -> &'static str {
    TYPES
        .split("export ")
        .find(|d| d.split_whitespace().nth(1) == Some(name))
        .unwrap_or_else(|| panic!("{name} is not declared"))
}

/// Check that `decl` declares the string `v`, or the keys of the object `v` and its objects.
fn assert_declared(decl: &str, v: &JsValue) {
    if let Some(s) = v.as_string() {
        assert!(decl.contains(&format!("\"{s}\"")), "{s} not in {decl}");
        return;
    }
    let is_object = |v: &JsValue| {
        v.is_object() && js_sys::Object::get_prototype_of(v).constructor().name() == "Object"
    };
    if !is_object(v) {
        return;
    }
    for key in js_sys::Object::keys(v.unchecked_ref::<js_sys::Object>()) {
        let key = key.as_string().unwrap();
        let declared = decl.match_indices(&key).any(|(i, _)| {
            let before = decl[..i].chars().next_back();
            let after = &decl[i + key.len()..];
            !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
                && (after.starts_with(':') || after.starts_with("?:"))
        });
        assert!(declared, "{key} not in {decl}");
        let value = prop(v, &key);
        if is_object(&value) {
            assert_declared(decl, &value);
        }
    }
}

fn code(e: &JsValue) -> String {
    js_sys::Reflect::get(e, &"code".into())
        .unwrap()
        .as_string()
        .expect("code is a string")
}

fn n(v: u64) -> JsValue {
    JsValue::from(v)
}

/// Parse the options JSON and set `evmChains` to the given map.
fn online_options(json: &str, evm_chains: &js_sys::Map) -> JsValue {
    let options = js_sys::JSON::parse(json).unwrap();
    js_sys::Reflect::set(&options, &"evmChains".into(), evm_chains).unwrap();
    options
}

async fn online(wallet: &WasmWallet) -> JsValue {
    let options = online_options(
        r#"{"indexerConfig":{"Esplora":{"url":"http://127.0.0.1:8094/regtest/api"}},
        "skipConsistencyCheck":true,"failedWitnessReceiveGraceSecs":604800,"proxyAuthKeys":{},
        "vanillaSyncLookback":20}"#,
        &js_sys::Map::new(),
    );
    wallet.go_online(options, None).await.unwrap()
}

async fn full_sync(wallet: &WasmWallet, online: &JsValue) {
    for options in [
        r#"{"keychain":"Colored","strategy":"FullSync"}"#,
        r#"{"keychain":{"Vanilla":{"lookback":20}},"strategy":"FullSync"}"#,
    ] {
        let options = js_sys::JSON::parse(options).unwrap();
        wallet.sync(online.clone(), options, None).await.unwrap();
    }
}

#[wasm_bindgen_test]
async fn witness_receive_takes_number_and_bigint() {
    let wallet = wallet().await;
    let online = online(&wallet).await;
    let exp = now_secs() + 100_000;
    for v in [JsValue::from_f64(exp as f64), JsValue::from(exp)] {
        let data = wallet
            .witness_receive(
                online.clone(),
                None,
                any(),
                whatever(),
                v,
                endpoints(),
                JsValue::from(1),
                None,
                JsValue::UNDEFINED,
                None,
                None,
            )
            .await
            .unwrap();
        let data: ReceiveData = serde_wasm_bindgen::from_value(data).unwrap();
        assert!(data.address.is_some());
        assert_eq!(data.expiration_timestamp, exp);
        assert_eq!(data.public_key.len(), 64);
        let invoice = WasmInvoice::new(&format!("{}&foo=bar", data.invoice)).unwrap();
        let invoice_data = invoice.invoice_data().unwrap();
        let get = |k| js_sys::Reflect::get(&invoice_data, &JsValue::from_str(k)).unwrap();
        assert_eq!(get("expirationTimestamp"), JsValue::from(exp));
        assert!(get("assetId").is_null());
        let params = js_sys::JSON::stringify(&get("unknownQueryParams")).unwrap();
        assert_eq!(String::from(params), r#"{"foo":"bar"}"#);
        assert_eq!(class_name(&JsValue::from(invoice)), "Invoice");
    }
}

#[wasm_bindgen_test]
async fn receive_rejects_malformed_expiration() {
    let wallet = wallet().await;
    for v in ["soon", "4102444800"] {
        let e = wallet
            .witness_receive(
                JsValue::NULL,
                None,
                any(),
                whatever(),
                JsValue::from_str(v),
                endpoints(),
                JsValue::from(1),
                None,
                JsValue::UNDEFINED,
                None,
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(code(&e), "InvalidArgument");
        let details = prop(&e, "details").as_string().unwrap();
        assert_eq!(err(e), details);
        assert!(
            details.starts_with("Invalid expiration timestamp:"),
            "{details}"
        );
    }
}

#[wasm_bindgen_test]
async fn receive_takes_an_optional_online_and_an_encryption() {
    let wallet = wallet().await;
    let exp = JsValue::from_f64((now_secs() + 100_000) as f64);
    // the invoice is reserved on the proxy, so the wallet needs to be online
    for online in [JsValue::NULL, JsValue::UNDEFINED] {
        let e = err(wallet
            .witness_receive(
                online,
                None,
                any(),
                whatever(),
                exp.clone(),
                endpoints(),
                JsValue::from(1),
                None,
                JsValue::UNDEFINED,
                None,
                None,
            )
            .await
            .unwrap_err());
        assert_eq!(e, "The Online object is needed to perform this operation");
    }
    let online = online(&wallet).await;
    let e = err(wallet
        .witness_receive(
            online.clone(),
            None,
            any(),
            whatever(),
            exp.clone(),
            endpoints(),
            JsValue::from(1),
            Some("Sometimes".to_string()),
            JsValue::UNDEFINED,
            None,
            None,
        )
        .await
        .unwrap_err());
    assert_eq!(e, "Invalid encryption: Sometimes");
    let e = err(wallet
        .witness_receive(
            online.clone(),
            None,
            any(),
            whatever(),
            exp.clone(),
            endpoints(),
            JsValue::from(1),
            None,
            JsValue::from(0),
            None,
            None,
        )
        .await
        .unwrap_err());
    assert_eq!(e, "Invalid quota: must be at least 1");
    let e = err(wallet
        .blind_receive(
            online.clone(),
            None,
            any(),
            whatever(),
            exp.clone(),
            endpoints(),
            JsValue::from(1),
            None,
            JsValue::from(0),
            None,
        )
        .await
        .unwrap_err());
    assert_eq!(e, "Invalid quota: must be at least 1");
    for encryption in ["Required", "Unsupported", "Optional"] {
        wallet
            .witness_receive(
                online.clone(),
                None,
                any(),
                whatever(),
                exp.clone(),
                endpoints(),
                JsValue::from(1),
                Some(encryption.to_string()),
                JsValue::UNDEFINED,
                None,
                None,
            )
            .await
            .unwrap();
    }
}

#[wasm_bindgen_test]
async fn receive_takes_a_receive_amount_policy() {
    let wallet = wallet().await;
    let online = online(&wallet).await;
    let exp = JsValue::from_f64((now_secs() + 100_000) as f64);
    let witness = |assignment: JsValue, policy: &str| {
        wallet.witness_receive(
            online.clone(),
            None,
            assignment,
            JsValue::from_str(policy),
            exp.clone(),
            endpoints(),
            JsValue::from(1),
            None,
            JsValue::UNDEFINED,
            None,
            None,
        )
    };
    let e = witness(any(), "Sometimes").await.unwrap_err();
    assert_eq!(code(&e), "InvalidArgument");
    assert!(err(e).starts_with("Invalid receiveAmountPolicy:"));
    // the wallet has no UTXOs, so the refusal also shows the check comes first
    let e = wallet
        .blind_receive(
            online.clone(),
            None,
            any(),
            JsValue::from_str("Exact"),
            exp.clone(),
            endpoints(),
            JsValue::from(1),
            None,
            JsValue::UNDEFINED,
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(code(&e), "NoReceiveAmount");
    assert_declared(ts_decl("RgbLibErrorVariant"), &JsValue::from_str(&code(&e)));
    let fungible = serde_wasm_bindgen::to_value(&Assignment::Fungible(100)).unwrap();
    let data = witness(fungible, "AtLeast").await.unwrap();
    let rid = prop(&data, "recipientId").as_string().unwrap();

    // the policy survives a reload from IndexedDB
    let fp = prop(&wallet.get_keys().unwrap(), "masterFingerprint")
        .as_string()
        .unwrap();
    wallet.flush().await.unwrap();
    drop(wallet);
    let loaded = WasmWallet::load("/tmp/rgb_bindings_test", &fp, None)
        .await
        .unwrap();
    let transfers = loaded
        .list_transfers(JsValue::from_str("AnyOrNone"), JsValue::from_str("All"))
        .unwrap();
    let t = js_sys::Array::from(&transfers)
        .iter()
        .find(|t| prop(t, "recipientId").as_string().as_deref() == Some(rid.as_str()))
        .unwrap();
    let policy = prop(&t, "receiveAmountPolicy");
    assert_eq!(policy.as_string().as_deref(), Some("AtLeast"));
    for name in ["Whatever", "Exact", "AtLeast"] {
        assert_declared(ts_decl("ReceiveAmountPolicy"), &JsValue::from_str(name));
    }
    assert!(ts_decl("Transfer").contains("receiveAmountPolicy: ReceiveAmountPolicy | null;"));
}

#[wasm_bindgen_test]
async fn address_reuse_settings_and_parameter() {
    let (wd, keys) = wallet_json(vec![AssetSchema::Nia]);
    let mut wd: serde_json::Value = serde_json::from_str(&wd).unwrap();
    let settings = ["addressReuseVanilla", "addressReuseColoredAuto"];
    for setting in settings {
        wd.as_object_mut().unwrap().remove(setting);
    }
    let wallet = WasmWallet::create(js(&wd.to_string()), js(&keys))
        .await
        .unwrap();
    let data = wallet.get_wallet_data().unwrap();
    for setting in settings {
        assert_eq!(prop(&data, setting).as_bool(), Some(false));
        wd[setting] = serde_json::Value::Bool(true);
    }
    // these settings are fixed at creation, so use another wallet
    wd["dataDir"] = "/tmp/rgb_bindings_test-reuse".into();
    let wallet = WasmWallet::create(js(&wd.to_string()), js(&keys))
        .await
        .unwrap();
    let data = wallet.get_wallet_data().unwrap();
    for setting in settings {
        assert_eq!(prop(&data, setting).as_bool(), Some(true));
    }
    let exp = JsValue::from_f64((now_secs() + 100_000) as f64);
    let no_endpoints = serde_wasm_bindgen::to_value(&Vec::<String>::new()).unwrap();
    let address = Some(wallet.get_address().unwrap());
    let e = err(wallet
        .witness_receive(
            JsValue::NULL,
            None,
            any(),
            whatever(),
            exp,
            no_endpoints,
            JsValue::from(1),
            None,
            JsValue::UNDEFINED,
            address,
            None,
        )
        .await
        .unwrap_err());
    assert_eq!(
        e,
        "Address reuse is not supported: a witness receive reusing an address requires transport endpoints"
    );
}

#[wasm_bindgen_test]
async fn go_online_reads_options_object() {
    let wallet = wallet_with_schemas(vec![AssetSchema::Bfa]).await;
    let no_chains = js_sys::Map::new();
    let options = online_options(
        r#"{"indexerConfig":{"Esplora":{"url":"http://127.0.0.1:1"}},"skipConsistencyCheck":true,
        "vanillaSyncLookback":20,"proxyAuthKeys":{}}"#,
        &no_chains,
    );
    let e = err(wallet.go_online(options, None).await.unwrap_err());
    assert!(e.contains("failedWitnessReceiveGraceSecs"), "{e}");

    let options = online_options(
        r#"{"indexerConfig":{"Esplora":{"url":"http://127.0.0.1:1"}},"skipConsistencyCheck":true,
        "failedWitnessReceiveGraceSecs":604800,"proxyAuthKeys":{}}"#,
        &no_chains,
    );
    let e = err(wallet.go_online(options, None).await.unwrap_err());
    assert!(e.contains("vanillaSyncLookback"), "{e}");

    let options = online_options(
        r#"{"indexerConfig":{"Esplora":{"url":"http://127.0.0.1:1"}},"skipConsistencyCheck":true,
        "failedWitnessReceiveGraceSecs":604800,"proxyAuthKeys":{"rpc://127.0.0.1:3000/json-rpc":"not hex"},
        "vanillaSyncLookback":20}"#,
        &no_chains,
    );
    let e = err(wallet.go_online(options, None).await.unwrap_err());
    assert!(e.starts_with("Invalid proxy authentication key"), "{e}");

    let base = r#"{"indexerConfig":{"Esplora":{"url":"http://127.0.0.1:8094/regtest/api"}},
        "skipConsistencyCheck":true,"failedWitnessReceiveGraceSecs":604800,"proxyAuthKeys":{},
        "vanillaSyncLookback":20}"#;
    let chain = || {
        js_sys::JSON::parse(
            r#"{"rpcUrl":"http://127.0.0.1:8545","minMintLockBlocks":2,"maxMintLockBlocks":1000}"#,
        )
        .unwrap()
    };
    let plain = js_sys::Object::new();
    js_sys::Reflect::set(&plain, &"31337".into(), &chain()).unwrap();
    for evm_chains in [plain, js_sys::Object::new()] {
        let options = js_sys::JSON::parse(base).unwrap();
        js_sys::Reflect::set(&options, &"evmChains".into(), &evm_chains).unwrap();
        let e = wallet.go_online(options, None).await.unwrap_err();
        assert_eq!(code(&e), "InvalidArgument");
        assert_eq!(
            err(e),
            "Invalid OnlineOptions object: evmChains must be a Map"
        );
    }
    let map = |chain_id: f64| {
        let m = js_sys::Map::new();
        m.set(&chain_id.into(), &chain());
        m
    };
    wallet
        .go_online(online_options(base, &map(31337.0)), None)
        .await
        .unwrap();
    let e = err(wallet
        .go_online(online_options(base, &map(1.0)), None)
        .await
        .unwrap_err());
    assert!(e.starts_with("EVM chain ID mismatch"), "{e}");
}

#[wasm_bindgen_test]
async fn get_received_mint_is_empty_when_unknown() {
    let mints: js_sys::Array = wallet()
        .await
        .get_received_mint("unknown")
        .unwrap()
        .dyn_into()
        .unwrap();
    assert_eq!(mints.length(), 0);
}

#[wasm_bindgen_test]
async fn get_consignment_fails_for_unknown_transfer() {
    let e = err(wallet()
        .await
        .get_consignment(JsValue::from(999))
        .unwrap_err());
    assert!(
        e.starts_with("Batch transfer with idx 999 not found"),
        "{e}"
    );
}

#[wasm_bindgen_test]
async fn export_contract_fails_for_unknown_asset() {
    let w = wallet().await;
    let e = w.export_contract_bytes("rgb:unknown").unwrap_err();
    assert_eq!(code(&e), "AssetNotFound");
    let e = w.export_contract("rgb:unknown").unwrap_err();
    assert_eq!(code(&e), "AssetNotFound");
    assert_eq!(prop(&e, "assetId"), "rgb:unknown");
    let e = err(e);
    assert!(e.starts_with("Asset with id rgb:unknown not found"), "{e}");
}

#[wasm_bindgen_test]
async fn import_contract_fails_for_invalid_bytes() {
    let e = err(wallet()
        .await
        .import_contract(b"not a contract", vec![])
        .unwrap_err());
    assert_eq!(e, "Invalid contract");
}

#[wasm_bindgen_test]
fn exported_contract_to_js_gives_uint8_arrays() {
    let v = exported_contract_to_js(&ExportedContract {
        contract: vec![1, 2],
        media: vec![vec![3], vec![4, 5]],
    })
    .unwrap();
    let contract = prop(&v, "contract");
    assert!(contract.is_instance_of::<js_sys::Uint8Array>());
    assert_eq!(js_sys::Uint8Array::from(contract).to_vec(), vec![1, 2]);
    let media: js_sys::Array = prop(&v, "media").dyn_into().unwrap();
    assert_eq!(media.length(), 2);
    assert!(
        media
            .iter()
            .all(|m| m.is_instance_of::<js_sys::Uint8Array>())
    );
    let media: Vec<Vec<u8>> = media
        .iter()
        .map(|m| js_sys::Uint8Array::from(m).to_vec())
        .collect();
    assert_eq!(media, vec![vec![3], vec![4, 5]]);
}

#[wasm_bindgen_test]
async fn get_keys_returns_mnemonic() {
    let (wd, keys) = wallet_json(vec![AssetSchema::Nia]);
    let mut keys: SinglesigKeys = serde_json::from_str(&keys).unwrap();
    keys.vanilla_keychain = Some(1);
    let keys = serde_json::to_string(&keys).unwrap();
    let wallet = WasmWallet::create(js(&wd), js(&keys)).await.unwrap();
    let got = wallet.get_keys().unwrap();
    assert_eq!(String::from(js_sys::JSON::stringify(&got).unwrap()), keys);
    assert_declared(ts_decl("SinglesigKeys"), &got);
    assert_declared(ts_decl("WalletData"), &wallet.get_wallet_data().unwrap());
}

#[wasm_bindgen_test]
fn validation_values_are_declared() {
    use rgb_lib_wasm::no_wallet::{ValidationWarning, WitnessValidationStatus};
    let status = ts_decl("WitnessValidationStatus");
    for v in [
        WitnessValidationStatus::Mined {
            height: 1,
            timestamp: 2,
            block_hash: Some("h".to_string()),
        },
        WitnessValidationStatus::Tentative,
        WitnessValidationStatus::Ignored,
        WitnessValidationStatus::Archived,
    ] {
        assert_declared(status, &serde_wasm_bindgen::to_value(&v).unwrap());
    }
    let warning = ts_decl("ValidationWarning");
    for v in [
        ValidationWarning::UnsafeHistory {
            txids: vec!["t".to_string()],
        },
        ValidationWarning::InvalidSpvProof {
            bundle_id: "b".to_string(),
            txid: "t".to_string(),
        },
        ValidationWarning::Other {
            details: "d".to_string(),
        },
    ] {
        assert_declared(warning, &serde_wasm_bindgen::to_value(&v).unwrap());
    }
}

#[wasm_bindgen_test]
async fn last_save_error_is_typed() {
    let (wd, keys) = wallet_json(vec![AssetSchema::Nia]);
    let a = WasmWallet::create(js(&wd), js(&keys)).await.unwrap();
    a.flush().await.unwrap();
    assert!(a.last_save_error().is_null());
    // another wallet saves, so IndexedDB refuses the writes of this one
    let b = WasmWallet::create(js(&wd), js(&keys)).await.unwrap();
    b.flush().await.unwrap();
    let thrown = a.flush().await.unwrap_err();
    assert_eq!(code(&thrown), "Database");
    let saved = a.last_save_error();
    assert_eq!(code(&saved), code(&thrown));
    assert!(prop(&saved, "details").is_string());
    assert_eq!(prop(&saved, "details"), prop(&thrown, "details"));
    assert_eq!(err(saved), err(thrown));
}

#[wasm_bindgen_test]
fn recipient_info_transport_endpoint_and_address() {
    const RECIPIENT_ID: &str = "bcrt:utxob:tjVmHbI2-U0_umHn-bU4cmP6-l3VW00H-ewoi2uz-XZG6O3i-wUFBW";
    const ENDPOINT: &str = "rpc://127.0.0.1:3000/json-rpc";
    const ADDRESS: &str = "bcrt1p4jsdlhfcjp9sw33dd8vjt9lvwucgc3fycg87rr5az206fx28sgzse8x2tv";
    let get = |v: &JsValue, name: &str| method(v, name, &[]).unwrap().as_string().unwrap();

    let class = JsValue::from(WasmRecipientInfo::new(RECIPIENT_ID).unwrap());
    let info = construct(&class, &[RECIPIENT_ID.into()]).unwrap();
    assert_eq!(class_name(&info), "RecipientInfo");
    assert_eq!(get(&info, "network"), "Regtest");
    assert_eq!(get(&info, "recipientType"), "Blind");
    let e = construct(&class, &["nope".into()]).unwrap_err();
    assert_eq!(code(&e), "InvalidRecipientID");
    assert_eq!(err(e), rgb_lib_wasm::Error::InvalidRecipientID.to_string());

    let class = JsValue::from(WasmTransportEndpoint::new(ENDPOINT).unwrap());
    let endpoint = construct(&class, &[ENDPOINT.into()]).unwrap();
    assert_eq!(class_name(&endpoint), "TransportEndpoint");
    assert_eq!(get(&endpoint, "transportType"), "JsonRpc");
    assert!(construct(&class, &["nope".into()]).is_err());

    let class = JsValue::from(WasmAddress::new(ADDRESS, "Regtest").unwrap());
    let address = construct(&class, &[ADDRESS.into(), "Regtest".into()]).unwrap();
    assert_eq!(class_name(&address), "Address");
    assert!(construct(&class, &[ADDRESS.into(), "Mainnet".into()]).is_err());
    let network = rgb_lib_wasm::Error::InvalidBitcoinNetwork {
        network: "regtest".into(),
    };
    let e = err(construct(&class, &[ADDRESS.into(), "regtest".into()]).unwrap_err());
    assert_eq!(e, network.to_string());
}

#[wasm_bindgen_test]
fn keys_take_witness_version() {
    let keys = rgb_lib_wasm_bindings::generate_keys("Regtest", "SegWitV0").unwrap();
    assert_eq!(
        prop(&keys, "witnessVersion").as_string().unwrap(),
        "SegWitV0"
    );
    let mnemonic = prop(&keys, "mnemonic").as_string().unwrap();
    let colored = |wv| {
        let keys = rgb_lib_wasm_bindings::restore_keys("Regtest", &mnemonic, wv).unwrap();
        prop(&keys, "accountXpubColored").as_string().unwrap()
    };
    let expected = prop(&keys, "accountXpubColored").as_string().unwrap();
    assert_eq!(colored("SegWitV0"), expected);
    assert_ne!(colored("Taproot"), expected);

    let e = err(rgb_lib_wasm_bindings::generate_keys("regtest", "Taproot").unwrap_err());
    let network = rgb_lib_wasm::Error::InvalidBitcoinNetwork {
        network: "regtest".into(),
    };
    assert_eq!(e, network.to_string());
    let e = rgb_lib_wasm_bindings::restore_keys("Regtest", &mnemonic, "segwitv0").unwrap_err();
    assert_eq!(code(&e), "InvalidWitnessVersion");
    assert_eq!(prop(&e, "witnessVersion"), "segwitv0");
    let e = err(e);
    let wv = rgb_lib_wasm::Error::InvalidWitnessVersion {
        witness_version: "segwitv0".into(),
    };
    assert_eq!(e, wv.to_string());
    let e = err(rgb_lib_wasm_bindings::generate_keys("Regtest", "segwitv0").unwrap_err());
    assert_eq!(e, wv.to_string());
    let e = err(rgb_lib_wasm_bindings::restore_keys("regtest", &mnemonic, "SegWitV0").unwrap_err());
    assert_eq!(e, network.to_string());
}

#[wasm_bindgen_test]
fn wallet_data_and_keys_take_number_and_bigint() {
    let (wd, keys) = wallet_json(vec![AssetSchema::Nia]);
    let set = |json: &str, key: &str, v: &JsValue| {
        let o = js_sys::JSON::parse(json).unwrap();
        js_sys::Reflect::set(&o, &key.into(), v).unwrap();
        o
    };
    for v in [JsValue::from_f64(3.0), JsValue::from(3u64)] {
        let data: WalletData =
            serde_wasm_bindgen::from_value(set(&wd, "maxAllocationsPerUtxo", &v)).unwrap();
        assert_eq!(data.max_allocations_per_utxo, 3);
        let k: SinglesigKeys =
            serde_wasm_bindgen::from_value(set(&keys, "vanillaKeychain", &v)).unwrap();
        assert_eq!(k.vanilla_keychain, Some(3));
    }
}

#[wasm_bindgen_test]
async fn get_descriptors_match_rust() {
    let (wd, keys) = wallet_json(vec![AssetSchema::Nia]);
    let wallet = WasmWallet::create(js(&wd), js(&keys)).await.unwrap();
    let descriptors: WalletDescriptors =
        serde_wasm_bindgen::from_value(wallet.get_descriptors().unwrap()).unwrap();
    let rust = rgb_lib_wasm::wallet::Wallet::new(
        serde_json::from_str(&wd).unwrap(),
        serde_json::from_str(&keys).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(descriptors, rust.get_descriptors());
}

#[wasm_bindgen_test]
async fn load_restores_flushed_wallet() {
    let (wd, keys) = wallet_json(vec![AssetSchema::Nia]);
    let mut data: WalletData = serde_json::from_str(&wd).unwrap();
    data.data_dir = format!("/tmp/rgb_bindings_load-{}", js_sys::Date::now());
    let wd = serde_json::to_string(&data).unwrap();
    let wallet = WasmWallet::create(js(&wd), js(&keys)).await.unwrap();
    wallet.flush().await.unwrap();
    let fingerprint = serde_json::from_str::<SinglesigKeys>(&keys)
        .unwrap()
        .master_fingerprint;
    let bytes = wallet.backup("pw").unwrap();

    let wallet = JsValue::from(wallet);
    assert_eq!(class_name(&wallet), "Wallet");
    let has = |name: &str| js_sys::Reflect::has(&wallet, &name.into()).unwrap();
    for removed in [
        "listUnspentsVanilla",
        "saveNewAsset",
        "listAssetMedia",
        "vssBackup",
        "vssRestoreBackup",
        "vssBackupInfo",
        "disableVssBackup",
    ] {
        assert!(!has(removed), "{removed}");
    }
    for name in [
        "backupToStore",
        "restoreFromStore",
        "backupStoreInfo",
        "disableBackupStore",
    ] {
        assert!(prop(&wallet, name).is_function(), "{name}");
    }
    // `new Wallet` opens no wallet
    let opened =
        construct(&wallet, &[js(&wd), js(&keys)]).and_then(|w| method(&w, "getWalletData", &[]));
    assert!(opened.is_err(), "{opened:?}");
    let class = prop(&wallet, "constructor");
    let call = |name: &str, args: &[JsValue]| {
        let p = method(&class, name, args).unwrap();
        wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(p))
    };
    let created = call("create", &[js(&wd), js(&keys)]).await.unwrap();
    assert_eq!(class_name(&created), "Wallet");
    let e = err(call("create", &[JsValue::from_str(&wd), js(&keys)])
        .await
        .unwrap_err());
    assert!(e.starts_with("Invalid WalletData object:"), "{e}");
    let e = err(call("create", &[js(&wd), JsValue::from_str(&keys)])
        .await
        .unwrap_err());
    assert!(e.starts_with("Invalid SinglesigKeys object:"), "{e}");

    let args = [
        JsValue::from_str(&data.data_dir),
        JsValue::from_str(&fingerprint),
        JsValue::NULL,
    ];
    let loaded = call("load", &args).await.unwrap();
    assert_eq!(class_name(&loaded), "Wallet");
    let stored = |w: &JsValue| {
        let data = method(w, "getWalletData", &[]).unwrap();
        String::from(js_sys::JSON::stringify(&data).unwrap())
    };
    assert_eq!(stored(&loaded), wd);
    // a watch-only wallet has a null mnemonic, not undefined
    let keys = method(&loaded, "getKeys", &[]).unwrap();
    assert!(prop(&keys, "mnemonic").is_null());

    // a restore into another directory loads with the same data
    let dir2 = format!("{}-restored", data.data_dir);
    rgb_lib_wasm_bindings::restore_backup(bytes, "pw".into(), dir2.clone())
        .await
        .unwrap();
    let restored = WasmWallet::load(&dir2, &fingerprint, None).await.unwrap();
    let expected = serde_json::to_string(&WalletData {
        data_dir: dir2,
        ..data
    })
    .unwrap();
    assert_eq!(stored(&JsValue::from(restored)), expected);
}

#[wasm_bindgen_test]
async fn allow_reckless_schemas_opens_mainnet_ifa() {
    let base: WalletData =
        serde_json::from_str(&wallet_json(vec![AssetSchema::Nia, AssetSchema::Ifa]).0).unwrap();
    let keys = generate_keys(BitcoinNetwork::Mainnet, WitnessVersion::Taproot);
    let keys = serde_json::to_string(&SinglesigKeys::from_keys(&keys, None)).unwrap();
    let wd = WalletData {
        bitcoin_network: BitcoinNetwork::Mainnet,
        ..base
    };
    let mut json = serde_json::to_value(&wd).unwrap();
    json.as_object_mut()
        .unwrap()
        .remove("allowRecklessSchemas")
        .unwrap();
    let e = err(WasmWallet::create(js(&json.to_string()), js(&keys))
        .await
        .err()
        .unwrap());
    assert!(e.contains("missing field `allowRecklessSchemas`"), "{e}");
    json["allowRecklessSchemas"] = false.into();
    assert_eq!(
        err(WasmWallet::create(js(&json.to_string()), js(&keys))
            .await
            .err()
            .unwrap()),
        "Cannot use Ifa schema on mainnet"
    );
    json["allowRecklessSchemas"] = true.into();
    assert!(
        WasmWallet::create(js(&json.to_string()), js(&keys))
            .await
            .is_ok()
    );
}

#[wasm_bindgen_test]
async fn pending_vanilla_txs_list_and_abort() {
    let wallet = wallet().await;
    let pending = js_sys::Array::from(&wallet.list_pending_vanilla_txs().unwrap());
    assert_eq!(pending.length(), 0);
    let e = err(wallet
        .abort_pending_vanilla_tx(&"0".repeat(64))
        .await
        .unwrap_err());
    assert_eq!(e, "Pending vanilla TX cannot be aborted");
}

// The runner runs tests in reverse name order.
// This name makes this test run before `wallet_builds_after_trap`.
#[wasm_bindgen_test]
fn wasm_init_runs_after_trap() {
    rgb_lib_wasm_bindings::init();
    let trap: js_sys::Function = Closure::once_into_js(|| -> () {
        panic!("forced trap");
    })
    .unchecked_into();
    assert!(trap.call0(&JsValue::NULL).is_err());

    let init: js_sys::Function =
        Closure::once_into_js(rgb_lib_wasm_bindings::init).unchecked_into();
    assert!(
        init.call0(&JsValue::NULL).is_ok(),
        "init traps after a trap"
    );
}

#[wasm_bindgen_test]
async fn wallet_builds_after_trap() {
    let trap: js_sys::Function = Closure::once_into_js(|| -> () {
        panic!("forced trap");
    })
    .unchecked_into();
    assert!(trap.call0(&JsValue::NULL).is_err());

    let (json, keys) = wallet_json(vec![AssetSchema::Nia]);
    assert!(WasmWallet::create(js(&json), js(&keys)).await.is_ok());
}

#[wasm_bindgen_test]
async fn sign_psbt_reads_sign_options() {
    use rgb_lib_wasm::bitcoin::{
        Amount, OutPoint, ScriptBuf, Transaction, TxIn, TxOut, Txid, absolute::LockTime,
        psbt::Psbt, transaction::Version,
    };
    use std::str::FromStr;

    let w = wallet().await;
    let psbt = Psbt::from_unsigned_tx(Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint::new(Txid::from_str(&"11".repeat(32)).unwrap(), 0),
            ..Default::default()
        }],
        output: vec![TxOut {
            value: Amount::from_sat(1000),
            script_pubkey: ScriptBuf::new(),
        }],
    })
    .unwrap()
    .to_string();

    // BDK defaults refuse an input without its previous TX
    let e = err(w.sign_psbt(&psbt, None).unwrap_err());
    assert!(e.contains("Missing non-witness UTXO"), "{e}");

    // the option reaches BDK
    let opts = js_sys::JSON::parse(r#"{"trustWitnessUtxo":true}"#).unwrap();
    assert!(w.sign_psbt(&psbt, Some(opts.unchecked_into())).is_ok());

    let opts = js_sys::JSON::parse(r#"{"trustWitnessUtxo":"yes"}"#).unwrap();
    let e = err(w.sign_psbt(&psbt, Some(opts.unchecked_into())).unwrap_err());
    assert!(e.starts_with("Invalid SignOptions object"), "{e}");
}

#[wasm_bindgen_test]
fn max_expiration_secs_is_exposed() {
    assert_eq!(
        max_expiration_secs(),
        rgb_lib_wasm::wallet::MAX_EXPIRATION_SECS
    );
}

#[wasm_bindgen_test]
fn inspect_consignment_js() {
    let bytes = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/inspection/send.rgbc"
    ));
    let get = |v: &JsValue, key: &str| js_sys::Reflect::get(v, &JsValue::from_str(key)).unwrap();
    let error =
        |filter: JsValue, bytes: &[u8]| err(inspect_consignment(bytes, filter).unwrap_err());

    let inspection = inspect_consignment(bytes, JsValue::from_str("Terminals")).unwrap();
    assert_eq!(get(&inspection, "isTransfer"), JsValue::TRUE);
    assert_eq!(get(&inspection, "assetSchema"), JsValue::from_str("Nia"));
    let witnesses: js_sys::Array = get(&inspection, "witnesses").dyn_into().unwrap();
    assert_eq!(witnesses.length(), 1);
    let close_method = get(&witnesses.get(0), "closeMethod");
    assert_eq!(close_method, "OpretFirst");

    let filter = js_sys::Object::new();
    js_sys::Reflect::set(&filter, &"Witness".into(), &"invalid".into()).unwrap();
    assert!(error(filter.into(), bytes).contains("Invalid TXID"));
    assert!(error(JsValue::from_str("All"), &[0]).contains("Invalid consignment"));
    assert!(error(JsValue::from_str("Bogus"), bytes).starts_with("Invalid bundle filter"));
}

#[wasm_bindgen_test]
async fn inspect_fascia_js() {
    let psbt = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/inspection/fascia_send.psbt"
    ))
    .trim();
    let fascia = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/inspection/fascia_send.fascia"
    ));
    let expected: serde_json::Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/inspection/fascia_send.json"
    )))
    .unwrap();
    let get = |v: &JsValue, key: &str| js_sys::Reflect::get(v, &JsValue::from_str(key)).unwrap();

    let inspection = inspect_fascia(
        psbt,
        fascia,
        JsValue::NULL,
        n(u64::MAX),
        JsValue::from(u32::MAX),
        "Regtest",
        JsValue::NULL,
    )
    .unwrap();
    assert_eq!(
        get(&inspection, "txid"),
        JsValue::from_str(expected["txid"].as_str().unwrap())
    );
    assert_eq!(
        get(&inspection, "commitmentHex"),
        JsValue::from_str(expected["commitment_hex"].as_str().unwrap())
    );
    let operations: js_sys::Array = get(&inspection, "operations").dyn_into().unwrap();
    assert_eq!(operations.length(), 1);
    let close_method = get(&inspection, "closeMethod");
    assert_eq!(close_method, "OpretFirst");
    assert_declared(ts_decl("CloseMethod"), &close_method);
    // without schemas nothing is checked
    let operation = operations.get(0);
    assert!(get(&operation, "checkedSchema").is_null());
    assert_declared(ts_decl("RgbOperationInfo"), &operation);
    // the schemas are given by asset ID
    let schemas =
        |asset_id: &str, schema: &str| js(&serde_json::json!({ (asset_id): schema }).to_string());
    let asset_id = expected["operations"][0]["asset_id"].as_str().unwrap();
    let inspect_with = |schemas: JsValue| {
        inspect_fascia(
            psbt,
            fascia,
            JsValue::NULL,
            n(u64::MAX),
            JsValue::from(u32::MAX),
            "Regtest",
            schemas,
        )
    };
    let checked = inspect_with(schemas(asset_id, "Nia")).unwrap();
    let operations: js_sys::Array = get(&checked, "operations").dyn_into().unwrap();
    assert_eq!(get(&operations.get(0), "checkedSchema"), "Nia");
    let e = inspect_with(schemas("not an asset ID", "Nia")).unwrap_err();
    assert_eq!(code(&e), "InvalidContractId");
    let e = inspect_with(schemas(asset_id, "Bogus")).unwrap_err();
    assert_eq!(code(&e), "InvalidArgument");
    assert!(err(e).starts_with("Invalid asset schemas"));

    let error = |result: Result<JsValue, JsValue>| err(result.unwrap_err());
    let size = JsValue::from_f64(u32::MAX as f64);
    inspect_fascia(
        psbt,
        fascia,
        JsValue::NULL,
        size,
        JsValue::from(u32::MAX),
        "Regtest",
        JsValue::NULL,
    )
    .unwrap();
    for size in [
        JsValue::from_str("1000000"),
        JsValue::from_f64(2f64.powi(53)),
    ] {
        let e = inspect_fascia(
            psbt,
            fascia,
            JsValue::NULL,
            size,
            JsValue::from(u32::MAX),
            "Regtest",
            JsValue::NULL,
        )
        .unwrap_err();
        assert_eq!(code(&e), "InvalidArgument");
        assert!(err(e).starts_with("Invalid max fascia size"));
    }
    assert!(
        error(inspect_fascia(
            psbt,
            &[0],
            JsValue::NULL,
            n(u64::MAX),
            JsValue::from(u32::MAX),
            "Regtest",
            JsValue::NULL
        ))
        .contains("Invalid fascia")
    );
    assert!(
        inspect_fascia(
            psbt,
            fascia,
            JsValue::NULL,
            n(u64::MAX),
            JsValue::from(u32::MAX),
            "Bogus",
            JsValue::NULL
        )
        .is_err()
    );
    let e = inspect_fascia(
        psbt,
        fascia,
        JsValue::NULL,
        n(u64::MAX),
        JsValue::from_f64(4294967297.0),
        "Regtest",
        JsValue::NULL,
    )
    .unwrap_err();
    assert_eq!(code(&e), "InvalidArgument");
    let network = rgb_lib_wasm::Error::InvalidBitcoinNetwork {
        network: "regtest".into(),
    };
    assert_eq!(
        error(inspect_fascia(
            psbt,
            fascia,
            JsValue::NULL,
            n(u64::MAX),
            JsValue::from(u32::MAX),
            "regtest",
            JsValue::NULL
        )),
        network.to_string()
    );
    let w = wallet().await;
    let size = fascia.len() as u64;
    let too_large = format!("larger than the max allowed size of {} bytes", size - 1);
    let e = inspect_fascia(
        psbt,
        fascia,
        JsValue::NULL,
        n(size - 1),
        JsValue::from(u32::MAX),
        "Regtest",
        JsValue::NULL,
    )
    .unwrap_err();
    assert_eq!(code(&e), "FileTooLarge");
    assert_eq!(prop(&e, "maxSize"), n(size - 1));
    assert!(err(e).contains(&too_large));
    inspect_fascia(
        psbt,
        fascia,
        JsValue::NULL,
        n(size),
        JsValue::from(u32::MAX),
        "Regtest",
        JsValue::NULL,
    )
    .unwrap();
    assert_eq!(
        error(inspect_fascia(
            psbt,
            fascia,
            JsValue::NULL,
            n(u64::MAX),
            JsValue::from(0),
            "Regtest",
            JsValue::NULL
        )),
        "Error during RGB inspection: fascia bundle count 1 exceeds the maximum of 0"
    );
    inspect_fascia(
        psbt,
        fascia,
        JsValue::NULL,
        n(u64::MAX),
        JsValue::from(1),
        "Regtest",
        JsValue::NULL,
    )
    .unwrap();
    // the size check runs before the ownership check
    assert!(
        error(w.inspect_fascia(
            psbt,
            fascia,
            JsValue::NULL,
            n(size - 1),
            JsValue::from(u32::MAX)
        ))
        .contains(&too_large)
    );
    assert!(
        error(w.inspect_fascia(
            psbt,
            fascia,
            JsValue::NULL,
            n(u64::MAX),
            JsValue::from(u32::MAX)
        ))
        .contains("found a PSBT input that does not belong to this wallet")
    );
    let mut non_segwit = psbt.parse::<rgb_lib_wasm::bitcoin::Psbt>().unwrap();
    non_segwit.inputs[0].witness_utxo = None;
    assert!(
        error(w.inspect_fascia(
            &non_segwit.to_string(),
            fascia,
            JsValue::NULL,
            n(u64::MAX),
            JsValue::from(u32::MAX)
        ))
        .contains("RGB-related PSBTs require segwit")
    );
}

#[wasm_bindgen_test]
async fn inspect_psbt_js() {
    let w = wallet().await;
    let psbt = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/inspection/psbt_send.psbt"
    ));
    let expected: serde_json::Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/inspection/psbt_send.json"
    )))
    .unwrap();

    let v = w.inspect_psbt(psbt.trim()).unwrap();
    assert_eq!(
        prop(&v, "txid"),
        JsValue::from_str(expected["txid"].as_str().unwrap())
    );
    let outputs = js_sys::Array::from(&prop(&v, "outputs"));
    assert_eq!(prop(&outputs.get(0), "isOpReturn"), JsValue::TRUE);
    let total = prop(&v, "totalInputSat");
    assert!(total.is_bigint());
    assert!(total.loose_eq(&JsValue::from(
        expected["total_input_sat"].as_u64().unwrap()
    )));
    let fee = prop(&v, "feeSat");
    assert!(fee.is_bigint());
    assert!(fee.loose_eq(&JsValue::from(expected["fee_sat"].as_u64().unwrap())));
    // outputs above inputs give no fee
    let edge = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/inspection/psbt_edge.psbt"
    ));
    let e = w.inspect_psbt(edge.trim()).unwrap();
    assert!(prop(&e, "feeSat").is_null());
    assert!(err(w.inspect_psbt("x").unwrap_err()).starts_with("Invalid PSBT"));
}

async fn await_js(code: &str) -> JsValue {
    let promise: js_sys::Promise = js_sys::eval(code).unwrap().dyn_into().unwrap();
    wasm_bindgen_futures::JsFuture::from(promise).await.unwrap()
}

async fn helper_post(path: &str, body: &str) {
    await_js(&format!(
        "fetch('http://127.0.0.1:8080/{path}', {{method: 'POST', \
         headers: {{'Content-Type': 'application/json'}}, body: '{body}'}}).then(r => r.json())"
    ))
    .await;
}

async fn esplora_synced() {
    await_js(
        "(async () => {
            const height = (await (await fetch('http://127.0.0.1:8080/height')).json()).height;
            for (let i = 0; i < 120; i++) {
                const r = await fetch('http://127.0.0.1:8094/regtest/api/blocks/tip/height',
                    {cache: 'no-store'});
                if (r.ok && parseInt(await r.text(), 10) >= height) return;
                await new Promise(res => setTimeout(res, 500));
            }
            throw new Error('esplora did not sync');
        })()",
    )
    .await;
}

fn prop(v: &JsValue, key: &str) -> JsValue {
    js_sys::Reflect::get(v, &key.into()).unwrap()
}

async fn funded_wallet(supported_schemas: Vec<AssetSchema>) -> (WasmWallet, JsValue) {
    let wallet = wallet_with_schemas(supported_schemas).await;
    let online = online(&wallet).await;
    let address = wallet.get_address().unwrap();
    helper_post(
        "fund",
        &format!(r#"{{"address":"{address}","amount":"1.0"}}"#),
    )
    .await;
    esplora_synced().await;
    full_sync(&wallet, &online).await;
    let unsigned = wallet
        .create_utxos_begin(
            online.clone(),
            true,
            false,
            JsValue::from(5),
            JsValue::UNDEFINED,
            n(1),
            true,
            false,
            None,
        )
        .await
        .unwrap();
    let signed = wallet.sign_psbt(&unsigned, None).unwrap();
    wallet
        .create_utxos_end(online.clone(), &signed)
        .await
        .unwrap();
    helper_post("mine", r#"{"blocks":1}"#).await;
    esplora_synced().await;
    full_sync(&wallet, &online).await;
    (wallet, online)
}

const PNG: &[u8] = include_bytes!("../../../tests/fixtures/media/qrcode.png");
const TXT: &[u8] = include_bytes!("../../../tests/fixtures/uda_cfa/att.txt");

fn bytes(b: &[u8]) -> js_sys::Uint8Array {
    js_sys::Uint8Array::from(b)
}

#[wasm_bindgen_test]
async fn uda_cfa_issue_and_list() {
    let (wallet, _online) =
        funded_wallet(vec![AssetSchema::Nia, AssetSchema::Uda, AssetSchema::Cfa]).await;
    let wallet = JsValue::from(wallet);
    // the calls of rgb.html with its default values and a file in each file input
    let uda = method(
        &wallet,
        "issueAssetUda",
        &[
            "UDA".into(),
            "Unique".into(),
            JsValue::UNDEFINED,
            0.into(),
            bytes(PNG).into(),
            js_sys::Array::of1(&bytes(TXT)).into(),
        ],
    )
    .unwrap();
    let cfa = method(
        &wallet,
        "issueAssetCfa",
        &[
            "Coll".into(),
            JsValue::UNDEFINED,
            0.into(),
            js("[666]"),
            bytes(PNG).into(),
        ],
    )
    .unwrap();
    let token = prop(&uda, "token");
    let png_digest = prop(&prop(&cfa, "media"), "digest");
    assert_eq!(prop(&prop(&token, "media"), "digest"), png_digest);
    let att = prop(&prop(&token, "attachments"), "0");
    assert_eq!(
        prop(&att, "mime").as_string().as_deref(),
        Some("text/plain")
    );
    assert_ne!(prop(&att, "digest"), png_digest);
    assert!(prop(&cfa, "issuedSupply").loose_eq(&n(666)));

    for (schema, key, asset) in [("Uda", "uda", &uda), ("Cfa", "cfa", &cfa)] {
        let assets = method(&wallet, "listAssets", &[js(&format!(r#"["{schema}"]"#))]).unwrap();
        let listed: js_sys::Array = prop(&assets, key).dyn_into().unwrap();
        assert_eq!(listed.length(), 1);
        assert_eq!(prop(&listed.get(0), "assetId"), prop(asset, "assetId"));
        for other in ["nia", "uda", "cfa", "ifa", "bfa"] {
            if other != key {
                assert!(prop(&assets, other).is_null(), "{schema}: {other}");
            }
        }
    }
}

#[wasm_bindgen_test]
async fn uda_cfa_issue_errors_js() {
    let wallet =
        wallet_with_schemas(vec![AssetSchema::Nia, AssetSchema::Uda, AssetSchema::Cfa]).await;
    let e = wallet
        .issue_asset_cfa(
            "Coll",
            None,
            JsValue::from(0),
            js("[666]"),
            Some(bytes(&[])),
        )
        .unwrap_err();
    assert_eq!(code(&e), "EmptyFile");
    assert_eq!(prop(&e, "filePath").as_string().as_deref(), Some("media"));
    let e = wallet
        .issue_asset_uda(
            "UDA",
            "Unique",
            None,
            JsValue::from(0),
            None,
            vec![bytes(TXT); 21],
        )
        .unwrap_err();
    assert_eq!(code(&e), "InvalidAttachments");
}

#[wasm_bindgen_test]
async fn issue_bfa_reports_supply_and_locations() {
    let (wallet, _online) = funded_wallet(vec![AssetSchema::Nia, AssetSchema::Bfa]).await;
    let unspents: js_sys::Array = wallet
        .list_unspents(JsValue::NULL, false, true, None)
        .await
        .unwrap()
        .dyn_into()
        .unwrap();
    assert!(unspents.length() > 0);
    assert!(unspents.iter().all(|u| {
        prop(&prop(&u, "utxo"), "derivationIndex")
            .as_f64()
            .is_some()
    }));
    let reject_list = "0x00000000000000000000000000000000000000b2";
    let asset = wallet
        .issue_asset_bfa(
            None,
            "Bridged",
            JsValue::from(0),
            JsValue::from(1),
            n(31337),
            "0x00000000000000000000000000000000000000b1",
            Some(reject_list.to_string()),
            false,
            None,
            false,
        )
        .unwrap();
    assert!(prop(&asset, "ticker").is_null());
    let supply = prop(&asset, "knownCirculatingSupply");
    assert!(supply.is_bigint());
    assert!(supply.loose_eq(&JsValue::from(0u64)));
    let evm = prop(&prop(&asset, "rejectList"), "Evm");
    let chain_id = prop(&evm, "chainId");
    assert!(chain_id.is_bigint());
    assert!(chain_id.loose_eq(&JsValue::from(31337u64)));
    assert_eq!(
        prop(&evm, "address").as_string().as_deref(),
        Some(reject_list)
    );
    let bridge = "0x00000000000000000000000000000000000000b1";
    let bridge_evm = prop(&prop(&asset, "bridgeLocation"), "Evm");
    assert_eq!(
        prop(&bridge_evm, "address").as_string().as_deref(),
        Some(bridge)
    );
    let asset_id = prop(&asset, "assetId").as_string().unwrap();
    let metadata = wallet.get_asset_metadata(&asset_id).unwrap();
    assert_eq!(
        prop(&prop(&prop(&metadata, "bridgeLocation"), "Evm"), "address")
            .as_string()
            .as_deref(),
        Some(bridge)
    );
    let exported = wallet.export_contract(&asset_id).unwrap();
    let contract = prop(&exported, "contract");
    assert!(contract.is_instance_of::<js_sys::Uint8Array>());
    assert!(js_sys::Uint8Array::from(contract).length() > 0);
    let media: js_sys::Array = prop(&exported, "media").dyn_into().unwrap();
    assert_eq!(media.length(), 0);
}

#[wasm_bindgen_test]
async fn inflate_begin_returns_result_object() {
    let (wallet, online) = funded_wallet(vec![AssetSchema::Nia, AssetSchema::Ifa]).await;
    let asset = wallet
        .issue_asset_ifa(
            Some("IFA".to_string()),
            "Inflatable",
            JsValue::from(0),
            serde_wasm_bindgen::to_value(&vec![600u64, 400]).unwrap(),
            serde_wasm_bindgen::to_value(&vec![100u64]).unwrap(),
            None,
            false,
            None,
            false,
        )
        .unwrap();
    let asset_id = prop(&asset, "assetId").as_string().unwrap();
    let amounts = || serde_wasm_bindgen::to_value(&vec![50u64]).unwrap();

    let res = wallet
        .inflate_begin(
            online.clone(),
            &asset_id,
            amounts(),
            n(1),
            JsValue::from(1),
            true,
            None,
        )
        .await
        .unwrap();
    assert!(prop(&res, "psbt").is_string());
    assert!(prop(&res, "batchTransferIdx").is_null());
    let details = prop(&res, "details");
    assert_eq!(prop(&details, "minConfirmations").as_f64(), Some(1.0));
    let fascia: js_sys::Uint8Array = prop(&details, "fascia").dyn_into().unwrap();
    assert!(fascia.length() > 0);
    assert!(prop(&details, "entropy").is_bigint());

    let inspection = wallet
        .inspect_fascia(
            &prop(&res, "psbt").as_string().unwrap(),
            &fascia.to_vec(),
            prop(&details, "entropy"),
            n(u64::MAX),
            JsValue::from(u32::MAX),
        )
        .unwrap();
    assert_eq!(
        prop(&inspection, "closeMethod").as_string().unwrap(),
        "OpretFirst"
    );

    let res = wallet
        .inflate_begin(
            online.clone(),
            &asset_id,
            amounts(),
            n(1),
            JsValue::from(1),
            false,
            None,
        )
        .await
        .unwrap();
    assert!(prop(&res, "batchTransferIdx").as_f64().is_some());

    // the batch transfer scope lists the inflation with its unsigned PSBT
    let scope = js_sys::Object::new();
    js_sys::Reflect::set(
        &scope,
        &"BatchTransfer".into(),
        &prop(&res, "batchTransferIdx"),
    )
    .unwrap();
    let scoped: js_sys::Array = wallet
        .list_transfers(JsValue::from_str("AnyOrNone"), scope.into())
        .unwrap()
        .dyn_into()
        .unwrap();
    assert!(scoped.length() > 0);
    let begin_psbt = prop(&res, "psbt")
        .as_string()
        .unwrap()
        .parse::<rgb_lib_wasm::bitcoin::Psbt>()
        .unwrap()
        .serialize();
    for t in scoped.iter() {
        assert_eq!(
            prop(&t, "batchTransferIdx").as_f64(),
            prop(&res, "batchTransferIdx").as_f64()
        );
        assert_eq!(prop(&t, "kind").as_string().as_deref(), Some("Inflation"));
        assert!(prop(&t, "receiveAmountPolicy").is_null());
        let psbt: js_sys::Uint8Array = prop(&t, "psbt").dyn_into().unwrap();
        assert_eq!(psbt.to_vec(), begin_psbt);
    }

    // the change of the inflation right is listed in an array
    let filter = serde_wasm_bindgen::to_value(&AssetFilter::Id(asset_id.clone())).unwrap();
    let transfers: js_sys::Array = wallet
        .list_transfers(filter, JsValue::from_str("All"))
        .unwrap()
        .dyn_into()
        .unwrap();
    let inflation = transfers
        .iter()
        .find(|t| prop(t, "kind").as_string().as_deref() == Some("Inflation"))
        .unwrap();
    let change_utxos: js_sys::Array = prop(&inflation, "changeUtxos").dyn_into().unwrap();
    assert_eq!(change_utxos.length(), 1);
    assert!(prop(&inflation, "changeUtxo").is_undefined());

    // an issuance gives the contract and an inflation gives null
    let consignment = |t: &JsValue| {
        wallet
            .get_consignment(JsValue::from(prop(t, "idx").as_f64().unwrap() as i32))
            .unwrap()
    };
    let issuance = transfers
        .iter()
        .find(|t| prop(t, "kind").as_string().as_deref() == Some("Issuance"))
        .unwrap();
    assert!(prop(&issuance, "psbt").is_null());
    let contract: js_sys::Uint8Array =
        prop(&wallet.export_contract(&asset_id).unwrap(), "contract")
            .dyn_into()
            .unwrap();
    let issued: js_sys::Uint8Array = consignment(&issuance).dyn_into().unwrap();
    assert_eq!(issued.to_vec(), contract.to_vec());
    assert_eq!(
        issued.to_vec(),
        wallet.export_contract_bytes(&asset_id).unwrap()
    );
    assert!(consignment(&inflation).is_null());
}

#[wasm_bindgen_test]
async fn send_begin_takes_amount_sat_as_number_and_bigint() {
    use std::str::FromStr;
    let (sender, sender_online) = funded_wallet(vec![AssetSchema::Nia]).await;
    let asset = sender
        .issue_asset_nia(
            "NIA",
            "Nia",
            JsValue::from(0),
            serde_wasm_bindgen::to_value(&vec![1000u64]).unwrap(),
        )
        .unwrap();
    let asset_id = prop(&asset, "assetId");
    let receiver = wallet().await;
    let receiver_online = online(&receiver).await;
    let data = receiver
        .witness_receive(
            receiver_online,
            None,
            any(),
            whatever(),
            (now_secs() + 100_000).into(),
            endpoints(),
            JsValue::from(1),
            None,
            JsValue::UNDEFINED,
            None,
            None,
        )
        .await
        .unwrap();
    let script =
        rgb_lib_wasm::bitcoin::Address::from_str(&prop(&data, "address").as_string().unwrap())
            .unwrap()
            .assume_checked()
            .script_pubkey();
    let build = js_sys::Function::new_with_args(
        "assetId, data, assignment, witnessData",
        "return { [assetId]: [{ recipientId: data.recipientId, \
         witnessData, assignment, \
         transportEndpoints: ['rpc://127.0.0.1:3000/json-rpc'], publicKey: data.publicKey, \
         encryption: 'Required', expirationTimestamp: data.expirationTimestamp }] };",
    );
    let assignment = serde_wasm_bindgen::to_value(&Assignment::Fungible(100)).unwrap();
    let send_begin = |map: JsValue| {
        sender.send_begin(
            sender_online.clone(),
            map,
            false,
            n(1),
            JsValue::from(1),
            (now_secs() + 3600).into(),
            Some("rpc://127.0.0.1:3000/json-rpc".to_string()),
            JsValue::UNDEFINED,
            true,
            None,
        )
    };
    let recipient = |witness_data: &str| {
        let witness_data = js_sys::eval(&format!("({witness_data})")).unwrap();
        build
            .call4(&JsValue::NULL, &asset_id, &data, &assignment, &witness_data)
            .unwrap()
    };
    for witness_data in [
        "{ amountSat: '1000', blinding: null }",
        "{ amountSat: 2 ** 53, blinding: null }",
        "{ amountSat: 1000, blinding: '1' }",
    ] {
        let e = send_begin(recipient(witness_data)).await.unwrap_err();
        assert_eq!(code(&e), "InvalidArgument", "{witness_data}");
        assert!(
            err(e).starts_with("Invalid recipient map"),
            "{witness_data}"
        );
    }
    let mut errors = Vec::new();
    for (form, witness_data) in [
        ("number", "{ amountSat: 1000, blinding: null }"),
        ("bigint", "{ amountSat: 1000n, blinding: null }"),
        ("no blinding", "{ amountSat: 1000n }"),
    ] {
        let map = recipient(witness_data);
        match send_begin(map).await {
            Ok(res) => {
                let psbt =
                    rgb_lib_wasm::bitcoin::Psbt::from_str(&prop(&res, "psbt").as_string().unwrap())
                        .unwrap();
                assert!(
                    psbt.unsigned_tx
                        .output
                        .iter()
                        .any(|o| o.script_pubkey == script && o.value.to_sat() == 1000)
                );
            }
            Err(e) => errors.push(format!("{form}: {}", err(e))),
        }
    }
    assert!(errors.is_empty(), "{errors:?}");
}

#[wasm_bindgen_test]
async fn begun_send_and_burn_survive_reload_in_camel_case() {
    use std::str::FromStr;
    let txid_of = |psbt: &str| {
        rgb_lib_wasm::bitcoin::Psbt::from_str(psbt)
            .unwrap()
            .unsigned_tx
            .compute_txid()
            .to_string()
    };
    let (sender, sender_online) = funded_wallet(vec![AssetSchema::Nia, AssetSchema::Ifa]).await;
    let fp = prop(&sender.get_keys().unwrap(), "masterFingerprint")
        .as_string()
        .unwrap();
    let nia = sender
        .issue_asset_nia(
            "NIA",
            "Nia",
            JsValue::from(0),
            serde_wasm_bindgen::to_value(&vec![1000u64]).unwrap(),
        )
        .unwrap();
    let receiver = wallet().await;
    let receiver_online = online(&receiver).await;
    let data = receiver
        .witness_receive(
            receiver_online,
            None,
            any(),
            whatever(),
            (now_secs() + 100_000).into(),
            endpoints(),
            JsValue::from(1),
            None,
            JsValue::UNDEFINED,
            None,
            None,
        )
        .await
        .unwrap();
    let map = js_sys::Function::new_with_args(
        "assetId, data",
        "return { [assetId]: [{ recipientId: data.recipientId, \
         witnessData: { amountSat: 1000, blinding: null }, assignment: { Fungible: 100 }, \
         transportEndpoints: ['rpc://127.0.0.1:3000/json-rpc'], publicKey: data.publicKey, \
         encryption: 'Required', expirationTimestamp: data.expirationTimestamp }] };",
    )
    .call2(&JsValue::NULL, &prop(&nia, "assetId"), &data)
    .unwrap();
    let send = sender
        .send_begin(
            sender_online.clone(),
            map,
            false,
            n(1),
            JsValue::from(1),
            (now_secs() + 3600).into(),
            Some("rpc://127.0.0.1:3000/json-rpc".to_string()),
            JsValue::UNDEFINED,
            false,
            None,
        )
        .await
        .unwrap();
    let ifa = sender
        .issue_asset_ifa(
            Some("IFA".to_string()),
            "Ifa",
            JsValue::from(0),
            serde_wasm_bindgen::to_value(&vec![600u64, 400]).unwrap(),
            serde_wasm_bindgen::to_value(&vec![100u64]).unwrap(),
            None,
            false,
            None,
            false,
        )
        .unwrap();
    let ifa_id = prop(&ifa, "assetId").as_string().unwrap();
    let burn = sender
        .burn_begin(
            sender_online,
            &ifa_id,
            n(100),
            None,
            n(1),
            JsValue::from(1),
            false,
            None,
        )
        .await
        .unwrap();
    for res in [&send, &burn] {
        assert!(prop(&prop(res, "details"), "fascia").is_instance_of::<js_sys::Uint8Array>());
    }
    let signed_send = sender
        .sign_psbt(&prop(&send, "psbt").as_string().unwrap(), None)
        .unwrap();
    let signed_burn = sender
        .sign_psbt(&prop(&burn, "psbt").as_string().unwrap(), None)
        .unwrap();
    sender.flush().await.unwrap();
    drop(sender);

    let key = format!("/tmp/rgb_bindings_test/{fp}");
    let stored = await_js(&format!(
        "new Promise((resolve, reject) => {{
            const open = indexedDB.open('rgb_lib_wallet');
            open.onerror = () => reject(open.error);
            open.onsuccess = () => {{
                const get = open.result.transaction('snapshots').objectStore('snapshots')
                    .get('{key}');
                get.onerror = () => reject(get.error);
                get.onsuccess = () => {{ open.result.close(); resolve(get.result); }};
            }};
        }})"
    ))
    .await
    .as_string()
    .unwrap();
    let snapshot: serde_json::Value = serde_json::from_str(&stored).unwrap();
    for txid in [txid_of(&signed_send), txid_of(&signed_burn)] {
        let infos = snapshot["transfer_artifacts"][&txid]["asset_infos"]
            .as_object()
            .unwrap();
        assert!(!infos.is_empty(), "{txid}");
        for info in infos.values() {
            for field in ["assignments_needed", "original_assignments_needed"] {
                let assignments = info[field].as_object().unwrap();
                assert!(assignments.contains_key("nonFungible"), "{field}");
                assert!(!assignments.contains_key("non_fungible"), "{field}");
            }
        }
    }

    let loaded = WasmWallet::load("/tmp/rgb_bindings_test", &fp, None)
        .await
        .unwrap();
    let loaded_online = online(&loaded).await;
    let sent = loaded
        .send_end(loaded_online.clone(), &signed_send)
        .await
        .unwrap();
    assert_eq!(
        prop(&sent, "txid").as_string().unwrap(),
        txid_of(&signed_send)
    );
    let burnt = loaded.burn_end(loaded_online, &signed_burn).await.unwrap();
    assert_eq!(
        prop(&burnt, "txid").as_string().unwrap(),
        txid_of(&signed_burn)
    );
}

#[wasm_bindgen_test]
async fn listing_sync_and_send_end_take_js_values() {
    let wallet = wallet().await;
    let online = online(&wallet).await;
    let pay = async || {
        let address = wallet.get_address().unwrap();
        helper_post(
            "fund",
            &format!(r#"{{"address":"{address}","amount":"0.001"}}"#),
        )
        .await;
        helper_post("mine", r#"{"blocks":1}"#).await;
        esplora_synced().await;
    };
    pay().await;
    let settled = |b: &JsValue| prop(&prop(b, "vanilla"), "settled");

    let balance = wallet
        .get_btc_balance(JsValue::NULL, true, None)
        .await
        .unwrap();
    assert_eq!(settled(&balance), n(0));
    let e = err(wallet
        .get_btc_balance(JsValue::NULL, false, None)
        .await
        .unwrap_err());
    assert_eq!(e, "The Online object is needed to perform this operation");
    let balance = wallet
        .get_btc_balance(online.clone(), false, None)
        .await
        .unwrap();
    assert!(settled(&balance).loose_eq(&JsValue::from(100_000u64)));
    // each listing call sees a new payment only when it syncs
    pay().await;
    for (skip_sync, expected) in [(true, 1), (false, 2)] {
        let unspents: js_sys::Array = wallet
            .list_unspents(online.clone(), false, skip_sync, None)
            .await
            .unwrap()
            .dyn_into()
            .unwrap();
        assert_eq!(unspents.length(), expected);
    }
    pay().await;
    for (online, skip_sync, expected) in [(JsValue::UNDEFINED, true, 2), (online.clone(), false, 3)]
    {
        let txs: js_sys::Array = wallet
            .list_transactions(online, skip_sync, None)
            .await
            .unwrap()
            .dyn_into()
            .unwrap();
        assert_eq!(txs.length(), expected);
    }

    let e = err(wallet
        .sync(online.clone(), JsValue::from_str("bogus"), None)
        .await
        .unwrap_err());
    assert!(e.starts_with("Invalid sync options"), "{e}");
    for options in [
        r#"{"keychain":{"Vanilla":{"lookback":20}},"strategy":"FastSync"}"#,
        r#"{"keychain":"Colored","strategy":"FullScan"}"#,
    ] {
        let options = js_sys::JSON::parse(options).unwrap();
        wallet.sync(online.clone(), options, None).await.unwrap();
    }

    let e = err(wallet
        .send_end(online.clone(), "not a psbt")
        .await
        .unwrap_err());
    assert!(e.starts_with("Invalid PSBT"), "{e}");
}

#[wasm_bindgen_test]
async fn check_indexer_url_reads_arguments() {
    const URL: &str = "http://127.0.0.1:8094/regtest/api";
    assert!(!err(check_indexer_url(URL, "Nope", None).await.unwrap_err()).is_empty());
    let network = rgb_lib_wasm::Error::InvalidBitcoinNetwork {
        network: "regtest".into(),
    };
    let e = err(check_indexer_url(URL, "regtest", None).await.unwrap_err());
    assert_eq!(e, network.to_string());
    let e = err(check_indexer_url("http://127.0.0.1:1", "Regtest", None)
        .await
        .unwrap_err());
    assert!(e.contains("not a valid electrum nor esplora server"), "{e}");
    assert_eq!(
        check_indexer_url(URL, "Regtest", None)
            .await
            .unwrap()
            .as_string(),
        Some("Esplora".into())
    );
}

/// Return the send fixture consignment with no SPV proofs.
fn send_without_proofs() -> Vec<u8> {
    use rgb_lib_wasm::{FileContent, RgbTransfer};
    let mut consignment = RgbTransfer::load(
        &include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/fixtures/inspection/send.rgbc"
        ))[..],
    )
    .unwrap();
    for bw in consignment.bundles.iter_mut() {
        bw.spv_proof = None;
    }
    let mut bytes = vec![];
    consignment.save(&mut bytes).unwrap();
    bytes
}

#[wasm_bindgen_test]
async fn fill_spv_proofs_reads_arguments() {
    use rgb_lib_wasm::{FileContent, RgbTransfer};
    const URL: &str = "http://127.0.0.1:8094/regtest/api";
    let get = |v: &JsValue, key: &str| js_sys::Reflect::get(v, &JsValue::from_str(key)).unwrap();
    let e = err(fill_spv_proofs(&[0], JsValue::from_str(URL), None)
        .await
        .unwrap_err());
    assert!(e.starts_with("Invalid IndexerConfig object:"), "{e}");
    let e = err(fill_spv_proofs(&[0], config(URL), None).await.unwrap_err());
    assert!(e.contains("Invalid consignment"), "{e}");

    // the fixture witnesses are unknown to the indexer
    let bytes = send_without_proofs();
    let consignment = RgbTransfer::load(&bytes[..]).unwrap();
    let fill = fill_spv_proofs(&bytes, config(URL), None).await.unwrap();
    let without: js_sys::Array = get(&fill, "withoutProof").dyn_into().unwrap();
    assert_eq!(without.length(), consignment.bundles.len() as u32);
    for w in without.iter() {
        assert_eq!(
            get(&w, "details"),
            JsValue::from_str("TX is unknown or not mined")
        );
    }
    assert_eq!(get(&fill, "rewritten"), JsValue::FALSE);
    assert!(get(&fill, "consignment").is_null());

    // an indexer that proves every witness
    js_sys::eval(
        r#"globalThis.__origFetch = globalThis.fetch;
        globalThis.fetch = function (input, init) {
            const u = input instanceof Request ? input.url : String(input);
            if (u.includes('/merkle-proof')) {
                const resp = new Response('{"block_height":1,"merkle":[],"pos":0}', {status: 200});
                return Promise.resolve(Object.defineProperty(resp, 'url', {value: u}));
            }
            return globalThis.__origFetch(input, init);
        };"#,
    )
    .unwrap();
    let fill = fill_spv_proofs(&bytes, config(URL), None).await;
    js_sys::eval("globalThis.fetch = globalThis.__origFetch;").unwrap();
    let fill = fill.unwrap();
    assert_eq!(get(&fill, "rewritten"), JsValue::TRUE);
    let filled: js_sys::Uint8Array = get(&fill, "consignment").dyn_into().unwrap();
    let filled = RgbTransfer::load(&filled.to_vec()[..]).unwrap();
    for bw in filled.bundles.iter() {
        assert_eq!(bw.spv_proof.as_ref().unwrap().block_height.get(), 1);
    }
}

#[wasm_bindgen_test]
async fn validate_consignment_reads_arguments() {
    use rgb_lib_wasm::bdk_wallet::bitcoin::consensus::serialize;
    use rgb_lib_wasm::{ConsignmentExt, FileContent, RgbTransfer};
    const URL: &str = "http://127.0.0.1:8094/regtest/api";
    let options = |txid: Option<&str>, asset_id: Option<&str>| {
        let txid = txid.map_or("null".to_string(), |t| format!(r#""{t}""#));
        let asset_id = asset_id.map_or("null".to_string(), |a| format!(r#""{a}""#));
        js(&format!(
            r#"{{"bitcoinNetwork":"Regtest","offchainTxid":{txid},"expectedAssetId":{asset_id}}}"#
        ))
    };
    let validate = |urls: JsValue, options: JsValue| {
        let bytes = send_without_proofs();
        let none = JsValue::NULL;
        async move { validate_consignment(&bytes, config(URL), urls, none, options, None).await }
    };
    let map = || JsValue::from(js_sys::Map::new());

    let e = validate(js_sys::Object::new().into(), options(None, None))
        .await
        .unwrap_err();
    assert_eq!(code(&e), "InvalidArgument");
    let e = validate(map(), JsValue::from_str("Regtest"))
        .await
        .unwrap_err();
    assert_eq!(code(&e), "InvalidArgument");
    let e = validate_consignment(
        &send_without_proofs(),
        config(URL),
        map(),
        JsValue::from(256),
        options(None, None),
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(code(&e), "InvalidArgument");
    let zeros = "0".repeat(64);
    let e = validate(map(), options(Some(&zeros), None))
        .await
        .unwrap_err();
    assert_eq!(code(&e), "OffchainTxidNotFound");
    assert_eq!(prop(&e, "txid"), JsValue::from_str(&zeros));
    // the expected asset ID
    let consignment = RgbTransfer::load(&send_without_proofs()[..]).unwrap();
    let mint = RgbTransfer::load(
        &include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/fixtures/inspection/mint.rgbc"
        ))[..],
    )
    .unwrap();
    let expected = mint.contract_id().to_string();
    let actual = consignment.contract_id().to_string();
    let e = validate(map(), options(Some(&zeros), Some(&expected)))
        .await
        .unwrap_err();
    assert_eq!(code(&e), "AssetIdMismatch");
    assert_eq!(prop(&e, "expected"), JsValue::from_str(&expected));
    assert_eq!(prop(&e, "actual"), JsValue::from_str(&actual));
    // the fixture witnesses are unknown to the indexer
    let e = validate(map(), options(None, None)).await.unwrap_err();
    assert_eq!(code(&e), "ConsignmentValidationFailed");

    // an indexer that has every witness mined
    let raw = js_sys::Object::new();
    for bw in consignment.bundles.iter() {
        let tx = js_sys::Uint8Array::from(&serialize(&bw.tx)[..]);
        js_sys::Reflect::set(&raw, &bw.witness_id().to_string().into(), &tx).unwrap();
    }
    js_sys::Reflect::set(&js_sys::global(), &"__raw".into(), &raw).unwrap();
    js_sys::eval(
        r#"globalThis.__origFetch = globalThis.fetch;
        globalThis.fetch = function (input, init) {
            const u = input instanceof Request ? input.url : String(input);
            const m = u.match(/\/tx\/([0-9a-f]{64})\/(raw|status)$/);
            if (m) {
                const body = m[2] === 'raw' ? globalThis.__raw[m[1]]
                    : '{"confirmed":true,"block_height":5,"block_time":1700000000}';
                const resp = new Response(body, {status: 200});
                return Promise.resolve(Object.defineProperty(resp, 'url', {value: u}));
            }
            return globalThis.__origFetch(input, init);
        };"#,
    )
    .unwrap();
    let valid = validate(map(), options(None, None)).await;
    let inspected = validate(map(), js(r#"{"bitcoinNetwork":"Regtest","inspect":"All"}"#)).await;
    js_sys::eval("globalThis.fetch = globalThis.__origFetch;").unwrap();
    let valid = valid.unwrap();
    assert_eq!(prop(&valid, "isTransfer"), JsValue::TRUE);
    assert!(prop(&valid, "safeHeight").is_null());
    assert_eq!(prop(&valid, "assetSchema"), JsValue::from_str("Nia"));
    let witnesses: js_sys::Array = prop(&valid, "witnesses").dyn_into().unwrap();
    assert_eq!(witnesses.length(), 2);
    let mined = prop(&prop(&witnesses.get(0), "status"), "mined");
    assert!(prop(&mined, "timestamp").is_bigint());
    assert!(prop(&mined, "blockHash").is_null());
    assert!(prop(&valid, "inspection").is_null());
    let inspection = prop(&inspected.unwrap(), "inspection");
    let witnesses: js_sys::Array = prop(&inspection, "witnesses").dyn_into().unwrap();
    assert_eq!(witnesses.length(), 2);
    for witness in witnesses.iter() {
        assert_eq!(
            prop(&witness, "closeMethod"),
            JsValue::from_str("OpretFirst")
        );
    }
    assert!(ts_decl("ValidationOptions").contains("inspect?: BundleFilter | null;"));
    assert!(ts_decl("ConsignmentValidation").contains("inspection: ConsignmentInspection | null;"));
}

#[wasm_bindgen_test]
async fn one_step_calls_need_online() {
    let wallet = wallet().await;
    let online = || serde_wasm_bindgen::to_value(&Online { id: 1 }).unwrap();
    let map = || js_sys::Object::new().into();
    let e = err(wallet
        .send(
            online(),
            map(),
            false,
            n(1),
            JsValue::from(1),
            JsValue::from(now_secs() + 3600),
            None,
            None,
        )
        .await
        .unwrap_err());
    assert!(e.starts_with("Wallet is offline"), "{e}");
    let e = err(wallet
        .send(
            online(),
            map(),
            false,
            n(1),
            JsValue::from(1),
            JsValue::from_str("soon"),
            None,
            None,
        )
        .await
        .unwrap_err());
    assert!(e.starts_with("Invalid expiration timestamp:"), "{e}");
}

#[wasm_bindgen_test]
async fn one_step_calls_return_results() {
    let (wallet, online) = funded_wallet(vec![AssetSchema::Nia, AssetSchema::Ifa]).await;
    let created = wallet
        .create_utxos(
            online.clone(),
            false,
            true,
            JsValue::from(1),
            JsValue::UNDEFINED,
            n(1),
            true,
            None,
        )
        .await
        .unwrap();
    assert_eq!(created, 1);
    let txid = wallet
        .send_btc(
            online.clone(),
            &wallet.get_address().unwrap(),
            n(1000),
            n(1),
            true,
            None,
        )
        .await
        .unwrap();
    txid.parse::<rgb_lib_wasm::bitcoin::Txid>().unwrap();

    let asset = wallet
        .issue_asset_ifa(
            Some("IFA".to_string()),
            "Inflatable",
            JsValue::from(0),
            serde_wasm_bindgen::to_value(&vec![600u64, 400]).unwrap(),
            serde_wasm_bindgen::to_value(&vec![100u64]).unwrap(),
            None,
            false,
            None,
            false,
        )
        .unwrap();
    let asset_id = prop(&asset, "assetId").as_string().unwrap();
    let res = wallet
        .inflate(
            online.clone(),
            &asset_id,
            serde_wasm_bindgen::to_value(&vec![50u64]).unwrap(),
            n(1),
            JsValue::from(1),
            None,
        )
        .await
        .unwrap();
    assert!(prop(&res, "txid").is_string());
    assert!(prop(&res, "batchTransferIdx").as_f64().is_some());
    assert!(prop(&res, "entropy").is_bigint());

    let txid = wallet
        .drain_to(
            online.clone(),
            &wallet_with_schemas(vec![AssetSchema::Nia])
                .await
                .get_address()
                .unwrap(),
            n(1),
            None,
        )
        .await
        .unwrap();
    txid.parse::<rgb_lib_wasm::bitcoin::Txid>().unwrap();
}

async fn funded_with(btc: &str) -> (WasmWallet, JsValue) {
    let wallet = wallet().await;
    let online = online(&wallet).await;
    let address = wallet.get_address().unwrap();
    helper_post(
        "fund",
        &format!(r#"{{"address":"{address}","amount":"{btc}"}}"#),
    )
    .await;
    esplora_synced().await;
    full_sync(&wallet, &online).await;
    (wallet, online)
}

fn insufficient(e: JsValue) -> (u64, u64) {
    assert_eq!(code(&e), "InsufficientBitcoins", "{}", err(e.clone()));
    let big = |key: &str| u64::try_from(prop(&e, key)).unwrap();
    let (needed, available) = (big("needed"), big("available"));
    err(e);
    (needed, available)
}

fn pending_len(wallet: &WasmWallet) -> u32 {
    js_sys::Array::from(&wallet.list_pending_vanilla_txs().unwrap()).length()
}

#[wasm_bindgen_test]
async fn create_utxos_exact_partial_funds() {
    let (wallet, online) = funded_with("0.000026").await;
    let begin = wallet
        .create_utxos_begin(
            online.clone(),
            false,
            true,
            JsValue::from(5),
            JsValue::from(1000),
            n(1),
            true,
            false,
            None,
        )
        .await
        .unwrap_err();
    let one_step = wallet
        .create_utxos(
            online.clone(),
            false,
            true,
            JsValue::from(5),
            JsValue::from(1000),
            n(1),
            true,
            None,
        )
        .await
        .unwrap_err();
    for e in [begin, one_step] {
        let (needed, available) = insufficient(e);
        assert_eq!(available, 2600);
        assert!(needed > 5000);
    }
    assert_eq!(pending_len(&wallet), 0);
    let created = wallet
        .create_utxos(
            online,
            false,
            false,
            JsValue::from(5),
            JsValue::from(1000),
            n(1),
            true,
            None,
        )
        .await
        .unwrap();
    assert_eq!(created, 2);
}

#[wasm_bindgen_test]
async fn create_utxos_exact_short_by_fee() {
    let (wallet, online) = funded_with("0.0000205").await;
    let e = wallet
        .create_utxos_begin(
            online.clone(),
            false,
            true,
            JsValue::from(2),
            JsValue::from(1000),
            n(1),
            true,
            false,
            None,
        )
        .await
        .unwrap_err();
    let (needed, available) = insufficient(e);
    assert_eq!(available, 2050);
    assert!(needed > 2050);
    assert_eq!(pending_len(&wallet), 0);
    let created = wallet
        .create_utxos(
            online,
            false,
            false,
            JsValue::from(2),
            JsValue::from(1000),
            n(1),
            true,
            None,
        )
        .await
        .unwrap();
    assert_eq!(created, 1);
}

#[wasm_bindgen_test]
async fn refresh_reports_proxy_failures_to_js() {
    // Stub the proxies on ports 1 to 5. The proxy on port 3000 answers all but `transfer.list`.
    js_sys::eval(
        r#"if (!globalThis.__lookupFetch) {
            globalThis.__lookupFetch = globalThis.fetch;
            globalThis.fetch = async function (input, init) {
                const orig = () => globalThis.__lookupFetch.call(this, input, init);
                if (!(input instanceof Request)) return orig();
                const url = new URL(input.url);
                const stub = { '1': 'down', '2': 'http', '3': 'jsonrpc', '4': 'invalid', '5': 'stall' }[url.port];
                if (!stub || url.pathname !== '/json-rpc') return orig();
                let method = null;
                try { method = (await input.clone().json()).method; } catch (e) {}
                if (method !== 'transfer.list') {
                    const body = await input.clone().arrayBuffer();
                    url.port = '3000';
                    return globalThis.__lookupFetch.call(this, url.href, { method: input.method, headers: input.headers, body });
                }
                if (stub === 'down') return orig();
                const headers = { 'content-type': 'application/json' };
                let resp;
                if (stub === 'http') resp = new Response('unavailable', { status: 503 });
                else if (stub === 'jsonrpc') resp = new Response('{"jsonrpc":"2.0","id":null,"error":{"code":-32603,"message":"internal"}}', { status: 200, headers });
                else if (stub === 'invalid') resp = new Response('not valid json', { status: 200, headers });
                else {
                    // the body never ends; an abort errors it with the abort reason, as fetch does
                    const signal = input.signal;
                    resp = new Response(new ReadableStream({ start(c) { signal.addEventListener('abort', () => c.error(signal.reason)); } }), { status: 200, headers });
                }
                // reqwest parses the response URL
                Object.defineProperty(resp, 'url', { value: input.url });
                return resp;
            };
        }"#,
    )
    .unwrap();
    let wallet = wallet().await;
    let online = online(&wallet).await;
    let mut idxs = vec![];
    for port in 1..=6 {
        let eps = if port == 6 {
            endpoints()
        } else {
            serde_wasm_bindgen::to_value(&vec![format!("rpc://127.0.0.1:{port}/json-rpc")]).unwrap()
        };
        let data = wallet
            .witness_receive(
                online.clone(),
                None,
                any(),
                whatever(),
                (now_secs() + 100_000).into(),
                eps,
                JsValue::from(1),
                None,
                JsValue::UNDEFINED,
                None,
                None,
            )
            .await
            .unwrap();
        idxs.push(prop(&data, "batchTransferIdx"));
    }

    let res = js_sys::Map::from(
        wallet
            .refresh(online, None, js_sys::Array::new().into(), true, None)
            .await
            .unwrap(),
    );
    let names = [
        "ProxyUnreachable",
        "ProxyHttpError",
        "ProxyJsonRpcError",
        "ProxyInvalidResponse",
        "ProxyTimeout",
    ];
    for (port, (idx, name)) in (1..).zip(idxs.iter().zip(names)) {
        let entry = res.get(idx);
        let failure = prop(&entry, "failure");
        assert_eq!(code(&failure), name);
        err(failure.clone());
        let kind = failure;
        let endpoint = prop(&kind, "endpoint").as_string().unwrap();
        assert!(
            endpoint.ends_with(&format!("127.0.0.1:{port}/json-rpc")),
            "{endpoint}"
        );
        assert!(prop(&entry, "updatedStatus").is_null());
        match name {
            "ProxyHttpError" => assert_eq!(prop(&kind, "status").as_f64(), Some(503.0)),
            "ProxyJsonRpcError" => {
                assert_eq!(prop(&kind, "jsonRpcCode").as_f64(), Some(-32603.0))
            }
            _ => {}
        }
    }
    let entry = res.get(&idxs[5]);
    assert!(prop(&entry, "failure").is_null());
    assert!(prop(&entry, "updatedStatus").is_null());

    for idx in &idxs {
        let scope = js_sys::Object::new();
        js_sys::Reflect::set(&scope, &"BatchTransfer".into(), idx).unwrap();
        let transfers: js_sys::Array = wallet
            .list_transfers(JsValue::from_str("AnyOrNone"), scope.into())
            .unwrap()
            .dyn_into()
            .unwrap();
        assert!(transfers.length() > 0);
        for t in transfers.iter() {
            assert_eq!(
                prop(&t, "status").as_string().as_deref(),
                Some("WaitingCounterparty")
            );
        }
    }
}

const ABORT_URL: &str = "http://abort.invalid/api";

// Serve `ABORT_URL` from a stub that counts requests. With `stall`, it answers only on abort. A
// string `stall` stalls only the URLs that contain it. `onStall` runs on each stalled request.
fn abort_stub(stall: bool) {
    js_sys::eval(&format!(
        r#"globalThis.__origFetch = globalThis.__origFetch || globalThis.fetch;
        globalThis.__stub = {{ count: 0, aborts: 0, stall: {stall} }};
        globalThis.fetch = function (input, init) {{
            const u = input instanceof Request ? input.url : String(input);
            if (!u.startsWith('{ABORT_URL}')) return globalThis.__origFetch(input, init);
            const s = globalThis.__stub;
            s.count++;
            const signal = (init && init.signal) || (input instanceof Request ? input.signal : null);
            if (s.stall === true || (typeof s.stall === 'string' && u.includes(s.stall)))
                return new Promise((_, rej) => {{
                    if (signal) signal.addEventListener('abort',
                        () => {{ s.aborts++; rej(signal.reason); }}, {{ once: true }});
                    if (s.onStall) s.onStall();
                }});
            let body = '0f9188f13cb7b2c71f2a335e3a4fc328bf5beb436012afca590b1a11466e2206';
            if (u.endsWith('/blocks')) body = JSON.stringify([{{ id: body, height: 0, version: 1,
                timestamp: 1296688602, tx_count: 1, size: 285, weight: 1140,
                merkle_root: '4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b',
                previousblockhash: null, mediantime: 1296688602, nonce: 2, bits: 545259519,
                difficulty: 0 }}]);
            else if (u.includes('/scripthash/')) body = '[]';
            const resp = new Response(body, {{ status: 200 }});
            return Promise.resolve(Object.defineProperty(resp, 'url', {{ value: u }}));
        }};"#
    ))
    .unwrap();
}

fn stub_restore() {
    js_sys::eval("globalThis.fetch = globalThis.__origFetch;").unwrap();
}

fn stub_set_stall(stall: bool) {
    js_sys::eval(&format!("globalThis.__stub.stall = {stall};")).unwrap();
}

fn stub_count(key: &str) -> f64 {
    js_sys::eval(&format!("globalThis.__stub.{key}"))
        .unwrap()
        .as_f64()
        .unwrap()
}

fn js_signal(code: &str) -> Option<JsAbortSignal> {
    Some(js_sys::eval(code).unwrap().unchecked_into())
}

fn abort_options() -> JsValue {
    online_options(
        &format!(
            r#"{{"indexerConfig":{{"Esplora":{{"url":"{ABORT_URL}"}}}},
        "skipConsistencyCheck":true,"failedWitnessReceiveGraceSecs":604800,"proxyAuthKeys":{{}},
        "vanillaSyncLookback":20}}"#
        ),
        &js_sys::Map::new(),
    )
}

fn full_scan() -> JsValue {
    js_sys::JSON::parse(r#"{"keychain":"Colored","strategy":"FullScan"}"#).unwrap()
}

#[wasm_bindgen_test]
async fn signal_abort_controller_stops_go_online_in_flight() {
    abort_stub(true);
    let wallet = wallet().await;
    let signal = js_signal(
        "(() => { const c = new AbortController(); setTimeout(() => c.abort(), 300); \
         return c.signal; })()",
    );
    let start = js_sys::Date::now();
    let res = wallet.go_online(abort_options(), signal).await;
    assert_eq!(err(res.unwrap_err()), "Aborted");
    assert!(js_sys::Date::now() - start < 5000.0);
    assert!(stub_count("aborts") >= 1.0);
    // the borrow is released
    wallet.get_wallet_data().unwrap();
    stub_set_stall(false);
    let res = wallet.go_online(abort_options(), None).await;
    stub_restore();
    res.unwrap();
}

#[wasm_bindgen_test]
async fn signal_timeout_stops_sync() {
    abort_stub(false);
    let wallet = wallet().await;
    let online = wallet.go_online(abort_options(), None).await.unwrap();
    stub_set_stall(true);
    let res = wallet
        .sync(
            online.clone(),
            full_scan(),
            js_signal("AbortSignal.timeout(300)"),
        )
        .await;
    assert_eq!(err(res.unwrap_err()), "Aborted");
    stub_set_stall(false);
    let res = wallet.sync(online, full_scan(), None).await;
    stub_restore();
    res.unwrap();
}

#[wasm_bindgen_test]
async fn signal_already_aborted_stops_every_call() {
    use rgb_lib_wasm::{Encryption, wallet::Recipient};
    abort_stub(false);
    let wallet = wallet().await;
    let online = serde_wasm_bindgen::to_value(&Online { id: 1 }).unwrap();
    let recipient = serde_wasm_bindgen::to_value(&Recipient {
        recipient_id: "id".to_string(),
        witness_data: None,
        assignment: Assignment::Fungible(1),
        transport_endpoints: vec![],
        public_key: None,
        encryption: Encryption::Optional,
        expiration_timestamp: None,
    })
    .unwrap();
    let fired = || js_signal("AbortSignal.abort()");
    let o = || online.clone();
    let empty = || JsValue::from(js_sys::Object::new());
    let amounts = || JsValue::from(js_sys::Array::of1(&JsValue::from(1)));
    let errs = vec![
        wallet.go_online(abort_options(), fired()).await.err(),
        wallet.sync(o(), full_scan(), fired()).await.err(),
        wallet
            .refresh(o(), None, js_sys::Array::new().into(), false, fired())
            .await
            .err(),
        wallet
            .create_utxos_begin(
                o(),
                false,
                false,
                JsValue::UNDEFINED,
                JsValue::UNDEFINED,
                n(1),
                false,
                false,
                fired(),
            )
            .await
            .err(),
        wallet
            .send_begin(
                o(),
                empty(),
                false,
                n(1),
                JsValue::from(1),
                0.into(),
                None,
                JsValue::UNDEFINED,
                false,
                fired(),
            )
            .await
            .err(),
        wallet
            .send_btc_begin(o(), "addr", n(1000), n(1), false, false, fired())
            .await
            .err(),
        wallet
            .drain_to_begin(o(), "addr", n(1), false, fired())
            .await
            .err(),
        wallet
            .inflate_begin(o(), "id", amounts(), n(1), JsValue::from(1), false, fired())
            .await
            .err(),
        wallet
            .burn_begin(
                o(),
                "id",
                n(1),
                None,
                n(1),
                JsValue::from(1),
                false,
                fired(),
            )
            .await
            .err(),
        wallet
            .link_begin(
                o(),
                "id",
                "id",
                n(1),
                JsValue::from(1),
                false,
                false,
                fired(),
            )
            .await
            .err(),
        wallet
            .mint_begin(
                o(),
                "id",
                recipient,
                n(1),
                n(1),
                JsValue::from(1),
                "rpc://x",
                fired(),
            )
            .await
            .err(),
        wallet.get_btc_balance(o(), false, fired()).await.err(),
        wallet.list_unspents(o(), false, false, fired()).await.err(),
        wallet
            .list_rejected_allocations(o(), "id".to_string(), fired())
            .await
            .err(),
        wallet.list_transactions(o(), false, fired()).await.err(),
        wallet
            .blind_receive(
                o(),
                None,
                any(),
                whatever(),
                0.into(),
                endpoints(),
                JsValue::from(1),
                None,
                JsValue::UNDEFINED,
                fired(),
            )
            .await
            .err(),
        wallet
            .witness_receive(
                o(),
                None,
                any(),
                whatever(),
                0.into(),
                endpoints(),
                JsValue::from(1),
                None,
                JsValue::UNDEFINED,
                None,
                fired(),
            )
            .await
            .err(),
        wallet
            .create_utxos(
                o(),
                false,
                false,
                JsValue::UNDEFINED,
                JsValue::UNDEFINED,
                n(1),
                false,
                fired(),
            )
            .await
            .err(),
        wallet
            .send(
                o(),
                empty(),
                false,
                n(1),
                JsValue::from(1),
                0.into(),
                None,
                fired(),
            )
            .await
            .err(),
        wallet
            .send_btc(o(), "addr", n(1000), n(1), false, fired())
            .await
            .err(),
        wallet
            .fail_transfers(o(), JsValue::UNDEFINED, false, false, fired())
            .await
            .err(),
        wallet
            .get_fee_estimation(o(), JsValue::from(1), fired())
            .await
            .err(),
        wallet.drain_to(o(), "addr", n(1), fired()).await.err(),
        wallet
            .inflate(o(), "id", amounts(), n(1), JsValue::from(1), fired())
            .await
            .err(),
        wallet
            .burn(o(), "id", n(1), None, n(1), JsValue::from(1), fired())
            .await
            .err(),
        wallet
            .link(o(), "id", "id", n(1), JsValue::from(1), false, fired())
            .await
            .err(),
        wallet.backup_to_store(fired()).await.err(),
        wallet.ensure_initial_backup(fired()).await.err(),
        wallet.restore_from_store(fired()).await.err(),
        wallet.backup_store_info(fired()).await.err(),
        check_proxy_url(ABORT_URL, fired()).await.err(),
        check_indexer_url(ABORT_URL, "Regtest", fired()).await.err(),
        fill_spv_proofs(&[0], config(ABORT_URL), fired())
            .await
            .err(),
    ];
    let count = stub_count("count");
    stub_restore();
    for e in errs {
        assert_eq!(e.map(err).as_deref(), Some("Aborted"));
    }
    assert_eq!(count, 0.0);
}

/// Return a signal that fires when the stub stalls a request.
fn stall_signal() -> Option<JsAbortSignal> {
    js_signal(
        "(() => { const c = new AbortController(); globalThis.__stub.onStall = () => c.abort(); \
         return c.signal; })()",
    )
}

#[wasm_bindgen_test]
async fn signal_stops_free_calls_in_flight() {
    let bytes = send_without_proofs();
    abort_stub(true);
    // each request stalls and fires the signal. Its abort event fires before the next case
    let mut errs = vec![];
    let mut aborts = vec![];
    errs.push(
        check_indexer_url(ABORT_URL, "Regtest", stall_signal())
            .await
            .err(),
    );
    aborts.push(stub_count("aborts"));
    errs.push(check_proxy_url(ABORT_URL, stall_signal()).await.err());
    aborts.push(stub_count("aborts"));
    // the proof lookup stalls after the indexer check
    js_sys::eval("globalThis.__stub.stall = '/merkle-proof';").unwrap();
    errs.push(
        fill_spv_proofs(&bytes, config(ABORT_URL), stall_signal())
            .await
            .err(),
    );
    aborts.push(stub_count("aborts"));
    stub_restore();
    for e in errs {
        assert_eq!(e.map(err).as_deref(), Some("Aborted"));
    }
    assert_eq!(aborts, [1.0, 2.0, 3.0]);
}

#[wasm_bindgen_test]
async fn signal_refuses_a_fake_signal() {
    abort_stub(false);
    let wallet = wallet().await;
    let online = wallet.go_online(abort_options(), None).await.unwrap();
    for fake in ["({})", "Object.create(AbortSignal.prototype)"] {
        let res = wallet
            .refresh(
                online.clone(),
                None,
                js_sys::Array::new().into(),
                true,
                js_signal(fake),
            )
            .await;
        assert_eq!(err(res.unwrap_err()), "Invalid AbortSignal");
    }
    let res = wallet
        .refresh(online, None, js_sys::Array::new().into(), true, None)
        .await;
    stub_restore();
    res.unwrap();
}

const VSS_SERVER_URL: &str = "http://127.0.0.1:8082/vss";

/// A memory store that follows the `BackupStore` contract. `mode` breaks versioned writes. `hook`
/// runs before each call.
const MEMORY_STORE_JS: &str = r#"(() => {
    const s = { data: new Map(), calls: [], active: 0, maxActive: 0, delayMs: 0, mode: 'ok',
        hook: null };
    const conflict = () => Object.assign(new Error('version conflict'), { code: 'CONFLICT' });
    const run = async (call, f) => {
        s.calls.push(call);
        s.active += 1;
        s.maxActive = Math.max(s.maxActive, s.active);
        try {
            if (s.hook) await s.hook(call);
            if (s.delayMs) await new Promise(r => setTimeout(r, s.delayMs));
            return f();
        } finally {
            s.active -= 1;
        }
    };
    s.read = (ns, key) => run(['read', ns, key], () => {
        const e = s.data.get(ns + '/' + key);
        return e ? { value: e.value.slice(), version: e.version } : null;
    });
    s.write = (ns, key, value, expected) => run(['write', ns, key, expected, value.length], () => {
        const k = ns + '/' + key;
        const cur = s.data.get(k);
        let ok;
        if (s.mode === 'ignoreExpected') ok = true;
        else if (expected === undefined) ok = !cur || s.mode === 'createOverwrites';
        else ok = !!cur && cur.version === Number(expected);
        if (!ok) throw conflict();
        const version = (cur ? cur.version : 0) + 1;
        s.data.set(k, { value: value.slice(), version });
        return s.mode === 'noVersion' ? undefined : version;
    });
    s.remove = (ns, key, version) => run(['remove', ns, key, version], () => {
        const k = ns + '/' + key;
        const cur = s.data.get(k);
        if (version !== undefined && (!cur || cur.version !== Number(version))) throw conflict();
        s.data.delete(k);
    });
    s.list = ns => run(['list', ns], () =>
        [...s.data.keys()].filter(k => k.startsWith(ns + '/')).map(k => k.slice(ns.length + 1)));
    return s;
})()"#;

fn memory_store() -> JsValue {
    js_sys::eval(MEMORY_STORE_JS).unwrap()
}

fn run_on(target: &JsValue, body: &str) -> JsValue {
    js_sys::Function::new_with_args("s", body)
        .call1(&JsValue::NULL, target)
        .unwrap()
}

/// Return a signal that fires when `store` starts its next `call`. Then `then` runs in the hook.
fn signal_at(store: &JsValue, call: &str, then: &str) -> Option<JsAbortSignal> {
    let body = format!(
        "const c = new AbortController(); \
         s.hook = x => {{ if (x[0] !== '{call}') return; s.hook = null; c.abort(); {then} }}; \
         return c.signal;"
    );
    Some(run_on(store, &body).unchecked_into())
}

const HOLD: &str = "return new Promise(() => {});";

/// A backup destination: a memory store from JS, or a VSS store.
struct Dest {
    memory: Option<JsValue>,
    store_id: String,
    signing_key: SecretKey,
    key: SecretKey,
}

impl Dest {
    fn new(memory: bool) -> Self {
        let secp = Secp256k1::new();
        let (signing_key, pubkey) = secp.generate_keypair(&mut OsRng);
        let (key, _) = secp.generate_keypair(&mut OsRng);
        Self {
            memory: memory.then(memory_store),
            store_id: format!("kv-{pubkey}"),
            signing_key,
            key,
        }
    }

    fn both() -> [Self; 2] {
        [Self::new(true), Self::new(false)]
    }

    fn vss_config(&self) -> VssBackupConfig {
        VssBackupConfig::new(
            VSS_SERVER_URL.to_string(),
            self.store_id.clone(),
            self.signing_key,
            self.key,
        )
    }

    fn configure(&self, wallet: &WasmWallet) {
        let key = self.key.secret_bytes();
        match &self.memory {
            Some(store) => wallet
                .configure_backup_store(store.clone().unchecked_into(), &self.store_id, &key)
                .unwrap(),
            None => wallet
                .configure_vss_backup(
                    VSS_SERVER_URL,
                    &self.store_id,
                    &self.signing_key.secret_bytes(),
                    &key,
                )
                .unwrap(),
        }
    }

    fn raw(&self) -> Box<dyn KvStore> {
        match &self.memory {
            Some(store) => Box::new(JsKvStore::new(store.clone()).unwrap()),
            None => Box::new(VssStore::new(&self.vss_config())),
        }
    }

    async fn stored(&self, fingerprint: &str) -> Option<StoredValue> {
        let key = backup_key(fingerprint);
        self.raw().read("backup", &key).await.unwrap()
    }
}

/// The store key of the Regtest backup of a wallet.
fn backup_key(fingerprint: &str) -> String {
    format!("wallet/{fingerprint}/Regtest")
}

/// Two wallet objects with the same keys and their own data dirs.
async fn wallet_pair() -> (WasmWallet, WasmWallet, SinglesigKeys) {
    let (wd, keys) = wallet_json(vec![AssetSchema::Nia]);
    let mut data: WalletData = serde_json::from_str(&wd).unwrap();
    let mut make = async |n: u8| {
        data.data_dir = format!("/tmp/rgb_kv-{n}-{}", js_sys::Date::now());
        let wd = serde_json::to_string(&data).unwrap();
        WasmWallet::create(js(&wd), js(&keys)).await.unwrap()
    };
    let (a, b) = (make(0).await, make(1).await);
    (a, b, serde_json::from_str(&keys).unwrap())
}

fn version(v: JsValue) -> i64 {
    i64::try_from(v).unwrap()
}

async fn kv_contract(store: &dyn KvStore) {
    let ns = "contract";
    let conflict = |r: Result<i64, rgb_lib_wasm::Error>| {
        assert!(
            matches!(
                r,
                Err(rgb_lib_wasm::Error::BackupStoreVersionConflict { .. })
            ),
            "{r:?}"
        )
    };
    let read = async |k| store.read(ns, k).await.unwrap();
    assert_eq!(read("a").await, None);
    assert!(store.list(ns).await.unwrap().is_empty());
    conflict(store.write(ns, "a", vec![1], Some(1)).await);
    assert!(matches!(
        store.remove(ns, "a", Some(1)).await,
        Err(rgb_lib_wasm::Error::BackupStoreVersionConflict { .. })
    ));
    assert_eq!(read("a").await, None);
    let v1 = store.write(ns, "a", vec![1], None).await.unwrap();
    assert!(v1 >= 1);
    let first = Some(StoredValue {
        value: vec![1],
        version: v1,
    });
    assert_eq!(read("a").await, first);
    conflict(store.write(ns, "a", vec![2], None).await);
    assert_eq!(read("a").await, first);
    conflict(store.write(ns, "a", vec![2], Some(v1 + 1)).await);
    assert_eq!(read("a").await, first);
    let big = vec![9; 64 * 1024];
    let v2 = store.write(ns, "a", big.clone(), Some(v1)).await.unwrap();
    assert!(v2 > v1);
    assert_eq!(
        read("a").await,
        Some(StoredValue {
            value: big,
            version: v2
        })
    );
    store.write(ns, "b", vec![], None).await.unwrap();
    store.write(ns, "c", vec![3], None).await.unwrap();
    let mut keys = store.list(ns).await.unwrap();
    keys.sort();
    assert_eq!(keys, ["a", "b", "c"]);
    assert!(store.list("other").await.unwrap().is_empty());
    assert!(matches!(
        store.remove(ns, "a", Some(v1)).await,
        Err(rgb_lib_wasm::Error::BackupStoreVersionConflict { .. })
    ));
    assert!(read("a").await.is_some());
    store.remove(ns, "a", Some(v2)).await.unwrap();
    assert_eq!(read("a").await, None);
    store.remove(ns, "b", None).await.unwrap();
    store.remove(ns, "b", None).await.unwrap();
    store.remove(ns, "c", None).await.unwrap();
    assert!(store.list(ns).await.unwrap().is_empty());
}

#[wasm_bindgen_test]
async fn backup_store_contract() {
    kv_contract(&JsKvStore::new(memory_store()).unwrap()).await;
    let vss = Dest::new(false);
    kv_contract(&VssStore::new(&vss.vss_config())).await;
}

#[wasm_bindgen_test]
async fn backup_store_backup_and_restore() {
    let dest = Dest::new(true);
    let store = dest.memory.as_ref().unwrap();
    let (a, b, keys) = wallet_pair().await;
    let online = online(&a).await;
    let exp = JsValue::from(now_secs() + 100_000);
    let receive = a
        .witness_receive(
            online,
            None,
            any(),
            whatever(),
            exp,
            endpoints(),
            JsValue::from(1),
            None,
            JsValue::UNDEFINED,
            None,
            None,
        )
        .await
        .unwrap();
    let recipient_id: String = prop(&receive, "recipientId").as_string().unwrap();
    dest.configure(&a);
    let v = version(a.backup_to_store(None).await.unwrap());
    assert!(v >= 1);

    dest.configure(&b);
    let found = || {
        let filter = serde_wasm_bindgen::to_value(&AssetFilter::AnyOrNone).unwrap();
        let scope = serde_wasm_bindgen::to_value(&TransferScope::All).unwrap();
        let transfers = b.list_transfers(filter, scope).unwrap();
        js_sys::Function::new_with_args("t, r", "return t.some(x => x.recipientId === r);")
            .call2(&JsValue::NULL, &transfers, &recipient_id.as_str().into())
            .unwrap()
    };
    // a signal during the read stops the restore before it applies the backup
    let e = b.restore_from_store(signal_at(store, "read", HOLD)).await;
    assert_eq!(e.err().map(err).as_deref(), Some("Aborted"));
    assert_eq!(found(), JsValue::FALSE);
    b.restore_from_store(None).await.unwrap();
    assert_eq!(found(), JsValue::TRUE);
    let info = b.backup_store_info(None).await.unwrap();
    assert_eq!(prop(&info, "backupExists"), JsValue::TRUE);
    assert_eq!(version(prop(&info, "serverVersion")), v);
    assert!(prop(&info, "lastBackupError").is_null());

    let key = backup_key(&keys.master_fingerprint);
    let calls = run_on(
        store,
        &format!("return s.calls.every(c => c[1] === 'backup' && c[2] === '{key}');"),
    );
    assert_eq!(calls, JsValue::TRUE);
    let blob = dest.stored(&keys.master_fingerprint).await.unwrap().value;
    for needle in [
        keys.master_fingerprint.as_str(),
        &recipient_id,
        &keys.account_xpub_colored,
        &keys.account_xpub_vanilla,
    ] {
        let needle = needle.as_bytes();
        assert!(!blob.windows(needle.len()).any(|w| w == needle));
    }
}

#[wasm_bindgen_test]
async fn backup_store_conflict_overwrites_nothing() {
    for dest in Dest::both() {
        let (a, b, keys) = wallet_pair().await;
        dest.configure(&a);
        dest.configure(&b);
        let v1 = version(a.backup_to_store(None).await.unwrap());
        let s1 = dest.stored(&keys.master_fingerprint).await;
        let e = err(b.backup_to_store(None).await.unwrap_err());
        assert!(e.starts_with("Backup store version conflict"), "{e}");
        assert_eq!(dest.stored(&keys.master_fingerprint).await, s1);
        let info = b.backup_store_info(None).await.unwrap();
        let last = prop(&info, "lastBackupError");
        assert_eq!(code(&last), "BackupStoreVersionConflict");
        assert_eq!(err(last), e);
        assert!(ts_decl("RgbLibErrorVariant").contains("\"BackupStoreVersionConflict\""));
        assert!(ts_decl("BackupStoreInfo").contains("lastBackupError: RgbLibError | null;"));

        b.restore_from_store(None).await.unwrap();
        let v2 = version(b.backup_to_store(None).await.unwrap());
        assert!(v2 > v1);
        let s2 = dest.stored(&keys.master_fingerprint).await;
        let e = err(a.backup_to_store(None).await.unwrap_err());
        assert!(e.starts_with("Backup store version conflict"), "{e}");
        assert_eq!(dest.stored(&keys.master_fingerprint).await, s2);
    }
}

#[wasm_bindgen_test]
async fn backup_store_recreates_lost_backup() {
    for dest in Dest::both() {
        let (a, b, keys) = wallet_pair().await;
        dest.configure(&a);
        a.backup_to_store(None).await.unwrap();
        match &dest.memory {
            Some(store) => {
                run_on(store, "s.data.clear();");
            }
            None => dest
                .raw()
                .remove("backup", &backup_key(&keys.master_fingerprint), None)
                .await
                .unwrap(),
        }
        let v = version(a.backup_to_store(None).await.unwrap());
        assert!(v >= 1);
        dest.configure(&b);
        b.restore_from_store(None).await.unwrap();
        assert!(version(a.backup_to_store(None).await.unwrap()) > v);
    }
}

#[wasm_bindgen_test]
async fn backup_store_version_survives_reload() {
    let dest = Dest::new(true);
    let (wd, keys) = wallet_json(vec![AssetSchema::Nia]);
    let mut data: WalletData = serde_json::from_str(&wd).unwrap();
    data.data_dir = format!("/tmp/rgb_kv_reload-{}", js_sys::Date::now());
    let wd = serde_json::to_string(&data).unwrap();
    let wallet = WasmWallet::create(js(&wd), js(&keys)).await.unwrap();
    dest.configure(&wallet);
    let v1 = version(wallet.ensure_initial_backup(None).await.unwrap());
    assert!(wallet.ensure_initial_backup(None).await.unwrap().is_null());
    let store = dest.memory.clone().unwrap();
    wallet.flush().await.unwrap();
    drop(wallet);

    let wallet = WasmWallet::create(js(&wd), js(&keys)).await.unwrap();
    dest.configure(&wallet);
    assert!(version(wallet.backup_to_store(None).await.unwrap()) > v1);
    wallet
        .configure_backup_store(store.unchecked_into(), "other", &dest.key.secret_bytes())
        .unwrap();
    let e = err(wallet.backup_to_store(None).await.unwrap_err());
    assert!(e.starts_with("Backup store version conflict"), "{e}");
}

#[wasm_bindgen_test]
async fn backup_store_refuses_incomplete_store() {
    let wallet = wallet().await;
    let key = [0x11; 32];
    assert!(
        wallet
            .configure_backup_store(JsValue::NULL.unchecked_into(), "x", &key)
            .is_err()
    );
    let store = js_sys::eval("({read() {}, write() {}, remove() {}})").unwrap();
    let e = err(wallet
        .configure_backup_store(store.unchecked_into(), "x", &key)
        .unwrap_err());
    assert!(e.contains("backup store has no list method"), "{e}");
    let store = memory_store().unchecked_into();
    let e = wallet
        .configure_backup_store(store, "x", &[0x11; 31])
        .unwrap_err();
    assert_eq!(code(&e), "InvalidArgument");
    let e = wallet
        .configure_vss_backup(VSS_SERVER_URL, "x", &key, &[0x22; 31])
        .unwrap_err();
    assert_eq!(code(&e), "InvalidArgument");
}

#[wasm_bindgen_test]
async fn backup_store_read_is_untrusted() {
    for bad in [
        "5",
        "({value: 'x', version: 1})",
        "({value: new Uint8Array(100), version: 0})",
        "({value: new Uint8Array(100), version: 1.5})",
        "({value: new Uint8Array(100), version: 2 ** 53})",
        "({value: new Uint8Array(100), version: 0n})",
        "({value: new Uint8Array(100), version: '1'})",
        "({value: new Uint8Array(100), version: 9007199254740992n})",
        "({value: new Uint8Array(100), version: 2n ** 63n})",
    ] {
        let store = js_sys::eval(&format!(
            "({{read() {{ return {bad}; }}, write() {{}}, remove() {{}}, list() {{}}}})"
        ))
        .unwrap();
        let store = JsKvStore::new(store).unwrap();
        assert!(store.read("backup", "wallet").await.is_err(), "{bad}");
    }
    // 2 ** 53 - 1 is the largest version. The store refuses a write at it and a result above it.
    const MAX: i64 = 9007199254740991;
    let store = js_sys::eval(
        "({seen: [], read() { return {value: new Uint8Array(1), version: 9007199254740991n}; }, \
         write(n, k, v, e) { this.seen.push(e); return 9007199254740992n; }, \
         remove(n, k, v) { this.seen.push(v); }, list() {}})",
    )
    .unwrap();
    let kv = JsKvStore::new(store.clone()).unwrap();
    assert_eq!(kv.read("backup", "w").await.unwrap().unwrap().version, MAX);
    for expected in [MAX, 1] {
        assert_eq!(
            kv.write("backup", "w", vec![1], Some(expected)).await,
            Err(rgb_lib_wasm::Error::BackupStoreError {
                details: "backup store version overflow".to_string()
            })
        );
    }
    kv.remove("backup", "w", Some(MAX)).await.unwrap();
    assert_eq!(
        run_on(&store, "return s.seen.map(v => typeof v + ':' + v).join();"),
        "bigint:1,bigint:9007199254740991"
    );
    for list in [
        "'a'",
        "[1]",
        "Array.from({length: 10001}, (_, i) => 'k' + i)",
    ] {
        let store = js_sys::eval(&format!(
            "({{read() {{}}, write() {{}}, remove() {{}}, list() {{ return {list}; }}}})"
        ))
        .unwrap();
        let store = JsKvStore::new(store).unwrap();
        assert!(store.list("backup").await.is_err(), "{list}");
    }
}

#[wasm_bindgen_test]
async fn backup_store_calls_are_serialized() {
    let dest = Dest::new(true);
    let store = dest.memory.clone().unwrap();
    run_on(&store, "s.delayMs = 50;");
    let wallet = std::rc::Rc::new(wallet().await);
    dest.configure(&wallet);
    let w1 = wallet.clone();
    let backup =
        wasm_bindgen_futures::future_to_promise(async move { w1.backup_to_store(None).await });
    let w2 = wallet.clone();
    let info =
        wasm_bindgen_futures::future_to_promise(async move { w2.backup_store_info(None).await });
    let all = js_sys::Promise::all(&js_sys::Array::of2(&backup, &info));
    wasm_bindgen_futures::JsFuture::from(all).await.unwrap();
    assert_eq!(prop(&store, "maxActive"), JsValue::from(1));
}

#[wasm_bindgen_test]
async fn signal_stops_a_backup_store_read_not_an_upload() {
    let dest = Dest::new(true);
    let store = dest.memory.clone().unwrap();
    let wallet = wallet().await;
    dest.configure(&wallet);
    let e = wallet
        .backup_store_info(signal_at(&store, "read", HOLD))
        .await
        .err();
    assert_eq!(e.map(err).as_deref(), Some("Aborted"));
    // an upload that started keeps its result
    let v = wallet
        .backup_to_store(signal_at(&store, "write", ""))
        .await
        .unwrap();
    assert_eq!(version(v), 1);
    assert_eq!(version(wallet.backup_to_store(None).await.unwrap()), 2);
    let conflict = "throw Object.assign(new Error('version conflict'), { code: 'CONFLICT' });";
    let e = err(wallet
        .backup_to_store(signal_at(&store, "write", conflict))
        .await
        .unwrap_err());
    assert!(e.starts_with("Backup store version conflict"), "{e}");
    // the conflict leaves an attempt: the next upload reads the store before it writes
    let writes = || {
        run_on(
            &store,
            "return s.calls.filter(c => c[0] === 'write').length;",
        )
    };
    let before = writes();
    let e = wallet
        .backup_to_store(signal_at(&store, "read", HOLD))
        .await
        .unwrap_err();
    assert_eq!(err(e), "Aborted");
    assert_eq!(writes(), before);
    let info = wallet.backup_store_info(None).await.unwrap();
    assert_eq!(version(prop(&info, "serverVersion")), 2);
}

#[wasm_bindgen_test]
async fn integer_arguments_out_of_range_are_refused() {
    let w = JsValue::from(wallet().await);
    // 4294967297 is 2**32 + 1
    let rows = [
        ("issueAssetNia", r#"["T","N",256,[1]]"#, "precision"),
        ("issueAssetCfa", r#"["N",null,256,[1],null]"#, "precision"),
        (
            "issueAssetUda",
            r#"["T","N",null,256,null,[]]"#,
            "precision",
        ),
        (
            "issueAssetIfa",
            r#"["T","N",256,[1],[],null,false,null,false]"#,
            "precision",
        ),
        (
            "issueAssetBfa",
            r#"["T","N",256,0,1,"0x5fbdb2315678afecb367f032d93f642f64180aa3",null,false,null,false]"#,
            "precision",
        ),
        (
            "issueAssetBfa",
            r#"["T","N",0,256,1,"0x5fbdb2315678afecb367f032d93f642f64180aa3",null,false,null,false]"#,
            "mintRights",
        ),
        (
            "inspectFascia",
            r#"["x",[],null,1,4294967297]"#,
            "maxBundles",
        ),
        (
            "blindReceive",
            r#"[null,null,"Any","Whatever",4000000000,[],256]"#,
            "minConfirmations",
        ),
        (
            "blindReceive",
            r#"[null,null,"Any","Whatever",4000000000,[],1,null,4294967297]"#,
            "quota",
        ),
        (
            "witnessReceive",
            r#"[null,null,"Any","Whatever",4000000000,[],256]"#,
            "minConfirmations",
        ),
        (
            "witnessReceive",
            r#"[null,null,"Any","Whatever",4000000000,[],1,null,4294967297]"#,
            "quota",
        ),
        ("deleteTransfers", "[4294967297,false]", "batchTransferIdx"),
        (
            "createUtxos",
            r#"[{"id":1},false,false,256,null,1,true]"#,
            "num",
        ),
        (
            "createUtxos",
            r#"[{"id":1},false,false,null,4294967297,1,true]"#,
            "size",
        ),
        (
            "createUtxosBegin",
            r#"[{"id":1},false,false,256,null,1,true,false]"#,
            "num",
        ),
        (
            "createUtxosBegin",
            r#"[{"id":1},false,false,null,4294967297,1,true,false]"#,
            "size",
        ),
        (
            "send",
            r#"[{"id":1},{},false,1,256,4000000000,null]"#,
            "minConfirmations",
        ),
        (
            "sendBegin",
            r#"[{"id":1},{},false,1,256,4000000000,null,null,false]"#,
            "minConfirmations",
        ),
        (
            "sendBegin",
            r#"[{"id":1},{},false,1,1,4000000000,null,4294967297,false]"#,
            "lockTime",
        ),
        (
            "failTransfers",
            r#"[{"id":1},4294967297,false,true]"#,
            "batchTransferIdx",
        ),
        ("getFeeEstimation", r#"[{"id":1},65536]"#, "blocks"),
        ("inflate", r#"[{"id":1},"a",[1],1,256]"#, "minConfirmations"),
        (
            "inflateBegin",
            r#"[{"id":1},"a",[1],1,256,false]"#,
            "minConfirmations",
        ),
        ("burn", r#"[{"id":1},"a",1,null,1,256]"#, "minConfirmations"),
        (
            "burnBegin",
            r#"[{"id":1},"a",1,null,1,256,false]"#,
            "minConfirmations",
        ),
        (
            "link",
            r#"[{"id":1},"a","c",1,256,false]"#,
            "minConfirmations",
        ),
        (
            "linkBegin",
            r#"[{"id":1},"a","c",1,256,false,false]"#,
            "minConfirmations",
        ),
        (
            "mintBegin",
            r#"[{"id":1},"a",{},1,1,256,"rpc://127.0.0.1:3000/json-rpc"]"#,
            "minConfirmations",
        ),
        ("getConsignment", "[4294967297]", "transferIdx"),
    ];
    // `document.all == null` is true. It must not select every batch.
    let all = js_sys::eval("document.all").unwrap();
    let rows = rows
        .map(|(name, args, what)| (name, js_sys::Array::from(&js(args)).to_vec(), what))
        .into_iter()
        .chain([
            (
                "deleteTransfers",
                vec![all.clone(), false.into()],
                "batchTransferIdx",
            ),
            (
                "failTransfers",
                vec![js(r#"{"id":1}"#), all, false.into(), true.into()],
                "batchTransferIdx",
            ),
        ]);
    let mut failures: Vec<String> = vec![];
    for (name, args, what) in rows {
        let res = match method(&w, name, &args) {
            Ok(v) => wasm_bindgen_futures::JsFuture::from(js_sys::Promise::resolve(&v)).await,
            Err(e) => Err(e),
        };
        match res {
            Ok(_) => failures.push(format!("{name} {what}: returned Ok")),
            Err(e) => {
                let c = prop(&e, "code").as_string().unwrap_or_default();
                let d = prop(&e, "details")
                    .as_string()
                    .unwrap_or_else(|| format!("{e:?}"));
                if c != "InvalidArgument" || !d.starts_with(&format!("Invalid {what}:")) {
                    failures.push(format!("{name} {what}: code {c:?}, details {d:?}"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
    // `null` selects every batch. A valid index selects only one batch.
    let all = method(&w, "deleteTransfers", &[JsValue::NULL, false.into()]);
    assert_eq!(all.unwrap(), JsValue::FALSE);
    let e = method(&w, "deleteTransfers", &[7.into(), false.into()]).unwrap_err();
    assert_eq!(prop(&e, "code"), "BatchTransferNotFound");
    assert_eq!(prop(&e, "idx"), JsValue::from(7));
}

// A single-use blind or witness receive.
async fn receive(
    wallet: &WasmWallet,
    online: JsValue,
    exp: JsValue,
    endpoints: JsValue,
    blind: bool,
) -> Result<JsValue, JsValue> {
    let one = JsValue::from(1);
    let u = JsValue::UNDEFINED;
    if blind {
        let rcv = wallet.blind_receive(
            online,
            None,
            any(),
            whatever(),
            exp,
            endpoints,
            one,
            None,
            u,
            None,
        );
        rcv.await
    } else {
        let rcv = wallet.witness_receive(
            online,
            None,
            any(),
            whatever(),
            exp,
            endpoints,
            one,
            None,
            u,
            None,
            None,
        );
        rcv.await
    }
}

#[wasm_bindgen_test]
async fn out_of_band_receive() {
    let (wallet, online) = funded_wallet(vec![AssetSchema::Nia]).await;
    let exp = JsValue::from_f64((now_secs() + 100_000) as f64);
    let none = || serde_wasm_bindgen::to_value(&Vec::<String>::new()).unwrap();
    let mut witness_address = None;
    for blind in [true, false] {
        for online in [JsValue::NULL, online.clone()] {
            let data = receive(&wallet, online, exp.clone(), none(), blind)
                .await
                .unwrap();
            let data: ReceiveData = serde_wasm_bindgen::from_value(data).unwrap();
            let invoice_data = WasmInvoice::new(&data.invoice)
                .unwrap()
                .invoice_data()
                .unwrap();
            let endpoints = js_sys::Reflect::get(&invoice_data, &"transportEndpoints".into());
            assert_eq!(js_sys::Array::from(&endpoints.unwrap()).length(), 0);
            if !blind {
                witness_address = data.address.clone();
            }
        }
        let e = receive(&wallet, JsValue::NULL, exp.clone(), endpoints(), blind).await;
        assert_eq!(code(&e.unwrap_err()), "OnlineNeeded");
        let past = JsValue::from_f64((now_secs() - 1) as f64);
        let e = receive(&wallet, JsValue::NULL, past, none(), blind).await;
        assert_eq!(code(&e.unwrap_err()), "InvalidExpiration");
    }
    let all = || serde_wasm_bindgen::to_value(&AssetFilter::AnyOrNone).unwrap();
    let scope = serde_wasm_bindgen::to_value(&TransferScope::All).unwrap();
    let transfers = js_sys::Array::from(&wallet.list_transfers(all(), scope).unwrap());
    assert_eq!(transfers.length(), 4);
    for t in transfers.iter() {
        let endpoints = js_sys::Reflect::get(&t, &"transportEndpoints".into()).unwrap();
        assert_eq!(js_sys::Array::from(&endpoints).length(), 0);
    }
    // the wallet refuses the address before it contacts a proxy
    let e = wallet
        .witness_receive(
            online,
            None,
            any(),
            whatever(),
            exp,
            endpoints(),
            JsValue::from(1),
            None,
            JsValue::UNDEFINED,
            witness_address,
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(
        err(e),
        "Cannot reuse address: an earlier witness receive on it used the out-of-band exchange"
    );
}

// An out-of-band transfer through JS: the sender hands over the consignment and records the ACKs.
#[wasm_bindgen_test]
async fn out_of_band_transfer_through_js() {
    let (sender, sender_online) = funded_wallet(vec![AssetSchema::Nia]).await;
    let amounts = serde_wasm_bindgen::to_value(&vec![1000u64]).unwrap();
    let asset = sender
        .issue_asset_nia("NIA", "Nia", JsValue::from(0), amounts)
        .unwrap();
    let asset_id = prop(&asset, "assetId");
    let (receiver, receiver_online) = funded_wallet(vec![AssetSchema::Nia]).await;
    let exp = JsValue::from_f64((now_secs() + 100_000) as f64);
    let none = || serde_wasm_bindgen::to_value(&Vec::<String>::new()).unwrap();
    let blind = receive(&receiver, JsValue::NULL, exp.clone(), none(), true);
    let blind = blind.await.unwrap();
    let witness = receive(&receiver, JsValue::NULL, exp, none(), false);
    let witness = witness.await.unwrap();
    let build = js_sys::Function::new_with_args(
        "assetId, blind, witness, a100, a200",
        "return { [assetId]: [ \
         { recipientId: blind.recipientId, assignment: a100, transportEndpoints: [], \
           encryption: 'Required' }, \
         { recipientId: witness.recipientId, assignment: a200, transportEndpoints: [], \
           witnessData: { amountSat: 1000, blinding: 7777 }, encryption: 'Required' } ] };",
    );
    let a100 = serde_wasm_bindgen::to_value(&Assignment::Fungible(100)).unwrap();
    let a200 = serde_wasm_bindgen::to_value(&Assignment::Fungible(200)).unwrap();
    let args = js_sys::Array::of5(&asset_id, &blind, &witness, &a100, &a200);
    let map = build.apply(&JsValue::NULL, &args).unwrap();
    let exp = JsValue::from_f64((now_secs() + 3600) as f64);
    let begin = sender.send_begin(
        sender_online.clone(),
        map,
        false,
        n(1),
        JsValue::from(1),
        exp,
        None,
        JsValue::UNDEFINED,
        false,
        None,
    );
    let psbt = prop(&begin.await.unwrap(), "psbt").as_string().unwrap();
    let signed = sender.sign_psbt(&psbt, None).unwrap();
    let sent = sender
        .send_end(sender_online.clone(), &signed)
        .await
        .unwrap();

    let all = serde_wasm_bindgen::to_value(&AssetFilter::AnyOrNone).unwrap();
    let scope = serde_wasm_bindgen::to_value(&TransferScope::All).unwrap();
    let transfers = js_sys::Array::from(&sender.list_transfers(all, scope).unwrap());
    let txid = prop(&sent, "txid").as_string();
    let outgoing: Vec<JsValue> = transfers
        .iter()
        .filter(|t| prop(t, "txid").as_string() == txid)
        .collect();
    assert_eq!(outgoing.len(), 2);
    for t in &outgoing {
        let endpoints = js_sys::Array::from(&prop(t, "transportEndpoints"));
        assert_eq!(endpoints.length(), 0);
        assert!(prop(t, "senderTransportEndpoint").is_null());
    }

    let bytes = sender.get_consignment(prop(&outgoing[0], "idx")).unwrap();
    let bytes = js_sys::Uint8Array::new(&bytes);
    // call the exported JS methods
    let sender = JsValue::from(sender);
    let receiver = JsValue::from(receiver);
    let call = async |w: &JsValue, name: &str, args: &[JsValue]| {
        let p = method(w, name, args).unwrap();
        wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(p)).await
    };
    let consignment = "provideOutOfBandConsignment";
    // The asset has no media, so the given bytes are not used.
    let media = js_sys::Array::of1(&js_sys::Uint8Array::from(&[9u8, 9, 9][..]));
    let media = JsValue::from(media);
    let args = [receiver_online.clone(), bytes.into(), media.clone()];
    let provided = call(&receiver, consignment, &args).await.unwrap();
    let provided: js_sys::Map = provided.dyn_into().unwrap();
    assert_eq!(provided.size(), 2);
    for data in [&blind, &witness] {
        let entry = provided.get(&prop(data, "batchTransferIdx"));
        let status = prop(&entry, "updatedStatus").as_string();
        assert_eq!(status.as_deref(), Some("WaitingBroadcast"));
        assert!(prop(&entry, "failure").is_null());
    }

    let ack = async |recipient_id: JsValue| {
        let args = [sender_online.clone(), recipient_id];
        call(&sender, "provideOutOfBandAck", &args).await
    };
    let rid = |data: &JsValue| prop(data, "recipientId");
    assert!(ack(rid(&blind)).await.unwrap().is_null());
    let res = ack(rid(&witness)).await.unwrap();
    for key in ["txid", "batchTransferIdx", "entropy"] {
        assert!(prop(&res, key).loose_eq(&prop(&sent, key)), "{key}");
    }

    let e = ack("unknown".into()).await.unwrap_err();
    assert_eq!(code(&e), "CannotProvideOutOfBandAck");
    let bad = js_sys::Uint8Array::from(&[1u8, 2, 3][..]);
    let args = [receiver_online, bad.into(), media];
    let e = call(&receiver, consignment, &args).await.unwrap_err();
    assert_eq!(code(&e), "InvalidConsignment");
}

/// Serialize as the bindings do.
fn as_js<T: serde::Serialize>(v: &T) -> JsValue {
    let serializer = serde_wasm_bindgen::Serializer::new()
        .serialize_large_number_types_as_bigints(true)
        .serialize_maps_as_objects(true)
        .serialize_missing_as_null(true);
    v.serialize(&serializer).unwrap()
}

#[wasm_bindgen_test]
fn uda_cfa_values_are_declared() {
    use rgb_lib_wasm::wallet::{
        EmbeddedMedia, Media, Outpoint, ProofOfReserves, Token, TokenLight,
    };
    use std::collections::HashMap;

    let media = |d: &str| Media {
        file_path: format!("media/{d}"),
        digest: d.to_string(),
        mime: "text/plain".to_string(),
    };
    let token = Token {
        index: 7,
        ticker: Some("TKN".to_string()),
        name: None,
        details: None,
        embedded_media: Some(EmbeddedMedia {
            mime: "image/png".to_string(),
            data: vec![1, 2, 3],
        }),
        media: Some(media("m0")),
        attachments: HashMap::from([(1, media("m1")), (4, media("m4"))]),
        reserves: Some(ProofOfReserves {
            utxo: Outpoint {
                txid: "11".repeat(32),
                vout: 0,
            },
            proof: vec![4, 5, 6],
        }),
    };
    let bytes = |v: JsValue| js_sys::Uint8Array::from(v).to_vec();

    let t = as_js(&token);
    assert_eq!(
        prop(&prop(&prop(&t, "attachments"), "1"), "digest"),
        JsValue::from("m1")
    );
    assert!(!prop(&prop(&t, "attachments"), "4").is_undefined());
    let data = prop(&prop(&t, "embeddedMedia"), "data");
    assert!(data.is_instance_of::<js_sys::Uint8Array>());
    assert_eq!(bytes(data), vec![1, 2, 3]);
    let proof = prop(&prop(&t, "reserves"), "proof");
    assert!(proof.is_instance_of::<js_sys::Uint8Array>());
    assert_eq!(bytes(proof), vec![4, 5, 6]);

    let light = TokenLight::from(token.clone());
    let l = as_js(&light);
    assert!(!prop(&prop(&l, "attachments"), "1").is_undefined());
    assert_eq!(prop(&l, "embeddedMedia"), JsValue::TRUE);
    assert_eq!(prop(&l, "reserves"), JsValue::TRUE);

    for (name, field) in [
        ("Token", "attachments: Record<string, Media>;"),
        (
            "TokenLight",
            "Omit<Token, \"embeddedMedia\" | \"reserves\">",
        ),
        ("TokenLight", "embeddedMedia: boolean;"),
        ("TokenLight", "reserves: boolean;"),
        ("AssetSchema", "\"Uda\""),
        ("AssetSchema", "\"Cfa\""),
        ("AssetCFA", "issuedSupply: bigint;"),
        ("EmbeddedMedia", "data: Uint8Array;"),
        ("ProofOfReserves", "proof: Uint8Array;"),
        ("AssetUDA", "token: TokenLight | null;"),
        ("AssetCFA", "Omit<AssetCommon, \"ticker\">"),
        ("AssetIFA", "ticker: string | null;"),
        ("AssetBFA", "ticker: string | null;"),
        ("Assets", "uda: AssetUDA[] | null;"),
        ("Assets", "cfa: AssetCFA[] | null;"),
        ("Metadata", "token: Token | null;"),
    ] {
        assert!(ts_decl(name).contains(field), "{name}: {field}");
    }
}

macro_rules! inspection_fixture {
    ($name:literal) => {
        include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/fixtures/inspection/",
            $name
        ))
    };
}

#[wasm_bindgen_test]
fn uda_cfa_inspection_js() {
    let uda = inspect_consignment(
        inspection_fixture!("issuance_uda.rgbc"),
        JsValue::from_str("All"),
    )
    .unwrap();
    assert_eq!(prop(&uda, "assetSchema"), JsValue::from_str("Uda"));
    assert_eq!(prop(&uda, "isTransfer"), JsValue::FALSE);
    let media: js_sys::Array = prop(&prop(&uda, "genesis"), "media").dyn_into().unwrap();
    let mimes: Vec<String> = media
        .iter()
        .map(|m| prop(&m, "mime").as_string().unwrap())
        .collect();
    assert_eq!(mimes, ["text/plain", "image/png", "text/plain"]);

    let transfer = inspect_consignment(
        inspection_fixture!("transfer_uda.rgbc"),
        JsValue::from_str("All"),
    )
    .unwrap();
    assert_eq!(prop(&transfer, "isTransfer"), JsValue::TRUE);
    let witnesses: js_sys::Array = prop(&transfer, "witnesses").dyn_into().unwrap();
    let operations: js_sys::Array = prop(&witnesses.get(0), "operations").dyn_into().unwrap();
    let transitions: js_sys::Array = prop(&operations.get(0), "transitions").dyn_into().unwrap();
    let outputs: js_sys::Array = prop(&transitions.get(0), "outputs").dyn_into().unwrap();
    assert!(
        outputs
            .iter()
            .any(|o| prop(&o, "assignment") == JsValue::from_str("NonFungible"))
    );

    let expected: serde_json::Value =
        serde_json::from_slice(inspection_fixture!("fascia_uda.json")).unwrap();
    let asset_id = expected["operations"][0]["asset_id"].as_str().unwrap();
    let fascia = inspect_fascia(
        std::str::from_utf8(inspection_fixture!("fascia_uda.psbt"))
            .unwrap()
            .trim(),
        inspection_fixture!("fascia_uda.fascia"),
        JsValue::NULL,
        n(u64::MAX),
        JsValue::from(u32::MAX),
        "Regtest",
        js(&serde_json::json!({ (asset_id): "Uda" }).to_string()),
    )
    .unwrap();
    let operations: js_sys::Array = prop(&fascia, "operations").dyn_into().unwrap();
    assert_eq!(
        prop(&operations.get(0), "checkedSchema"),
        JsValue::from_str("Uda")
    );
}

#[wasm_bindgen_test]
async fn uda_cfa_validation_js() {
    const URL: &str = "http://127.0.0.1:8094/regtest/api";
    let validate = |bytes: &'static [u8], txid: Option<String>| {
        let txid = txid.map_or("null".to_string(), |t| format!(r#""{t}""#));
        let options = js(&format!(
            r#"{{"bitcoinNetwork":"Regtest","offchainTxid":{txid}}}"#
        ));
        let map = JsValue::from(js_sys::Map::new());
        async move { validate_consignment(bytes, config(URL), map, JsValue::NULL, options, None).await }
    };
    let txid = |json: &[u8]| {
        let json: serde_json::Value = serde_json::from_slice(json).unwrap();
        Some(json["witnesses"][0]["txid"].as_str().unwrap().to_string())
    };
    for (transfer, json, issuance, schema) in [
        (
            &inspection_fixture!("transfer_uda.rgbc")[..],
            &inspection_fixture!("transfer_uda.all.json")[..],
            &inspection_fixture!("issuance_uda.rgbc")[..],
            "Uda",
        ),
        (
            &inspection_fixture!("transfer_cfa.rgbc")[..],
            &inspection_fixture!("transfer_cfa.all.json")[..],
            &inspection_fixture!("issuance_cfa.rgbc")[..],
            "Cfa",
        ),
    ] {
        let valid = validate(transfer, txid(json)).await.unwrap();
        assert_eq!(prop(&valid, "assetSchema"), JsValue::from_str(schema));
        assert_eq!(prop(&valid, "isTransfer"), JsValue::TRUE);
        let valid = validate(issuance, None).await.unwrap();
        assert_eq!(prop(&valid, "assetSchema"), JsValue::from_str(schema));
        assert_eq!(prop(&valid, "isTransfer"), JsValue::FALSE);
    }
    // the validated contract that rgb-lib saves at UDA issuance
    let e = validate(inspection_fixture!("uda_issue.vco"), None)
        .await
        .unwrap_err();
    assert_eq!(code(&e), "InvalidConsignment");
}

/// A VSS reply that does not decode, and a stored value over the blob limit, reach JS as
/// `BackupStoreError`.
#[wasm_bindgen_test]
async fn vss_errors_reach_js_with_their_codes() {
    let wallet = wallet().await;
    wallet
        .configure_vss_backup("https://fakevss.invalid/vss", "fake", &[2; 32], &[1; 32])
        .unwrap();
    let fp = prop(&wallet.get_keys().unwrap(), "masterFingerprint");
    // The status reads the version, so only the list call gets the 401.
    let saved = run_on(
        &fp,
        "const g = globalThis;
        const saved = [g.fetch, g.__rgbLibNoStoreUrls];
        delete g.__rgbLibNoStoreUrls;
        const varint = (n) => {
            const out = [];
            while (n > 127) { out.push((n % 128) | 128); n = Math.floor(n / 128); }
            out.push(n);
            return out;
        };
        g.fetch = function (input, init) {
            const url = input instanceof Request ? input.url : String(input);
            if (!url.startsWith('https://fakevss.invalid/')) {
                return saved[0].call(this, input, init);
            }
            if (url.endsWith('/listKeyVersions')) {
                return Promise.resolve(new Response(new Uint8Array([0xff]), { status: 401 }));
            }
            const key = new TextEncoder().encode(`backup/wallet/${s}/Regtest`);
            const len = 268435457;
            const head = [0x0a, ...varint(key.length), ...key, 0x10, 0x01, 0x1a, ...varint(len)];
            const kv = head.length + len;
            const pre = [0x12, ...varint(kv)];
            const body = new Uint8Array(pre.length + kv);
            body.set(pre);
            body.set(head, pre.length);
            return Promise.resolve(new Response(body, { status: 200 }));
        };
        return saved;",
    );
    let unauthorized = wallet.backup_store_info(None).await;
    let oversized = wallet.restore_from_store(None).await;
    run_on(
        &saved,
        "const g = globalThis;
        g.fetch = s[0];
        if (s[1] === undefined) delete g.__rgbLibNoStoreUrls; else g.__rgbLibNoStoreUrls = s[1];",
    );
    let e = unauthorized.unwrap_err();
    assert_eq!(code(&e), "BackupStoreError");
    assert!(err(e).contains("HTTP 401, decode error"));
    let e = oversized.unwrap_err();
    assert_eq!(code(&e), "BackupStoreError");
    assert!(err(e).contains("VSS returned an invalid object"));
}

/// A JS store that returns a value over the blob limit reaches JS as `BackupStoreError`.
#[wasm_bindgen_test]
async fn js_store_oversized_value_reaches_js_with_its_code() {
    let wallet = wallet().await;
    let store = js_sys::eval(
        "({ read: () => ({ value: new Uint8Array(268435457), version: 1 }), \
         write() {}, remove() {}, list: () => [] })",
    )
    .unwrap();
    wallet
        .configure_backup_store(store.unchecked_into(), "oversized", &[1; 32])
        .unwrap();
    let e = wallet.restore_from_store(None).await.unwrap_err();
    assert_eq!(code(&e), "BackupStoreError");
    assert!(err(e).contains("backup store returned an invalid read result"));
}

/// A backup over the blob limit reaches JS as `BackupStoreError`, and nothing is written.
#[wasm_bindgen_test]
async fn oversized_backup_reaches_js_with_its_code() {
    let (wallet, _online) = funded_wallet(vec![AssetSchema::Nia, AssetSchema::Uda]).await;
    // The payload holds each media byte as up to 4 JSON characters.
    let media = js_sys::Uint8Array::new_with_length(72 * 1024 * 1024);
    media.fill(0xff, 0, media.length());
    wallet
        .issue_asset_uda("UDA", "Unique", None, 0.into(), Some(media), vec![])
        .unwrap();
    let dest = Dest::new(true);
    dest.configure(&wallet);
    let e = wallet.backup_to_store(None).await.unwrap_err();
    assert_eq!(code(&e), "BackupStoreError");
    assert!(err(e).contains("backup is larger than 268435456 bytes"));
    let writes = run_on(
        dest.memory.as_ref().unwrap(),
        "return s.calls.filter(c => c[0] === 'write').length;",
    );
    assert_eq!(writes.as_f64(), Some(0.0));
}
