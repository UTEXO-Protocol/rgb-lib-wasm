use rgb_lib_wasm::keys::{WitnessVersion, generate_keys};
use rgb_lib_wasm::wallet::{
    AssetFilter, DatabaseType, IndexerConfig, Online, OnlineOptions, Outpoint, ReceiveData,
    Recipient, SinglesigKeys, SyncKeychain, SyncOptions, SyncStrategy, Transfer, TransferScope,
    Utxo, Wallet, WalletData, WitnessData,
};
use rgb_lib_wasm::{
    AssetSchema, Assignment, BitcoinNetwork, Encryption, Error, ReceiveAmountPolicy, TransferStatus,
};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::HashMap;
use wasm_bindgen::JsValue;

pub const REGTEST_HELPER_URL: &str = "http://127.0.0.1:8080";
pub const ESPLORA_URL: &str = "http://127.0.0.1:8094/regtest/api";
pub const PROXY_URL: &str = "http://127.0.0.1:3000/json-rpc";
#[allow(dead_code)]
pub const PROXY_B_URL: &str = "http://127.0.0.1:3010/json-rpc";
#[allow(dead_code)]
pub const PROXY_AUTH_URL: &str = "http://127.0.0.1:3020/json-rpc";
#[allow(dead_code)]
pub const PROXY_AUTH_SEED: &str =
    "c01959890b0f215ff37637c58762a4eab0a2ec8be09c6a8436034c8f34b1c07e";
#[allow(dead_code)]
pub const VSS_SERVER_URL: &str = "http://127.0.0.1:8082/vss";
#[allow(dead_code)]
pub const EVM_RPC_URL: &str = "http://127.0.0.1:8545";

pub const INDEXER_SYNC_LOOKBACK: u32 = 20;

#[allow(dead_code)]
const DURATION_RCV_TRANSFER: u64 = 86400;
#[allow(dead_code)]
const DURATION_SEND_TRANSFER: u64 = 3600;

pub fn go_online_options(skip_consistency_check: bool) -> OnlineOptions {
    OnlineOptions {
        indexer_config: IndexerConfig::Esplora {
            url: ESPLORA_URL.to_string(),
        },
        skip_consistency_check,
        failed_witness_receive_grace_secs: 604_800,
        proxy_auth_keys: HashMap::new(),
        evm_chains: HashMap::new(),
        vanilla_sync_lookback: INDEXER_SYNC_LOOKBACK,
    }
}

/// Load what the wallet saved in IndexedDB as a second wallet, with no flush.
#[allow(dead_code)]
pub async fn saved_wallet(wallet: &Wallet) -> (Wallet, Online) {
    let mut saved = Wallet::new(wallet.get_wallet_data(), wallet.get_keys())
        .await
        .unwrap();
    let online = saved.go_online(go_online_options(true)).await.unwrap();
    (saved, online)
}

/// Restore a backup into `data_dir` and load it.
#[allow(dead_code)]
pub async fn restore_and_load(
    bytes: &[u8],
    password: &str,
    data_dir: &str,
    keys: &rgb_lib_wasm::wallet::SinglesigKeys,
) -> Wallet {
    rgb_lib_wasm::wallet::restore_backup(bytes, password, data_dir)
        .await
        .unwrap();
    Wallet::load(
        data_dir,
        &keys.master_fingerprint,
        keys.mnemonic.as_deref().map(|m| m.to_string()),
    )
    .await
    .unwrap()
}

#[allow(dead_code)]
pub fn default_rcv_expiration() -> u64 {
    (js_sys::Date::now() / 1000.0) as u64 + DURATION_RCV_TRANSFER
}

#[allow(dead_code)]
pub fn default_send_expiration() -> u64 {
    (js_sys::Date::now() / 1000.0) as u64 + DURATION_SEND_TRANSFER
}

#[derive(Serialize)]
struct MineRequest {
    blocks: u32,
}

#[derive(Deserialize)]
struct MineResponse {
    height: u64,
}

#[derive(Serialize)]
struct FundRequest {
    address: String,
    amount: String,
}

#[derive(Deserialize)]
struct FundResponse {
    txid: String,
    #[allow(dead_code)]
    height: u64,
}

#[derive(Deserialize)]
struct HeightResponse {
    height: u64,
}

/// Mine exactly n blocks.
pub async fn mine_raw(n: u32) -> u64 {
    let client = reqwest::Client::new();
    let resp: MineResponse = client
        .post(format!("{}/mine", REGTEST_HELPER_URL))
        .json(&MineRequest { blocks: n })
        .send()
        .await
        .expect("mine request failed")
        .json()
        .await
        .expect("mine response parse failed");
    resp.height
}

