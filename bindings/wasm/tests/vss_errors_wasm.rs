use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_test::*;

wasm_bindgen_test_configure!(run_in_browser);

use rgb_lib_wasm::keys::{WitnessVersion, generate_keys};
use rgb_lib_wasm::wallet::{DatabaseType, SinglesigKeys, WalletData};
use rgb_lib_wasm::{AssetSchema, BitcoinNetwork};
use rgb_lib_wasm_bindings::WasmWallet;

const KEY: [u8; 32] = [1; 32];

async fn wallet() -> WasmWallet {
    wallet_with_schemas(vec![AssetSchema::Nia]).await
}

async fn wallet_with_schemas(supported_schemas: Vec<AssetSchema>) -> WasmWallet {
    let keys = generate_keys(BitcoinNetwork::Regtest, WitnessVersion::Taproot);
    let wd = WalletData {
        data_dir: format!("/tmp/rgb_vss_errors-{}", js_sys::Date::now()),
        bitcoin_network: BitcoinNetwork::Regtest,
        database_type: DatabaseType::Sqlite,
        max_allocations_per_utxo: 5,
        supported_schemas,
        allow_reckless_schemas: false,
        address_reuse_vanilla: false,
        address_reuse_colored_auto: false,
    };
    let js = |json: String| js_sys::JSON::parse(&json).unwrap();
    let wd = js(serde_json::to_string(&wd).unwrap());
    let keys = js(serde_json::to_string(&SinglesigKeys::from_keys(&keys, None)).unwrap());
    WasmWallet::create(wd, keys).await.unwrap()
}

fn run_js(body: &str) -> JsValue {
    js_sys::Function::new_no_args(body)
        .call0(&JsValue::NULL)
        .unwrap()
}

/// Return the `code` and the message of a thrown JS error.
fn thrown(e: JsValue) -> (String, String) {
    assert!(e.is_instance_of::<js_sys::Error>(), "not an Error: {e:?}");
    let code = js_sys::Reflect::get(&e, &"code".into())
        .unwrap()
        .as_string()
        .expect("code is a string");
    (code, e.unchecked_into::<js_sys::Error>().message().into())
}

/// A VSS reply that does not decode, and a stored value over the blob limit, reach JS as
/// `BackupStoreError`.
#[wasm_bindgen_test]
async fn vss_errors_reach_js_with_their_codes() {
    run_js(
        "const g = globalThis;
        g.__fakeVssSaved = [g.fetch, g.__rgbLibNoStoreUrls];
        delete g.__rgbLibNoStoreUrls;
        const varint = (n) => {
            const out = [];
            while (n > 127) { out.push((n % 128) | 128); n = Math.floor(n / 128); }
            out.push(n);
            return out;
        };
        const fetch = g.fetch;
        g.fetch = function (input, init) {
            const url = input instanceof Request ? input.url : String(input);
            if (!url.startsWith('http://fakevss.invalid/')) {
                return fetch.call(this, input, init);
            }
            if (g.__fakeVss.status === 401) {
                return Promise.resolve(new Response(new Uint8Array([0xff]), { status: 401 }));
            }
            const key = new TextEncoder().encode(g.__fakeVss.key);
            const len = 268435457;
            const head = [0x0a, ...varint(key.length), ...key, 0x10, 0x01, 0x1a, ...varint(len)];
            const kv = head.length + len;
            const pre = [0x12, ...varint(kv)];
            const body = new Uint8Array(pre.length + kv);
            body.set(pre);
            body.set(head, pre.length);
            return Promise.resolve(new Response(body, { status: 200 }));
        };",
    );
    let wallet = wallet().await;
    wallet
        .configure_vss_backup("http://fakevss.invalid/vss", "fake", &KEY)
        .unwrap();
    run_js("globalThis.__fakeVss = { status: 401 };");
    let unauthorized = wallet.backup_store_info(None).await;
    let fp = js_sys::Reflect::get(&wallet.get_keys().unwrap(), &"masterFingerprint".into())
        .unwrap()
        .as_string()
        .unwrap();
    js_sys::Function::new_with_args(
        "fp",
        "globalThis.__fakeVss = { status: 200, key: `backup/wallet/${fp}/Regtest` };",
    )
    .call1(&JsValue::NULL, &fp.into())
    .unwrap();
    let oversized = wallet.restore_from_store(None).await;
    run_js(
        "const g = globalThis;
        const [fetch, urls] = g.__fakeVssSaved;
        g.fetch = fetch;
        if (urls === undefined) delete g.__rgbLibNoStoreUrls; else g.__rgbLibNoStoreUrls = urls;
        delete g.__fakeVssSaved;
        delete g.__fakeVss;",
    );
    let (code, message) = thrown(unauthorized.unwrap_err());
    assert_eq!(code, "BackupStoreError");
    assert!(message.contains("HTTP 401, decode error"), "{message}");
    let (code, message) = thrown(oversized.unwrap_err());
    assert_eq!(code, "BackupStoreError");
    assert!(
        message.contains("VSS returned an invalid object"),
        "{message}"
    );
}