/// Mine n blocks, then mine more until esplora's mempool is empty, so every TX the wallet
/// broadcast is in a block.
pub async fn mine_blocks(n: u32) -> u64 {
    let mut h = mine_raw(n).await;
    let client = reqwest::Client::new();
    for _ in 0..20 {
        wait_for_esplora_sync().await;
        let request = client.get(format!("{}/mempool/txids", ESPLORA_URL));
        #[cfg(target_arch = "wasm32")]
        let request = request.fetch_cache_no_store();
        let txids: Vec<String> = request
            .send()
            .await
            .expect("mempool request failed")
            .json()
            .await
            .expect("mempool response parse failed");
        if txids.is_empty() {
            return h;
        }
        sleep_ms(1000).await;
        h = mine_raw(1).await;
    }
    panic!("esplora mempool did not drain");
}

/// Mine single blocks until the first one holds `txid`, so the TX has exactly 1 confirmation.
/// Esplora runs its own node, so a TX it has can reach the miner one block late.
#[allow(dead_code)]
pub async fn mine_until_confirmed(txid: &str) {
    for _ in 0..20 {
        mine_raw(1).await;
        wait_for_esplora_sync().await;
        if tx_confirmed(txid).await == Some(true) {
            return;
        }
        sleep_ms(500).await;
    }
    panic!("{txid} not mined");
}

/// Whether esplora has the TX `txid` in a block, or `None` when esplora does not know it.
#[allow(dead_code)]
pub async fn tx_confirmed(txid: &str) -> Option<bool> {
    let request = reqwest::Client::new().get(format!("{ESPLORA_URL}/tx/{txid}"));
    #[cfg(target_arch = "wasm32")]
    let request = request.fetch_cache_no_store();
    let resp = request.send().await.expect("tx status request failed");
    if !resp.status().is_success() {
        return None;
    }
    let tx: serde_json::Value = resp.json().await.expect("tx parse failed");
    Some(
        tx["status"]["confirmed"]
            .as_bool()
            .expect("tx has no confirmed status"),
    )
}

/// Whether esplora knows a TX that spends `outpoint`.
#[allow(dead_code)]
pub async fn outpoint_spent(outpoint: &Outpoint) -> bool {
    let request = reqwest::Client::new().get(format!(
        "{ESPLORA_URL}/tx/{}/outspend/{}",
        outpoint.txid, outpoint.vout
    ));
    #[cfg(target_arch = "wasm32")]
    let request = request.fetch_cache_no_store();
    let resp = request.send().await.expect("outspend request failed");
    let outspend: serde_json::Value = resp.json().await.expect("outspend parse failed");
    outspend["spent"]
        .as_bool()
        .expect("outspend has no spent field")
}

pub async fn fund_address(addr: &str, amount: &str) -> String {
    let client = reqwest::Client::new();
    let resp: FundResponse = client
        .post(format!("{}/fund", REGTEST_HELPER_URL))
        .json(&FundRequest {
            address: addr.to_string(),
            amount: amount.to_string(),
        })
        .send()
        .await
        .expect("fund request failed")
        .json()
        .await
        .expect("fund response parse failed");
    resp.txid
}

pub async fn get_block_height() -> u64 {
    let client = reqwest::Client::new();
    let resp: HeightResponse = client
        .get(format!("{}/height", REGTEST_HELPER_URL))
        .send()
        .await
        .expect("height request failed")
        .json()
        .await
        .expect("height response parse failed");
    resp.height
}

pub async fn wait_for_esplora_sync() {
    let target = get_block_height().await;
    let client = reqwest::Client::new();
    let synced = poll_until(60_000, || async {
        let request = client.get(format!("{}/blocks/tip/height", ESPLORA_URL));
        // Never use the browser HTTP cache.
        #[cfg(target_arch = "wasm32")]
        let request = request.fetch_cache_no_store();
        let Ok(resp) = request.send().await else {
            return false;
        };
        let Ok(text) = resp.text().await else {
            return false;
        };
        text.trim().parse::<u64>().is_ok_and(|h| h >= target)
    })
    .await;
    assert!(synced, "Esplora did not sync to height {target} within 60s");
}

pub async fn sleep_ms(ms: u32) {
    let promise = js_sys::Promise::new(&mut |resolve, _| {
        web_sys::window()
            .expect("no window")
            .set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms as i32)
            .expect("setTimeout failed");
    });
    wasm_bindgen_futures::JsFuture::from(promise).await.unwrap();
}

#[allow(dead_code)]
pub fn run_js(body: &str) -> JsValue {
    js_sys::Function::new_no_args(body)
        .call0(&JsValue::NULL)
        .unwrap()
}

async fn wallet_db() -> idb::Database {
    idb::Database::builder("rgb_lib_wallet")
        .version(1)
        .add_object_store(idb::ObjectStore::builder("snapshots"))
        .build()
        .await
        .unwrap()
}

/// Write `value` under `key` in the wallet store of IndexedDB.
#[allow(dead_code)]
pub async fn put_raw_value(key: &str, value: &str) {
    let db = wallet_db().await;
    let tx = db
        .transaction(&["snapshots"], idb::TransactionMode::ReadWrite)
        .unwrap();
    tx.object_store("snapshots")
        .unwrap()
        .put(&value.into(), Some(&key.into()))
        .unwrap()
        .await
        .unwrap();
    tx.await.unwrap();
}

/// Read the raw value under `key` in the wallet store of IndexedDB.
#[allow(dead_code)]
pub async fn raw_value(key: &str) -> Option<String> {
    let db = wallet_db().await;
    let tx = db
        .transaction(&["snapshots"], idb::TransactionMode::ReadOnly)
        .unwrap();
    tx.object_store("snapshots")
        .unwrap()
        .get(JsValue::from_str(key))
        .unwrap()
        .await
        .unwrap()
        .and_then(|value| value.as_string())
}

/// Return `None` when `fut` is not ready within `ms`.
#[allow(dead_code)]
pub async fn within<F: std::future::Future>(ms: u32, fut: F) -> Option<F::Output> {
    let mut timer = std::pin::pin!(sleep_ms(ms));
    let mut fut = std::pin::pin!(fut);
    std::future::poll_fn(|cx| {
        if let std::task::Poll::Ready(out) = fut.as_mut().poll(cx) {
            return std::task::Poll::Ready(Some(out));
        }
        timer.as_mut().poll(cx).map(|()| None)
    })
    .await
}

/// Poll `done` every 100 ms until it gives true. Return false when `ms` pass first.
#[allow(dead_code)]
pub async fn poll_until<F, Fut>(ms: u32, mut done: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    within(ms, async {
        while !done().await {
            sleep_ms(100).await;
        }
    })
    .await
    .is_some()
}

thread_local! {
    // public key, expiration and encryption of the invoices created by the receive helpers
    static RECEIVES: RefCell<HashMap<String, (String, u64, Encryption)>> =
        RefCell::new(HashMap::new());
}

pub fn register_receive(data: &ReceiveData, encryption: Encryption) {
    RECEIVES.with(|r| {
        r.borrow_mut().insert(
            data.recipient_id.clone(),
            (
                data.public_key.clone(),
                data.expiration_timestamp,
                encryption,
            ),
        )
    });
}

#[allow(dead_code)]
pub async fn witness_rcv_enc(
    wallet: &mut Wallet,
    online: &Online,
    asset_id: Option<String>,
    assignment: Assignment,
    expiration: u64,
    endpoints: Vec<String>,
    encryption: Option<Encryption>,
) -> Result<ReceiveData, Error> {
    let data = wallet
        .witness_receive(
            Some(online.clone()),
            asset_id,
            assignment,
            ReceiveAmountPolicy::Whatever,
            expiration,
            endpoints,
            1,
            encryption,
            None,
            None,
        )
        .await?;
    register_receive(&data, encryption.unwrap_or(Encryption::Required));
    Ok(data)
}

#[allow(dead_code)]
pub async fn witness_rcv(
    wallet: &mut Wallet,
    online: &Online,
    asset_id: Option<String>,
    assignment: Assignment,
    expiration: u64,
    endpoints: Vec<String>,
) -> Result<ReceiveData, Error> {
    witness_rcv_enc(
        wallet, online, asset_id, assignment, expiration, endpoints, None,
    )
    .await
}

#[allow(dead_code)]
pub async fn blind_rcv_enc(
    wallet: &mut Wallet,
    online: &Online,
    asset_id: Option<String>,
    assignment: Assignment,
    expiration: u64,
    endpoints: Vec<String>,
    encryption: Option<Encryption>,
) -> Result<ReceiveData, Error> {
    let data = wallet
        .blind_receive(
            Some(online.clone()),
            asset_id,
            assignment,
            ReceiveAmountPolicy::Whatever,
            expiration,
            endpoints,
            1,
            encryption,
            None,
        )
        .await?;
    register_receive(&data, encryption.unwrap_or(Encryption::Required));
    Ok(data)
}

#[allow(dead_code)]
pub async fn blind_rcv(
    wallet: &mut Wallet,
    online: &Online,
    asset_id: Option<String>,
    assignment: Assignment,
    expiration: u64,
    endpoints: Vec<String>,
) -> Result<ReceiveData, Error> {
    blind_rcv_enc(
        wallet, online, asset_id, assignment, expiration, endpoints, None,
    )
    .await
}