/// A JS store that returns a value over the blob limit reaches JS as `BackupStoreError`.
#[wasm_bindgen_test]
async fn js_store_oversized_value_reaches_js_with_its_code() {
    let wallet = wallet().await;
    let store = run_js(
        "return { read: () => ({ value: new Uint8Array(268435457), version: 1 }), \
         write() {}, remove() {}, list: () => [] };",
    );
    wallet
        .configure_backup_store(store.unchecked_into(), "oversized", &KEY)
        .unwrap();
    let (code, message) = thrown(wallet.restore_from_store(None).await.unwrap_err());
    assert_eq!(code, "BackupStoreError");
    assert!(
        message.contains("backup store returned an invalid read result"),
        "{message}"
    );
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

async fn full_sync(wallet: &WasmWallet, online: &JsValue) {
    for options in [
        r#"{"keychain":"Colored","strategy":"FullSync"}"#,
        r#"{"keychain":{"Vanilla":{"lookback":20}},"strategy":"FullSync"}"#,
    ] {
        let options = js_sys::JSON::parse(options).unwrap();
        wallet.sync(online.clone(), options, None).await.unwrap();
    }
}

/// A wallet with colorable UTXOs on the regtest stack.
async fn funded_wallet(supported_schemas: Vec<AssetSchema>) -> WasmWallet {
    let wallet = wallet_with_schemas(supported_schemas).await;
    let options = js_sys::JSON::parse(
        r#"{"indexerConfig":{"Esplora":{"url":"http://127.0.0.1:8094/regtest/api"}},
        "skipConsistencyCheck":true,"failedWitnessReceiveGraceSecs":604800,"proxyAuthKeys":{},
        "vanillaSyncLookback":20}"#,
    )
    .unwrap();
    js_sys::Reflect::set(&options, &"evmChains".into(), &js_sys::Map::new()).unwrap();
    let online = wallet.go_online(options, None).await.unwrap();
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
            JsValue::from(1),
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
    wallet
}

/// A backup over the blob limit reaches JS as `BackupStoreError`, and nothing is written.
#[wasm_bindgen_test]
async fn oversized_backup_reaches_js_with_its_code() {
    let wallet = funded_wallet(vec![AssetSchema::Nia, AssetSchema::Uda]).await;
    // The payload holds each media byte as up to 4 JSON characters.
    let media = js_sys::Uint8Array::new_with_length(72 * 1024 * 1024);
    media.fill(0xff, 0, media.length());
    wallet
        .issue_asset_uda("UDA", "Unique", None, 0.into(), Some(media), vec![])
        .unwrap();
    let store = run_js(
        "globalThis.__vssWrites = 0;
        return { read: () => null, write() { globalThis.__vssWrites++; return 1; }, \
        remove() {}, list: () => [] };",
    );
    wallet
        .configure_backup_store(store.unchecked_into(), "oversized", &KEY)
        .unwrap();
    let (code, message) = thrown(wallet.backup_to_store(None).await.unwrap_err());
    assert_eq!(code, "BackupStoreError");
    assert!(
        message.contains("backup is larger than 268435456 bytes"),
        "{message}"
    );
    assert_eq!(run_js("return globalThis.__vssWrites;").as_f64(), Some(0.0));
}