/// A receive of `assignment` with `policy` through `PROXY_URL`, blind or witness.
#[allow(dead_code)]
pub async fn rcv_with_policy(
    wallet: &mut Wallet,
    online: &Online,
    witness: bool,
    assignment: Assignment,
    policy: ReceiveAmountPolicy,
) -> Result<ReceiveData, Error> {
    let (online, exp, endpoints) = (
        Some(*online),
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    );
    let data = if witness {
        let rcv = wallet.witness_receive(
            online, None, assignment, policy, exp, endpoints, 1, None, None, None,
        );
        rcv.await?
    } else {
        let rcv = wallet.blind_receive(
            online, None, assignment, policy, exp, endpoints, 1, None, None,
        );
        rcv.await?
    };
    register_receive(&data, Encryption::Required);
    Ok(data)
}

/// Install the interposer on `fetch`, which records the proxy calls.
#[allow(dead_code)]
pub fn spy_rpc() {
    js_sys::Function::new_no_args(
        "if (!globalThis.__rgbFetch) {
            globalThis.__rgbFetch = globalThis.fetch;
            globalThis.__rgbHooks = [];
            globalThis.__rgbCalls = [];
            globalThis.fetch = async function (input, init) {
                const self = this;
                const orig = () => globalThis.__rgbFetch.call(self, input, init);
                const url = input instanceof Request ? input.url : String(input);
                const req = input instanceof Request ? input.clone() : null;
                let method = null;
                let params = null;
                try {
                    const body = init && init.body;
                    const parse = (fd) => {
                        method = String(fd.get('method') || '');
                        params = JSON.parse(String(fd.get('params') || 'null'));
                    };
                    if (body instanceof FormData) {
                        parse(body);
                    } else if (typeof body === 'string') {
                        const j = JSON.parse(body);
                        method = j.method;
                        params = j.params;
                    } else if (req && req.method === 'POST') {
                        const ct = req.headers.get('content-type') || '';
                        if (ct.includes('multipart')) {
                            parse(await req.formData());
                        } else {
                            const j = await req.json();
                            method = j.method;
                            params = j.params;
                        }
                    }
                } catch (e) {
                    method = null;
                }
                if (method == null) {
                    const reason = globalThis.__rgbBroadcastRejection;
                    if (!reason || !url.endsWith('/tx')) return orig();
                    const resp = new Response(reason, { status: 400 });
                    Object.defineProperty(resp, 'url', { value: url });
                    return resp;
                }
                globalThis.__rgbCalls.push({ url, method, params });
                const hook = globalThis.__rgbHooks.find(
                    (h) => url.includes(h.url) && h.method === method,
                );
                if (!hook) return orig();
                if (hook.before) {
                    hook.fn(params, null);
                    return orig();
                }
                const res = await orig();
                const json = await res.clone().json();
                const out = await hook.fn(params, json);
                const resp = new Response(JSON.stringify(out), {
                    status: res.status,
                    headers: { 'content-type': 'application/json' },
                });
                // reqwest parses the response URL.
                Object.defineProperty(resp, 'url', { value: res.url });
                return resp;
            };
        }",
    )
    .call0(&JsValue::NULL)
    .unwrap();
}

/// Record the fetch cache mode of each esplora request.
#[allow(dead_code)]
pub fn spy_esplora_cache() {
    js_sys::Function::new_with_args(
        "url",
        "if (!globalThis.__esploraFetch) {
            globalThis.__esploraFetch = globalThis.fetch;
            globalThis.__esploraModes = [];
            globalThis.fetch = function (input, init) {
                if (input instanceof Request && input.url.startsWith(url)) {
                    globalThis.__esploraModes.push(input.cache);
                }
                return globalThis.__esploraFetch.call(this, input, init);
            };
        }",
    )
    .call1(&JsValue::NULL, &ESPLORA_URL.into())
    .unwrap();
}

/// The fetch cache modes of the esplora requests seen.
#[allow(dead_code)]
pub fn esplora_cache_modes() -> Vec<String> {
    let modes = js_sys::Reflect::get(&js_sys::global(), &"__esploraModes".into()).unwrap();
    if modes.is_undefined() {
        return vec![];
    }
    js_sys::Array::from(&modes)
        .iter()
        .map(|m| m.as_string().unwrap_or_default())
        .collect()
}

// `before` hooks throw a network error before the call reaches the proxy, the others transform the
// parsed response of the proxy: `js` is the body of `(req, res) => res`, where `req` is the parsed
// params and `res` the parsed response, and it may throw a `TypeError` to simulate a network
// failure after the proxy handled the call.
fn rpc_hook_impl(url_part: &str, method: &str, js: &str, before: bool) {
    spy_rpc();
    let hook = js_sys::Object::new();
    js_sys::Reflect::set(&hook, &"url".into(), &url_part.into()).unwrap();
    js_sys::Reflect::set(&hook, &"method".into(), &method.into()).unwrap();
    js_sys::Reflect::set(&hook, &"before".into(), &before.into()).unwrap();
    js_sys::Reflect::set(
        &hook,
        &"fn".into(),
        &js_sys::Function::new_with_args("req, res", js),
    )
    .unwrap();
    let hooks = js_sys::Reflect::get(&js_sys::global(), &"__rgbHooks".into()).unwrap();
    let push: js_sys::Function = js_sys::Reflect::get(&hooks, &"push".into()).unwrap().into();
    push.call1(&hooks, &hook).unwrap();
}

/// Transform the responses of the `method` calls to the proxy at `url_part`.
#[allow(dead_code)]
pub fn rpc_hook(url_part: &str, method: &str, js: &str) {
    rpc_hook_impl(url_part, method, js, false);
}

/// Hold the answer of the next `method` call that the proxy at `url_part` accepts, until
/// [`release_rpc`]. The promise resolves with the params of that call.
#[allow(dead_code)]
pub fn hold_rpc(url_part: &str, method: &str) -> js_sys::Promise {
    let held = js_sys::Promise::new(&mut |resolve, _| {
        js_sys::Reflect::set(&js_sys::global(), &"__rgbHeld".into(), &resolve).unwrap();
    });
    rpc_hook(
        url_part,
        method,
        "if (res.result !== true) return res;
        const hooks = globalThis.__rgbHooks;
        hooks.splice(hooks.indexOf(this), 1);
        return new Promise((resolve) => {
            globalThis.__rgbRelease = () => resolve(res);
            globalThis.__rgbHeld(req);
        });",
    );
    held
}

/// Let the call that [`hold_rpc`] holds get its answer.
#[allow(dead_code)]
pub fn release_rpc() {
    js_sys::Function::new_no_args("globalThis.__rgbRelease();")
        .call0(&JsValue::NULL)
        .unwrap();
}

/// Make the `method` calls to the proxy at `url_part` fail with a network error before they reach
/// the proxy, until [`clear_rpc_hooks`].
#[allow(dead_code)]
pub fn rpc_fail(url_part: &str, method: &str) {
    rpc_hook_impl(
        url_part,
        method,
        "throw new TypeError('injected failure')",
        true,
    );
}

/// Make the indexer reject TX broadcasts with `reason`, until [`clear_rpc_hooks`].
#[allow(dead_code)]
pub fn reject_broadcasts(reason: &str) {
    spy_rpc();
    js_sys::Reflect::set(
        &js_sys::global(),
        &"__rgbBroadcastRejection".into(),
        &reason.into(),
    )
    .unwrap();
}

/// Remove the hooks and forget the calls seen so far.
#[allow(dead_code)]
pub fn clear_rpc_hooks() {
    js_sys::Reflect::set(
        &js_sys::global(),
        &"__rgbBroadcastRejection".into(),
        &JsValue::UNDEFINED,
    )
    .unwrap();
    if let Ok(hooks) = js_sys::Reflect::get(&js_sys::global(), &"__rgbHooks".into()) {
        if !hooks.is_undefined() {
            js_sys::Reflect::set(&hooks, &"length".into(), &0.into()).unwrap();
            let calls = js_sys::Reflect::get(&js_sys::global(), &"__rgbCalls".into()).unwrap();
            js_sys::Reflect::set(&calls, &"length".into(), &0.into()).unwrap();
        }
    }
}

fn rpc_calls(method: &str) -> Vec<JsValue> {
    let calls = js_sys::Reflect::get(&js_sys::global(), &"__rgbCalls".into()).unwrap();
    if calls.is_undefined() {
        return vec![];
    }
    js_sys::Array::from(&calls)
        .iter()
        .filter(|c| {
            js_sys::Reflect::get(c, &"method".into())
                .unwrap()
                .as_string()
                .as_deref()
                == Some(method)
        })
        .collect()
}

/// The params of the last `method` call seen.
#[allow(dead_code)]
pub fn rpc_capture(method: &str) -> JsValue {
    let call = rpc_calls(method).pop().expect("no such call seen");
    js_sys::Reflect::get(&call, &"params".into()).unwrap()
}

/// The number of `method` calls seen since the last [`clear_rpc_hooks`].
#[allow(dead_code)]
pub fn rpc_count(method: &str) -> u32 {
    rpc_calls(method).len() as u32
}

/// The number of proxy calls seen since the last [`clear_rpc_hooks`], 0 without the spy.
#[allow(dead_code)]
pub fn rpc_total() -> u32 {
    let calls = js_sys::Reflect::get(&js_sys::global(), &"__rgbCalls".into()).unwrap();
    if calls.is_undefined() {
        return 0;
    }
    js_sys::Array::from(&calls).length()
}

/// Call a JSON-RPC method of a proxy directly.
#[allow(dead_code)]
pub async fn rpc_post(url: &str, method: &str, params: serde_json::Value) -> serde_json::Value {
    reqwest::Client::new()
        .post(url)
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": null,
            "method": method,
            "params": params,
        }))
        .send()
        .await
        .expect("proxy request failed")
        .json()
        .await
        .expect("proxy response parse failed")
}

/// Sync all revealed scripts of both keychains.
#[allow(dead_code)]
pub async fn full_sync(wallet: &mut Wallet, online: &Online) {
    sync_keychains(wallet, online, SyncStrategy::FullSync).await;
}

/// Sync both keychains with `strategy`.
#[allow(dead_code)]
pub async fn sync_keychains(wallet: &mut Wallet, online: &Online, strategy: SyncStrategy) {
    for keychain in [
        SyncKeychain::Colored,
        SyncKeychain::Vanilla {
            lookback: INDEXER_SYNC_LOOKBACK,
        },
    ] {
        let options = SyncOptions { keychain, strategy };
        wallet.sync(online.clone(), options).await.unwrap();
    }
}

#[allow(dead_code)]
pub async fn fund_and_sync(wallet: &mut Wallet, online: &Online, amount: &str) {
    let addr = wallet.get_address().unwrap();
    fund_address(&addr, amount).await;
    wait_for_esplora_sync().await;
    full_sync(wallet, &online).await;
}

#[allow(dead_code)]
pub fn test_wallet_data(
    keys: &rgb_lib_wasm::keys::Keys,
    schemas: Vec<AssetSchema>,
    data_dir: &str,
) -> (WalletData, SinglesigKeys) {
    let wd = WalletData {
        data_dir: data_dir.to_string(),
        bitcoin_network: BitcoinNetwork::Regtest,
        database_type: DatabaseType::Sqlite,
        max_allocations_per_utxo: 5,
        supported_schemas: schemas,
        allow_reckless_schemas: false,
        address_reuse_vanilla: false,
        address_reuse_colored_auto: false,
    };
    (wd, SinglesigKeys::from_keys(keys, None))
}

#[allow(dead_code)]
pub fn config_data(name: &str, bitcoin_network: BitcoinNetwork) -> WalletData {
    WalletData {
        data_dir: format!("/tmp/config-{name}-{}", js_sys::Date::now()),
        bitcoin_network,
        database_type: DatabaseType::Sqlite,
        max_allocations_per_utxo: 5,
        supported_schemas: vec![AssetSchema::Nia],
        allow_reckless_schemas: false,
        address_reuse_vanilla: false,
        address_reuse_colored_auto: false,
    }
}

#[allow(dead_code)]
pub async fn flushed_empty_wallet(name: &str) -> (WalletData, SinglesigKeys) {
    let keys = generate_keys(BitcoinNetwork::Regtest, WitnessVersion::Taproot);
    let (wd, sk) = test_wallet_data(
        &keys,
        vec![AssetSchema::Nia],
        &format!("/tmp/{name}-{}", js_sys::Date::now()),
    );
    let wallet = Wallet::new(wd.clone(), sk.clone()).await.unwrap();
    wallet.flush().await.unwrap();
    (wd, sk)
}

#[allow(dead_code)]
pub async fn create_utxos(wallet: &mut Wallet, online: &Online, num: u8) {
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

#[allow(dead_code)]
pub fn transport_endpoint(url: &str) -> String {
    format!("rpc://{}", url.trim_start_matches("http://"))
}

#[allow(dead_code)]
pub fn recipient(id: &str, amount: u64, sat: Option<u64>, url: &str) -> Recipient {
    let (public_key, expiration, encryption) = RECEIVES
        .with(|r| r.borrow().get(id).cloned())
        .expect("the receive was not created with a receive helper");
    Recipient {
        recipient_id: id.to_string(),
        witness_data: sat.map(|amount_sat| WitnessData {
            amount_sat,
            blinding: None,
        }),
        assignment: Assignment::Fungible(amount),
        transport_endpoints: vec![transport_endpoint(url)],
        public_key: Some(public_key),
        encryption,
        expiration_timestamp: Some(expiration),
    }
}

#[allow(dead_code)]
pub fn transfer_of(wallet: &Wallet, recipient_id: &str) -> Transfer {
    wallet
        .list_transfers(AssetFilter::AnyOrNone, TransferScope::All)
        .unwrap()
        .into_iter()
        .find(|t| t.recipient_id.as_deref() == Some(recipient_id))
        .unwrap()
}

#[allow(dead_code)]
pub async fn refresh(wallet: &mut Wallet, online: &Online) {
    wallet
        .refresh(online.clone(), None, vec![], false)
        .await
        .unwrap();
}

#[allow(dead_code)]
pub async fn settle(wallet: &mut Wallet, online: &Online, recipient_ids: &[String]) {
    for _ in 0..5 {
        mine_blocks(1).await;
        wait_for_esplora_sync().await;
        full_sync(wallet, &online).await;
        refresh(wallet, online).await;
        if recipient_ids
            .iter()
            .all(|r| transfer_of(wallet, r).status == TransferStatus::Settled)
        {
            return;
        }
        sleep_ms(1000).await;
    }
    let statuses: Vec<_> = recipient_ids
        .iter()
        .map(|r| transfer_of(wallet, r).status)
        .collect();
    panic!("transfers did not settle: {statuses:?}");
}

/// Serve `body` as the reject list at `url`, from the page, and count the fetches of `url`.
#[allow(dead_code)]
pub fn serve_reject_list(url: &str, body: &str) {
    js_sys::Function::new_with_args(
        "url, body",
        "if (!globalThis.__rgbRejectLists) {
            globalThis.__rgbRejectLists = {};
            globalThis.__rgbRejectListFetches = {};
            const next = globalThis.fetch;
            globalThis.fetch = function (input, init) {
                const u = new URL(input instanceof Request ? input.url : String(input)).href;
                const list = globalThis.__rgbRejectLists[u];
                if (list === undefined) return next.call(this, input, init);
                globalThis.__rgbRejectListFetches[u] = (globalThis.__rgbRejectListFetches[u] || 0) + 1;
                return Promise.resolve(new Response(list, { status: 200 }));
            };
        }
        globalThis.__rgbRejectLists[new URL(url).href] = body;",
    )
    .call2(&JsValue::NULL, &url.into(), &body.into())
    .unwrap();
}

/// Make the page refuse every request for a transaction in `txids`. Reset the count of refused
/// requests. An empty list stops the refusal.
#[allow(dead_code)]
pub fn refuse_tx_lookups(txids: &[&str]) {
    let txids: js_sys::Array = txids.iter().map(|t| JsValue::from_str(t)).collect();
    js_sys::Function::new_with_args(
        "txids",
        "if (!globalThis.__rgbTxLookups) {
            globalThis.__rgbTxLookups = { txids: [], count: 0 };
            const next = globalThis.fetch;
            globalThis.fetch = function (input, init) {
                const u = input instanceof Request ? input.url : String(input);
                const state = globalThis.__rgbTxLookups;
                if (state.txids.some((t) => u.includes('/tx/' + t))) {
                    state.count += 1;
                    return Promise.reject(new TypeError('witness lookup refused'));
                }
                return next.call(this, input, init);
            };
        }
        globalThis.__rgbTxLookups.txids = txids;
        globalThis.__rgbTxLookups.count = 0;",
    )
    .call1(&JsValue::NULL, &txids)
    .unwrap();
}

/// The number of requests the page refused since the last call to `refuse_tx_lookups`.
#[allow(dead_code)]
pub fn refused_tx_lookups() -> u32 {
    js_sys::Function::new_no_args("return (globalThis.__rgbTxLookups || { count: 0 }).count;")
        .call0(&JsValue::NULL)
        .unwrap()
        .as_f64()
        .unwrap() as u32
}

/// The number of times the page served the reject list at `url`.
#[allow(dead_code)]
pub fn reject_list_fetches(url: &str) -> u32 {
    js_sys::Function::new_with_args(
        "url",
        "return (globalThis.__rgbRejectListFetches || {})[new URL(url).href] || 0;",
    )
    .call1(&JsValue::NULL, &url.into())
    .unwrap()
    .as_f64()
    .unwrap() as u32
}

/// A witness receive that reuses `address` when given. It registers nothing.
#[allow(dead_code)]
pub async fn witness_rcv_at(
    wallet: &mut Wallet,
    online: &Online,
    address: Option<String>,
) -> Result<ReceiveData, Error> {
    wallet
        .witness_receive(
            Some(online.clone()),
            None,
            Assignment::Any,
            ReceiveAmountPolicy::Whatever,
            default_rcv_expiration(),
            vec![transport_endpoint(PROXY_URL)],
            1,
            None,
            None,
            address,
        )
        .await
}

/// A witness recipient built from its own receive data.
#[allow(dead_code)]
pub fn recipient_for(data: &ReceiveData, amount: u64, sat: u64) -> Recipient {
    Recipient {
        recipient_id: data.recipient_id.clone(),
        witness_data: Some(WitnessData {
            amount_sat: sat,
            blinding: None,
        }),
        assignment: Assignment::Fungible(amount),
        transport_endpoints: vec![transport_endpoint(PROXY_URL)],
        public_key: Some(data.public_key.clone()),
        encryption: Encryption::Required,
        expiration_timestamp: Some(data.expiration_timestamp),
    }
}

/// The transfer of the batch `batch_transfer_idx`.
#[allow(dead_code)]
pub fn transfer_at(wallet: &Wallet, batch_transfer_idx: i32) -> Transfer {
    wallet
        .list_transfers(AssetFilter::AnyOrNone, TransferScope::All)
        .unwrap()
        .into_iter()
        .find(|t| t.batch_transfer_idx == batch_transfer_idx)
        .unwrap()
}

/// Hide the TX `txid` in esplora answers until the guard drops.
/// Script TX lists omit it and its lookups return 404.
#[allow(dead_code)]
#[must_use]
pub fn hide_tx(txid: &str) -> HiddenTx {
    js_sys::Function::new_with_args(
        "txid, esplora",
        "if (globalThis.__rgbHiddenTx === undefined) {
            const next = globalThis.fetch;
            globalThis.fetch = async function (input, init) {
                const url = input instanceof Request ? input.url : String(input);
                const hidden = globalThis.__rgbHiddenTx;
                if (!hidden || !url.startsWith(esplora)) return next.call(this, input, init);
                if (url.includes('/tx/' + hidden)) {
                    const r = new Response('Transaction not found', { status: 404 });
                    Object.defineProperty(r, 'url', { value: url });
                    return r;
                }
                const res = await next.call(this, input, init);
                if (!res.ok || !url.includes('/scripthash/') || !url.includes('/txs')) return res;
                const list = (await res.json()).filter((tx) => tx.txid !== hidden);
                const r = new Response(JSON.stringify(list), {
                    status: res.status,
                    headers: { 'content-type': 'application/json' },
                });
                // reqwest parses the response URL.
                Object.defineProperty(r, 'url', { value: res.url });
                return r;
            };
        }
        globalThis.__rgbHiddenTx = txid;",
    )
    .call2(&JsValue::NULL, &txid.into(), &ESPLORA_URL.into())
    .unwrap();
    HiddenTx
}

/// Esplora reports the hidden TX again when this drops.
#[allow(dead_code)]
pub struct HiddenTx;

impl Drop for HiddenTx {
    fn drop(&mut self) {
        run_js("globalThis.__rgbHiddenTx = null;");
    }
}

/// The first UTXO the wallet lists that matches `wanted`, if any.
#[allow(dead_code)]
pub async fn listed_utxo(wallet: &mut Wallet, wanted: impl Fn(&Utxo) -> bool) -> Option<Utxo> {
    wallet
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .into_iter()
        .map(|u| u.utxo)
        .find(wanted)
}

/// FastSync until the wallet lists a UTXO of the TX `txid` with `exists`.
#[allow(dead_code)]
pub async fn sync_until_utxo_of_tx(
    wallet: &mut Wallet,
    online: &Online,
    txid: &str,
    exists: bool,
) -> Utxo {
    for _ in 0..60 {
        sync_keychains(wallet, online, SyncStrategy::FastSync).await;
        if let Some(utxo) = listed_utxo(wallet, |u| u.outpoint.txid == txid).await
            && utxo.exists == exists
        {
            return utxo;
        }
        sleep_ms(500).await;
    }
    panic!("the UTXO of {txid} never had exists == {exists}");
}

/// Wait until the esplora mempool has the TX `txid`.
#[allow(dead_code)]
pub async fn wait_unconfirmed(txid: &str) {
    let seen = poll_until(
        30_000,
        || async move { tx_confirmed(txid).await == Some(false) },
    )
    .await;
    assert!(seen, "{txid} not in the esplora mempool");
}

/// Save the wallet, load it again and go online with the consistency check.
#[allow(dead_code)]
pub async fn reopened_checked(wallet: Wallet) -> (Wallet, Online) {
    wallet.flush().await.unwrap();
    let (wallet_data, keys) = (wallet.get_wallet_data(), wallet.get_keys());
    drop(wallet);
    let mut wallet = Wallet::new(wallet_data, keys).await.unwrap();
    let online = wallet.go_online(go_online_options(false)).await.unwrap();
    (wallet, online)
}
