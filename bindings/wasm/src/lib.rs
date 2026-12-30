// RefCell borrows held across .await are safe on wasm32 (single-threaded runtime).
#![allow(clippy::await_holding_refcell_ref)]

use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::HashMap;
use std::panic;
use wasm_bindgen::prelude::*;

use rgb_lib_wasm::wallet::Wallet;
use rgb_lib_wasm::wallet::{
    Online, OnlineOptions, Recipient, RefreshFilter, RefreshResult, SinglesigKeys, SyncOptions,
    WalletData,
};

/// Serialize to JsValue: 64-bit numbers as BigInt, maps as objects, a missing value as null.
fn to_js<T: Serialize>(val: &T) -> Result<JsValue, JsValue> {
    let serializer = serde_wasm_bindgen::Serializer::new()
        .serialize_large_number_types_as_bigints(true)
        .serialize_maps_as_objects(true)
        .serialize_missing_as_null(true);
    val.serialize(&serializer).map_err(|e| {
        js_err(rgb_lib_wasm::Error::Internal {
            details: e.to_string(),
        })
    })
}

fn set_code(error: &js_sys::Error, code: &str) -> JsValue {
    error.set_name(code);
    let _ = js_sys::Reflect::set(error, &"code".into(), &code.into());
    error.clone().into()
}

/// Convert a library error to a JS `Error`. `name` and `code` hold the variant.
/// The variant fields are properties of the error.
fn js_err(e: rgb_lib_wasm::Error) -> JsValue {
    let error = js_sys::Error::new(&e.to_string());
    let serializer = serde_wasm_bindgen::Serializer::new()
        .serialize_large_number_types_as_bigints(true)
        .serialize_missing_as_null(true);
    let code = match e.serialize(&serializer) {
        Ok(v) if v.is_string() => v.as_string().unwrap_or_default(),
        Ok(v) => {
            let entry = js_sys::Array::from(&js_sys::Object::entries(v.unchecked_ref()).get(0));
            for field in js_sys::Object::entries(entry.get(1).unchecked_ref()) {
                let field = js_sys::Array::from(&field);
                let key = snake_to_camel(&field.get(0).as_string().unwrap_or_default());
                let _ = js_sys::Reflect::set(&error, &key.into(), &field.get(1));
            }
            entry.get(0).as_string().unwrap_or_default()
        }
        Err(_) => "Internal".to_string(),
    };
    set_code(&error, &code)
}

fn snake_to_camel(s: &str) -> String {
    let mut parts = s.split('_');
    let mut out = parts.next().unwrap_or_default().to_string();
    for part in parts {
        let mut chars = part.chars();
        if let Some(c) = chars.next() {
            out.extend(c.to_uppercase());
            out.push_str(chars.as_str());
        }
    }
    out
}

/// Return a JS `Error` with code `InvalidArgument` for an argument the binding cannot read.
fn arg_err(details: String) -> JsValue {
    let error = js_sys::Error::new(&details);
    let _ = js_sys::Reflect::set(&error, &"details".into(), &details.into());
    set_code(&error, "InvalidArgument")
}

/// Read a JS argument. A 64-bit number is a BigInt or a safe-integer Number.
fn from_js<T: serde::de::DeserializeOwned>(value: JsValue, what: &str) -> Result<T, JsValue> {
    serde_wasm_bindgen::from_value(value).map_err(|e| arg_err(format!("Invalid {what}: {e}")))
}

/// Read the batch index. `None` selects every batch, so only `null` and `undefined` give it.
fn batch_idx_from_js(value: JsValue) -> Result<Option<i32>, JsValue> {
    if value.is_null() || value.is_undefined() {
        return Ok(None);
    }
    from_js(value, "batchTransferIdx").map(Some)
}

/// The JS form of the witness data. A 64-bit value is a BigInt or a safe-integer Number.
/// `blinding` may be absent.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WitnessDataInput {
    amount_sat: u64,
    blinding: Option<u64>,
}

/// The JS form of a recipient.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecipientInput {
    recipient_id: String,
    witness_data: Option<WitnessDataInput>,
    assignment: rgb_lib_wasm::Assignment,
    transport_endpoints: Vec<String>,
    public_key: Option<String>,
    encryption: rgb_lib_wasm::Encryption,
    expiration_timestamp: Option<u64>,
}

impl From<RecipientInput> for Recipient {
    fn from(r: RecipientInput) -> Self {
        Recipient {
            recipient_id: r.recipient_id,
            witness_data: r.witness_data.map(|w| rgb_lib_wasm::wallet::WitnessData {
                amount_sat: w.amount_sat,
                blinding: w.blinding,
            }),
            assignment: r.assignment,
            transport_endpoints: r.transport_endpoints,
            public_key: r.public_key,
            encryption: r.encryption,
            expiration_timestamp: r.expiration_timestamp,
        }
    }
}

fn recipient_map(value: JsValue) -> Result<HashMap<String, Vec<Recipient>>, JsValue> {
    let map: HashMap<String, Vec<RecipientInput>> = from_js(value, "recipient map")?;
    Ok(map
        .into_iter()
        .map(|(k, v)| (k, v.into_iter().map(Recipient::from).collect()))
        .collect())
}

/// Set `closeMethod` to the UDL name of the close method.
fn set_close_method(obj: &JsValue, close_method: &impl std::fmt::Debug) -> Result<(), JsValue> {
    js_sys::Reflect::set(
        obj,
        &"closeMethod".into(),
        &format!("{close_method:?}").into(),
    )?;
    Ok(())
}

/// Set `closeMethod` on each witness of the JS inspection `inspection`.
fn set_close_methods(
    inspection: &JsValue,
    witnesses: &[rgb_lib_wasm::no_wallet::RgbInspection],
) -> Result<(), JsValue> {
    let js_witnesses = js_sys::Array::from(&js_sys::Reflect::get(inspection, &"witnesses".into())?);
    for (i, witness) in witnesses.iter().enumerate() {
        set_close_method(&js_witnesses.get(i as u32), &witness.close_method)?;
    }
    Ok(())
}

/// Convert a refresh result to a `Map` from the batch transfer index to
/// `{ updatedStatus, failure }`.
fn refresh_result_to_js(result: RefreshResult) -> Result<JsValue, JsValue> {
    let map = js_sys::Map::new();
    for (idx, rt) in result {
        let entry = js_sys::Object::new();
        js_sys::Reflect::set(&entry, &"updatedStatus".into(), &to_js(&rt.updated_status)?)?;
        js_sys::Reflect::set(
            &entry,
            &"failure".into(),
            &rt.failure.map_or(JsValue::NULL, js_err),
        )?;
        map.set(&idx.into(), &entry);
    }
    Ok(map.into())
}

/// Convert an exported contract to `{ contract: Uint8Array, media: Uint8Array[] }`.
pub fn exported_contract_to_js(
    exported: &rgb_lib_wasm::wallet::ExportedContract,
) -> Result<JsValue, JsValue> {
    let obj = js_sys::Object::new();
    js_sys::Reflect::set(
        &obj,
        &"contract".into(),
        &js_sys::Uint8Array::from(&exported.contract[..]),
    )?;
    let media = js_sys::Array::new();
    for m in &exported.media {
        media.push(&js_sys::Uint8Array::from(&m[..]));
    }
    js_sys::Reflect::set(&obj, &"media".into(), &media)?;
    Ok(obj.into())
}

/// Parse an optional encryption preference: "Required", "Unsupported" or "Optional".
fn parse_encryption(
    encryption: Option<String>,
) -> Result<Option<rgb_lib_wasm::Encryption>, JsValue> {
    encryption
        .map(|e| {
            serde_wasm_bindgen::from_value(JsValue::from_str(&e))
                .map_err(|_| arg_err(format!("Invalid encryption: {e}")))
        })
        .transpose()
}

#[wasm_bindgen(typescript_custom_section)]
const TYPES_TS: &'static str = include_str!("types.d.ts");

#[wasm_bindgen]
extern "C" {
    /// JS sign options object (see the `SignOptions` TypeScript interface).
    #[wasm_bindgen(typescript_type = "SignOptions")]
    pub type JsSignOptions;
}

#[wasm_bindgen]
extern "C" {
    /// A JS `AbortSignal`.
    #[wasm_bindgen(typescript_type = "AbortSignal")]
    pub type JsAbortSignal;
}

#[wasm_bindgen(inline_js = r#"
export function listen_abort(signal, fire) {
    if (!(signal instanceof AbortSignal)) throw new TypeError("not an AbortSignal");
    if (signal.aborted) {
        fire();
        return () => {};
    }
    signal.addEventListener("abort", fire, { once: true });
    return () => signal.removeEventListener("abort", fire);
}
"#)]
extern "C" {
    #[wasm_bindgen(catch)]
    fn listen_abort(
        signal: &JsAbortSignal,
        fire: &Closure<dyn FnMut()>,
    ) -> Result<js_sys::Function, JsValue>;
}

/// A JS `AbortSignal` linked to a wallet signal. Drop removes the listener.
struct JsAbort {
    signal: rgb_lib_wasm::AbortSignal,
    remove: js_sys::Function,
    _fire: Closure<dyn FnMut()>,
}

impl JsAbort {
    fn new(signal: Option<JsAbortSignal>) -> Result<Option<Self>, JsValue> {
        let Some(js_signal) = signal else {
            return Ok(None);
        };
        let controller = rgb_lib_wasm::AbortController::new();
        let signal = controller.signal();
        let fire = Closure::new(move || controller.abort());
        let remove = listen_abort(&js_signal, &fire)
            .map_err(|_| arg_err("Invalid AbortSignal".to_string()))?;
        Ok(Some(Self {
            signal,
            remove,
            _fire: fire,
        }))
    }

    fn signal(abort: &Option<Self>) -> Option<rgb_lib_wasm::AbortSignal> {
        abort.as_ref().map(|a| a.signal.clone())
    }
}

impl Drop for JsAbort {
    fn drop(&mut self) {
        let _ = self.remove.call0(&JsValue::NULL);
    }
}

#[wasm_bindgen]
extern "C" {
    /// JS backup store object (see the `BackupStore` TypeScript interface).
    #[wasm_bindgen(typescript_type = "BackupStore")]
    pub type JsBackupStore;
}

fn parse_key(
    key: &[u8],
) -> Result<rgb_lib_wasm::bdk_wallet::bitcoin::secp256k1::SecretKey, JsValue> {
    rgb_lib_wasm::bdk_wallet::bitcoin::secp256k1::SecretKey::from_slice(key)
        .map_err(|e| arg_err(format!("Invalid key: {e}")))
}

/// Mirror of the BDK sign options: a missing field keeps the BDK default.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SignOptions {
    trust_witness_utxo: Option<bool>,
    assume_height: Option<u32>,
    allow_all_sighashes: Option<bool>,
    try_finalize: Option<bool>,
    sign_with_tap_internal_key: Option<bool>,
    allow_grinding: Option<bool>,
}

impl From<SignOptions> for rgb_lib_wasm::bdk_wallet::SignOptions {
    fn from(o: SignOptions) -> Self {
        let d = Self::default();
        Self {
            trust_witness_utxo: o.trust_witness_utxo.unwrap_or(d.trust_witness_utxo),
            assume_height: o.assume_height.or(d.assume_height),
            allow_all_sighashes: o.allow_all_sighashes.unwrap_or(d.allow_all_sighashes),
            try_finalize: o.try_finalize.unwrap_or(d.try_finalize),
            sign_with_tap_internal_key: o
                .sign_with_tap_internal_key
                .unwrap_or(d.sign_with_tap_internal_key),
            allow_grinding: o.allow_grinding.unwrap_or(d.allow_grinding),
            ..d
        }
    }
}

fn js_to_sign_options_opt(
    value: Option<JsSignOptions>,
) -> Result<Option<rgb_lib_wasm::bdk_wallet::SignOptions>, JsValue> {
    value
        .map(|v| from_js::<SignOptions>(v.into(), "SignOptions object").map(Into::into))
        .transpose()
}

/// Read a network from its exact enum name.
fn js_to_network(s: &str) -> Result<rgb_lib_wasm::BitcoinNetwork, JsValue> {
    serde_wasm_bindgen::from_value(JsValue::from_str(s)).map_err(|_| {
        js_err(rgb_lib_wasm::Error::InvalidBitcoinNetwork {
            network: s.to_string(),
        })
    })
}

/// Read a witness version from its exact enum name.
fn js_to_witness_version(s: &str) -> Result<rgb_lib_wasm::keys::WitnessVersion, JsValue> {
    serde_wasm_bindgen::from_value(JsValue::from_str(s)).map_err(|_| {
        js_err(rgb_lib_wasm::Error::InvalidWitnessVersion {
            witness_version: s.to_string(),
        })
    })
}

/// Run `fut` with the JS `signal`.
async fn abortable<T>(
    signal: Option<JsAbortSignal>,
    fut: impl std::future::Future<Output = Result<T, rgb_lib_wasm::Error>>,
) -> Result<T, JsValue> {
    let abort = JsAbort::new(signal)?;
    rgb_lib_wasm::AbortSignal::run(JsAbort::signal(&abort), fut)
        .await
        .map_err(js_err)
}

#[wasm_bindgen(js_namespace = console)]
extern "C" {
    #[wasm_bindgen(js_name = error)]
    fn console_error(s: &str);
}

#[wasm_bindgen(start)]
pub fn init() {
    let _ = web_time::Instant::now();
    static PANIC_HOOK: std::sync::Once = std::sync::Once::new();
    PANIC_HOOK.call_once(|| {
        panic::set_hook(Box::new(move |info| {
            let location = info
                .location()
                .map(|l| {
                    format!(
                        "at {}:{}",
                        l.file().rsplit('/').next().unwrap_or("unknown"),
                        l.line()
                    )
                })
                .unwrap_or_default();
            let msg = format!("[rgb-lib WASM panic] {location}");
            console_error(&msg);
        }));
    });
}

/// Maximum seconds in the future an invoice or operation expiration can be.
#[wasm_bindgen(js_name = "maxExpirationSecs")]
pub fn max_expiration_secs() -> u32 {
    rgb_lib_wasm::wallet::MAX_EXPIRATION_SECS
}

#[wasm_bindgen(js_name = "generateKeys", unchecked_return_type = "Keys")]
pub fn generate_keys(
    #[wasm_bindgen(js_name = "bitcoinNetwork", unchecked_param_type = "BitcoinNetwork")]
    network: &str,
    #[wasm_bindgen(js_name = "witnessVersion", unchecked_param_type = "WitnessVersion")]
    witness_version: &str,
) -> Result<JsValue, JsValue> {
    let bitcoin_network = js_to_network(network)?;
    let witness_version = js_to_witness_version(witness_version)?;
    let keys = rgb_lib_wasm::keys::generate_keys(bitcoin_network, witness_version);
    to_js(&keys)
}

#[wasm_bindgen(js_name = "restoreKeys", unchecked_return_type = "Keys")]
pub fn restore_keys(
    #[wasm_bindgen(js_name = "bitcoinNetwork", unchecked_param_type = "BitcoinNetwork")]
    network: &str,
    mnemonic: &str,
    #[wasm_bindgen(js_name = "witnessVersion", unchecked_param_type = "WitnessVersion")]
    witness_version: &str,
) -> Result<JsValue, JsValue> {
    let bitcoin_network = js_to_network(network)?;
    let witness_version = js_to_witness_version(witness_version)?;
    let keys =
        rgb_lib_wasm::keys::restore_keys(bitcoin_network, mnemonic.to_string(), witness_version)
            .map_err(js_err)?;
    to_js(&keys)
}

/// Restore an encrypted backup into `dataDir`. Open the wallet with `Wallet.load`.
#[wasm_bindgen(js_name = "restoreBackup")]
pub async fn restore_backup(
    #[wasm_bindgen(js_name = "backupBytes", unchecked_param_type = "Uint8Array")] backup_bytes: Vec<
        u8,
    >,
    password: String,
    #[wasm_bindgen(js_name = "dataDir")] data_dir: String,
) -> Result<(), JsValue> {
    rgb_lib_wasm::wallet::restore_backup(&backup_bytes, &password, &data_dir)
        .await
        .map_err(js_err)
}

#[wasm_bindgen(js_name = "Wallet")]
pub struct WasmWallet {
    inner: RefCell<Wallet>,
}

#[wasm_bindgen(js_class = "Wallet")]
impl WasmWallet {
    /// Open the wallet stored under `<dataDir>/<masterFingerprint>`, or create one, from a
    /// WalletData object and a SinglesigKeys object.
    /// It saves a new wallet, or changed settings, before it returns.
    /// See the README section "Use a wallet from one place at a time": the library does not enforce it.
    #[wasm_bindgen(js_name = "create")]
    pub async fn create(
        #[wasm_bindgen(js_name = "walletData", unchecked_param_type = "WalletDataInput")]
        wallet_data: JsValue,
        #[wasm_bindgen(unchecked_param_type = "SinglesigKeysInput")] keys: JsValue,
    ) -> Result<WasmWallet, JsValue> {
        let wd: WalletData = from_js(wallet_data, "WalletData object")?;
        let keys: SinglesigKeys = from_js(keys, "SinglesigKeys object")?;
        let wallet = Wallet::new(wd, keys).await.map_err(js_err)?;
        Ok(WasmWallet {
            inner: RefCell::new(wallet),
        })
    }

    /// Load a saved wallet with its saved settings.
    /// A null `mnemonic` loads it watch-only.
    #[wasm_bindgen(js_name = "load")]
    pub async fn load(
        #[wasm_bindgen(js_name = "dataDir")] data_dir: &str,
        #[wasm_bindgen(js_name = "masterFingerprint")] master_fingerprint: &str,
        mnemonic: Option<String>,
    ) -> Result<WasmWallet, JsValue> {
        let wallet = Wallet::load(data_dir, master_fingerprint, mnemonic)
            .await
            .map_err(js_err)?;
        Ok(WasmWallet {
            inner: RefCell::new(wallet),
        })
    }

    /// Durably persist current wallet state to IndexedDB.
    #[wasm_bindgen(js_name = "flush")]
    pub async fn flush(&self) -> Result<(), JsValue> {
        self.inner.borrow().flush().await.map_err(js_err)
    }

    /// Return the error of the last failed IndexedDB save, until a save commits.
    #[wasm_bindgen(
        js_name = "lastSaveError",
        unchecked_return_type = "RgbLibError | null"
    )]
    pub fn last_save_error(&self) -> JsValue {
        self.inner
            .borrow()
            .last_save_error()
            .map_or(JsValue::NULL, |details| {
                js_err(rgb_lib_wasm::Error::Database { details })
            })
    }

    /// Return the WalletData as a JS object.
    #[wasm_bindgen(js_name = "getWalletData", unchecked_return_type = "WalletData")]
    pub fn get_wallet_data(&self) -> Result<JsValue, JsValue> {
        to_js(&self.inner.borrow().get_wallet_data())
    }

    /// Return the SinglesigKeys as a JS object. `mnemonic` is null on a watch-only wallet.
    #[wasm_bindgen(js_name = "getKeys", unchecked_return_type = "SinglesigKeys")]
    pub fn get_keys(&self) -> Result<JsValue, JsValue> {
        to_js(&self.inner.borrow().get_keys())
    }

    /// Return the colored and vanilla descriptors as a JS object.
    /// The descriptors of a signing wallet hold its account private keys.
    #[wasm_bindgen(
        js_name = "getDescriptors",
        unchecked_return_type = "WalletDescriptors"
    )]
    pub fn get_descriptors(&self) -> Result<JsValue, JsValue> {
        to_js(&self.inner.borrow().get_descriptors())
    }

    /// Issue a new NIA (Non-Inflatable Asset).
    ///
    /// `amounts` is a JS array of u64 values.
    #[wasm_bindgen(js_name = "issueAssetNia", unchecked_return_type = "AssetNIA")]
    pub fn issue_asset_nia(
        &self,
        ticker: &str,
        name: &str,
        #[wasm_bindgen(unchecked_param_type = "number")] precision: JsValue,
        #[wasm_bindgen(unchecked_param_type = "(bigint | number)[]")] amounts: JsValue,
    ) -> Result<JsValue, JsValue> {
        let precision: u8 = from_js(precision, "precision")?;
        let amounts: Vec<u64> = from_js(amounts, "amounts array")?;
        let asset = self
            .inner
            .borrow()
            .issue_asset_nia(ticker.to_string(), name.to_string(), precision, amounts)
            .map_err(js_err)?;
        to_js(&asset)
    }

    /// Issue a new CFA (Collectible Fungible Asset).
    ///
    /// `amounts` is a JS array of u64 values. `media` holds the bytes of the asset media.
    #[wasm_bindgen(js_name = "issueAssetCfa", unchecked_return_type = "AssetCFA")]
    pub fn issue_asset_cfa(
        &self,
        name: &str,
        details: Option<String>,
        #[wasm_bindgen(unchecked_param_type = "number")] precision: JsValue,
        #[wasm_bindgen(unchecked_param_type = "(bigint | number)[]")] amounts: JsValue,
        media: Option<js_sys::Uint8Array>,
    ) -> Result<JsValue, JsValue> {
        let precision: u8 = from_js(precision, "precision")?;
        let amounts: Vec<u64> = from_js(amounts, "amounts array")?;
        let asset = self
            .inner
            .borrow()
            .issue_asset_cfa(
                name.to_string(),
                details,
                precision,
                amounts,
                media.map(|m| m.to_vec()),
            )
            .map_err(js_err)?;
        to_js(&asset)
    }

    /// Issue a new UDA (Unique Digital Asset).
    ///
    /// `media` holds the bytes of the token media. `attachments` holds at most 20 more media.
    #[wasm_bindgen(js_name = "issueAssetUda", unchecked_return_type = "AssetUDA")]
    pub fn issue_asset_uda(
        &self,
        ticker: &str,
        name: &str,
        details: Option<String>,
        #[wasm_bindgen(unchecked_param_type = "number")] precision: JsValue,
        media: Option<js_sys::Uint8Array>,
        attachments: Vec<js_sys::Uint8Array>,
    ) -> Result<JsValue, JsValue> {
        let precision: u8 = from_js(precision, "precision")?;
        let asset = self
            .inner
            .borrow()
            .issue_asset_uda(
                ticker.to_string(),
                name.to_string(),
                details,
                precision,
                media.map(|m| m.to_vec()),
                attachments.iter().map(|a| a.to_vec()).collect(),
            )
            .map_err(js_err)?;
        to_js(&asset)
    }

    /// Issue a new IFA (Inflatable Fungible Asset).
    ///
    /// `amounts` is a JS array of u64 values.
    /// `inflationAmounts` is a JS array of u64 values for inflation allowances.
    /// `linkRight` issues the link right, `linkedFromContract` is the contract linked from,
    /// `skipContractChecks` skips the checks on that contract.
    #[wasm_bindgen(js_name = "issueAssetIfa", unchecked_return_type = "AssetIFA")]
    #[allow(clippy::too_many_arguments)]
    pub fn issue_asset_ifa(
        &self,
        ticker: Option<String>,
        name: &str,
        #[wasm_bindgen(unchecked_param_type = "number")] precision: JsValue,
        #[wasm_bindgen(unchecked_param_type = "(bigint | number)[]")] amounts: JsValue,
        #[wasm_bindgen(
            js_name = "inflationAmounts",
            unchecked_param_type = "(bigint | number)[]"
        )]
        inflation_amounts_js: JsValue,
        #[wasm_bindgen(js_name = "rejectListUrl")] reject_list_url: Option<String>,
        #[wasm_bindgen(js_name = "linkRight")] link_right: bool,
        #[wasm_bindgen(js_name = "linkedFromContract")] linked_from_contract: Option<String>,
        #[wasm_bindgen(js_name = "skipContractChecks")] skip_contract_checks: bool,
    ) -> Result<JsValue, JsValue> {
        let precision: u8 = from_js(precision, "precision")?;
        let amounts: Vec<u64> = from_js(amounts, "amounts array")?;
        let inflation_amounts: Vec<u64> = from_js(inflation_amounts_js, "inflation_amounts array")?;
        let asset = self
            .inner
            .borrow()
            .issue_asset_ifa(
                ticker,
                name.to_string(),
                precision,
                amounts,
                inflation_amounts,
                reject_list_url,
                link_right,
                linked_from_contract,
                skip_contract_checks,
            )
            .map_err(js_err)?;
        to_js(&asset)
    }

    /// Issue a new BFA (Bridged Fungible Asset) with `mintRights` mint rights and no units.
    ///
    /// `contractAddress` is the bridge contract on the EVM chain `chainId`.
    /// `rejectListAddress` is an optional reject list contract on the same chain.
    /// `linkRight` issues the link right, `linkedFromContract` is the contract linked from,
    /// `skipContractChecks` skips the checks on that contract.
    #[wasm_bindgen(js_name = "issueAssetBfa", unchecked_return_type = "AssetBFA")]
    #[allow(clippy::too_many_arguments)]
    pub fn issue_asset_bfa(
        &self,
        ticker: Option<String>,
        name: &str,
        #[wasm_bindgen(unchecked_param_type = "number")] precision: JsValue,
        #[wasm_bindgen(js_name = "mintRights", unchecked_param_type = "number")]
        mint_rights: JsValue,
        #[wasm_bindgen(js_name = "chainId", unchecked_param_type = "bigint | number")]
        chain_id: JsValue,
        #[wasm_bindgen(js_name = "contractAddress")] contract_address: &str,
        #[wasm_bindgen(js_name = "rejectListAddress")] reject_list_address: Option<String>,
        #[wasm_bindgen(js_name = "linkRight")] link_right: bool,
        #[wasm_bindgen(js_name = "linkedFromContract")] linked_from_contract: Option<String>,
        #[wasm_bindgen(js_name = "skipContractChecks")] skip_contract_checks: bool,
    ) -> Result<JsValue, JsValue> {
        let precision: u8 = from_js(precision, "precision")?;
        let mint_rights: u8 = from_js(mint_rights, "mintRights")?;
        let chain_id: u64 = from_js(chain_id, "chain ID")?;
        let asset = self
            .inner
            .borrow()
            .issue_asset_bfa(
                ticker,
                name.to_string(),
                precision,
                mint_rights,
                chain_id,
                contract_address.to_string(),
                reject_list_address,
                link_right,
                linked_from_contract,
                skip_contract_checks,
            )
            .map_err(js_err)?;
        to_js(&asset)
    }

    /// Return the BTC balance. Syncs first unless `skipSync` is true.
    #[wasm_bindgen(js_name = "getBtcBalance", unchecked_return_type = "BtcBalance")]
    pub async fn get_btc_balance(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online | null")] online: JsValue,
        #[wasm_bindgen(js_name = "skipSync")] skip_sync: bool,
        signal: Option<JsAbortSignal>,
    ) -> Result<JsValue, JsValue> {
        let online = from_js::<Option<Online>>(online, "Online object")?;
        let mut wallet = self.inner.borrow_mut();
        let balance = abortable(signal, wallet.get_btc_balance(online, skip_sync)).await?;
        to_js(&balance)
    }

    /// Return metadata for a specific asset (name, ticker, precision, supply, etc.).
    #[wasm_bindgen(js_name = "getAssetMetadata", unchecked_return_type = "Metadata")]
    pub fn get_asset_metadata(
        &self,
        #[wasm_bindgen(js_name = "assetId")] asset_id: &str,
    ) -> Result<JsValue, JsValue> {
        let metadata = self
            .inner
            .borrow()
            .get_asset_metadata(asset_id.to_string())
            .map_err(js_err)?;
        to_js(&metadata)
    }

    /// Export the contract of an RGB asset with its media.
    /// Returns `{ contract: Uint8Array, media: Uint8Array[] }`.
    #[wasm_bindgen(js_name = "exportContract", unchecked_return_type = "ExportedContract")]
    pub fn export_contract(
        &self,
        #[wasm_bindgen(js_name = "assetId")] asset_id: &str,
    ) -> Result<JsValue, JsValue> {
        let exported = self
            .inner
            .borrow()
            .export_contract(asset_id.to_string())
            .map_err(js_err)?;
        exported_contract_to_js(&exported)
    }

    /// Export the contract of an RGB asset (bytes, no bundles), without its media.
    #[wasm_bindgen(js_name = "exportContractBytes")]
    pub fn export_contract_bytes(
        &self,
        #[wasm_bindgen(js_name = "assetId")] asset_id: &str,
    ) -> Result<Vec<u8>, JsValue> {
        self.inner
            .borrow()
            .export_contract_bytes(asset_id.to_string())
            .map_err(js_err)
    }

    /// Import the contract of an RGB asset (bytes, no bundles) with the bytes of the media it needs.
    #[wasm_bindgen(js_name = "importContract")]
    pub fn import_contract(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Uint8Array")] contract: &[u8],
        media: Vec<js_sys::Uint8Array>,
    ) -> Result<(), JsValue> {
        let media = media.iter().map(|m| m.to_vec()).collect();
        self.inner
            .borrow_mut()
            .import_contract(contract, media)
            .map_err(js_err)
    }

    /// Return the balance for a specific asset.
    #[wasm_bindgen(js_name = "getAssetBalance", unchecked_return_type = "Balance")]
    pub fn get_asset_balance(
        &self,
        #[wasm_bindgen(js_name = "assetId")] asset_id: &str,
    ) -> Result<JsValue, JsValue> {
        let balance = self
            .inner
            .borrow()
            .get_asset_balance(asset_id.to_string())
            .map_err(js_err)?;
        to_js(&balance)
    }

    /// List known RGB assets. Pass a JS array of schema strings to filter, or empty for all.
    #[wasm_bindgen(js_name = "listAssets", unchecked_return_type = "Assets")]
    pub fn list_assets(
        &self,
        #[wasm_bindgen(js_name = "filterAssetSchemas", unchecked_param_type = "AssetSchema[]")]
        filter_asset_schemas_js: JsValue,
    ) -> Result<JsValue, JsValue> {
        let schemas: Vec<rgb_lib_wasm::AssetSchema> = from_js(filter_asset_schemas_js, "schemas")?;
        let assets = self.inner.borrow().list_assets(schemas).map_err(js_err)?;
        to_js(&assets)
    }

    /// List RGB transfers matching an asset filter ("AnyOrNone", "None" or {"Id": "<asset_id>"})
    /// and a scope ("All", {"Txid": "<txid>"} or {"BatchTransfer": <idx>}).
    #[wasm_bindgen(js_name = "listTransfers", unchecked_return_type = "Transfer[]")]
    pub fn list_transfers(
        &self,
        #[wasm_bindgen(js_name = "assetFilter", unchecked_param_type = "AssetFilter")]
        asset_filter_js: JsValue,
        #[wasm_bindgen(unchecked_param_type = "TransferScope")] scope: JsValue,
    ) -> Result<JsValue, JsValue> {
        let asset_filter: rgb_lib_wasm::wallet::AssetFilter =
            from_js(asset_filter_js, "asset filter")?;
        let scope: rgb_lib_wasm::wallet::TransferScope = from_js(scope, "scope")?;
        let transfers = self
            .inner
            .borrow()
            .list_transfers(asset_filter, scope)
            .map_err(js_err)?;
        to_js(&transfers)
    }

    /// List unspent outputs. Syncs first unless `skipSync` is true.
    #[wasm_bindgen(js_name = "listUnspents", unchecked_return_type = "Unspent[]")]
    pub async fn list_unspents(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online | null")] online: JsValue,
        #[wasm_bindgen(js_name = "settledOnly")] settled_only: bool,
        #[wasm_bindgen(js_name = "skipSync")] skip_sync: bool,
        signal: Option<JsAbortSignal>,
    ) -> Result<JsValue, JsValue> {
        let online = from_js::<Option<Online>>(online, "Online object")?;
        let mut wallet = self.inner.borrow_mut();
        let unspents = abortable(
            signal,
            wallet.list_unspents(online, settled_only, skip_sync),
        )
        .await?;
        to_js(&unspents)
    }

    /// List the settled allocations of an asset that its reject list rejects. Does not sync.
    #[wasm_bindgen(
        js_name = "listRejectedAllocations",
        unchecked_return_type = "RejectedAllocation[]"
    )]
    pub async fn list_rejected_allocations(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online")] online: JsValue,
        #[wasm_bindgen(js_name = "assetId")] asset_id: String,
        signal: Option<JsAbortSignal>,
    ) -> Result<JsValue, JsValue> {
        let online: Online = from_js(online, "Online object")?;
        let wallet = self.inner.borrow();
        let rejected =
            abortable(signal, wallet.list_rejected_allocations(online, asset_id)).await?;
        to_js(&rejected)
    }

    /// List Bitcoin transactions. Syncs first unless `skipSync` is true.
    #[wasm_bindgen(js_name = "listTransactions", unchecked_return_type = "Transaction[]")]
    pub async fn list_transactions(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online | null")] online: JsValue,
        #[wasm_bindgen(js_name = "skipSync")] skip_sync: bool,
        signal: Option<JsAbortSignal>,
    ) -> Result<JsValue, JsValue> {
        let online = from_js::<Option<Online>>(online, "Online object")?;
        let mut wallet = self.inner.borrow_mut();
        let txs = abortable(signal, wallet.list_transactions(online, skip_sync)).await?;
        to_js(&txs)
    }

    /// List begun vanilla operations that are not ended or aborted.
    #[wasm_bindgen(
        js_name = "listPendingVanillaTxs",
        unchecked_return_type = "PendingVanillaTx[]"
    )]
    pub fn list_pending_vanilla_txs(&self) -> Result<JsValue, JsValue> {
        let txs = self
            .inner
            .borrow()
            .list_pending_vanilla_txs()
            .map_err(js_err)?;
        to_js(&txs)
    }

    /// Abort a begun vanilla operation: delete it and release its inputs.
    #[wasm_bindgen(js_name = "abortPendingVanillaTx")]
    pub async fn abort_pending_vanilla_tx(&self, txid: &str) -> Result<(), JsValue> {
        self.inner
            .borrow()
            .abort_pending_vanilla_tx(txid.to_string())
            .await
            .map_err(js_err)
    }

    /// Sign a PSBT (base64-encoded) with optional sign options. Returns the signed PSBT string.
    #[wasm_bindgen(js_name = "signPsbt")]
    pub fn sign_psbt(
        &self,
        #[wasm_bindgen(js_name = "unsignedPsbt")] unsigned_psbt: &str,
        #[wasm_bindgen(js_name = "signOptions")] sign_options: Option<JsSignOptions>,
    ) -> Result<String, JsValue> {
        let sign_options = js_to_sign_options_opt(sign_options)?;
        self.inner
            .borrow()
            .sign_psbt(unsigned_psbt.to_string(), sign_options)
            .map_err(js_err)
    }

    /// Finalize a signed PSBT (base64-encoded). Returns the finalized PSBT string.
    #[wasm_bindgen(js_name = "finalizePsbt")]
    pub fn finalize_psbt(
        &self,
        #[wasm_bindgen(js_name = "signedPsbt")] signed_psbt: &str,
    ) -> Result<String, JsValue> {
        self.inner
            .borrow()
            .finalize_psbt(signed_psbt.to_string(), None)
            .map_err(js_err)
    }

    /// Inspect a PSBT (base64-encoded) without signing or changing it. Returns a PsbtInspection object.
    #[wasm_bindgen(js_name = "inspectPsbt", unchecked_return_type = "PsbtInspection")]
    pub fn inspect_psbt(&self, psbt: &str) -> Result<JsValue, JsValue> {
        to_js(
            &self
                .inner
                .borrow()
                .inspect_psbt(psbt.to_string())
                .map_err(js_err)?,
        )
    }

    /// Inspect a PSBT and the fascia (`details.fascia` of a `*Begin` result) this wallet built. Returns an RgbInspection object.
    ///
    /// `maxFasciaSize` (a BigInt or a safe-integer Number) limits the fascia size in bytes.
    /// `maxBundles` (number) limits the bundle count.
    #[wasm_bindgen(js_name = "inspectFascia", unchecked_return_type = "RgbInspection")]
    pub fn inspect_fascia(
        &self,
        psbt: &str,
        #[wasm_bindgen(unchecked_param_type = "Uint8Array")] fascia: &[u8],
        #[wasm_bindgen(unchecked_param_type = "bigint | number | null")] entropy: JsValue,
        #[wasm_bindgen(js_name = "maxFasciaSize", unchecked_param_type = "bigint | number")]
        max_fascia_size: JsValue,
        #[wasm_bindgen(js_name = "maxBundles", unchecked_param_type = "number")]
        max_bundles: JsValue,
    ) -> Result<JsValue, JsValue> {
        let max_bundles: u32 = from_js(max_bundles, "maxBundles")?;
        let entropy: Option<u64> = from_js(entropy, "entropy")?;
        let max_fascia_size: u64 = from_js(max_fascia_size, "max fascia size")?;
        let inspection = self
            .inner
            .borrow()
            .inspect_fascia(
                psbt.to_string(),
                fascia,
                entropy,
                max_fascia_size,
                max_bundles,
            )
            .map_err(js_err)?;
        let js = to_js(&inspection)?;
        set_close_method(&js, &inspection.close_method)?;
        Ok(js)
    }

    /// Blind an UTXO to receive RGB assets. Returns ReceiveData as a JS object.
    ///
    /// `online` is the Online object returned by `goOnline`. It can be null for an out-of-band
    /// receive.
    /// `assignment` is a JS object like `{ "Fungible": 100 }` or `"NonFungible"`, `"MintRight"`
    /// or `"Any"`.
    /// `receiveAmountPolicy` is "Whatever", "Exact" or "AtLeast": how the received amount is
    /// checked. "Exact" and "AtLeast" need a non-zero amount.
    /// `expirationTimestamp` is a UTC timestamp in seconds, as a BigInt or a safe-integer Number.
    /// `transportEndpoints` is a JS array with at most 1 endpoint string. An empty array selects
    /// the out-of-band exchange: the wallet does not reserve the invoice on a proxy.
    /// `encryption` is "Required" (default), "Unsupported" or "Optional".
    /// `quota` is the number of transfers the invoice can receive (default 1).
    #[wasm_bindgen(js_name = "blindReceive", unchecked_return_type = "ReceiveData")]
    #[allow(clippy::too_many_arguments)]
    pub async fn blind_receive(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online | null")] online: JsValue,
        #[wasm_bindgen(js_name = "assetId")] asset_id: Option<String>,
        #[wasm_bindgen(unchecked_param_type = "AssignmentInput")] assignment: JsValue,
        #[wasm_bindgen(
            js_name = "receiveAmountPolicy",
            unchecked_param_type = "ReceiveAmountPolicy"
        )]
        receive_amount_policy: JsValue,
        #[wasm_bindgen(
            js_name = "expirationTimestamp",
            unchecked_param_type = "bigint | number"
        )]
        expiration_timestamp_js: JsValue,
        #[wasm_bindgen(js_name = "transportEndpoints", unchecked_param_type = "string[]")]
        transport_endpoints_js: JsValue,
        #[wasm_bindgen(js_name = "minConfirmations", unchecked_param_type = "number")]
        min_confirmations: JsValue,
        #[wasm_bindgen(unchecked_optional_param_type = "Encryption | null")] encryption: Option<
            String,
        >,
        #[wasm_bindgen(unchecked_optional_param_type = "number | null")] quota: JsValue,
        #[wasm_bindgen(unchecked_optional_param_type = "AbortSignal | null")] signal: Option<
            JsAbortSignal,
        >,
    ) -> Result<JsValue, JsValue> {
        let min_confirmations: u8 = from_js(min_confirmations, "minConfirmations")?;
        let quota: Option<u32> = from_js(quota, "quota")?;
        let online = from_js::<Option<Online>>(online, "Online object")?;
        let expiration_timestamp: u64 = from_js(expiration_timestamp_js, "expiration timestamp")?;
        let assignment: rgb_lib_wasm::Assignment = from_js(assignment, "assignment")?;
        let receive_amount_policy: rgb_lib_wasm::ReceiveAmountPolicy =
            from_js(receive_amount_policy, "receiveAmountPolicy")?;
        let transport_endpoints: Vec<String> =
            from_js(transport_endpoints_js, "transport endpoints")?;
        let encryption = parse_encryption(encryption)?;
        let mut wallet = self.inner.borrow_mut();
        let data = abortable(
            signal,
            wallet.blind_receive(
                online,
                asset_id,
                assignment,
                receive_amount_policy,
                expiration_timestamp,
                transport_endpoints,
                min_confirmations,
                encryption,
                quota,
            ),
        )
        .await?;
        to_js(&data)
    }

    /// Create an address to receive RGB assets via witness TX. Returns ReceiveData as a JS object.
    ///
    /// `online` is the Online object returned by `goOnline`. It can be null for an out-of-band
    /// receive.
    /// `transportEndpoints` is a JS array with at most 1 endpoint string. An empty array selects
    /// the out-of-band exchange: the wallet does not reserve the invoice on a proxy.
    /// `assignment` is a JS object like `{ "Fungible": 100 }`, `"MintRight"` or `"Any"`.
    /// `receiveAmountPolicy` is "Whatever", "Exact" or "AtLeast": how the received amount is
    /// checked. "Exact" and "AtLeast" need a non-zero amount.
    /// `expirationTimestamp` is a UTC timestamp in seconds, as a BigInt or a safe-integer Number.
    /// `encryption` is "Required" (default), "Unsupported" or "Optional".
    /// `quota` is the number of transfers the invoice can receive (default 1).
    /// `address` reuses the address of an earlier witness receive (`ReceiveData.address`).
    #[wasm_bindgen(js_name = "witnessReceive", unchecked_return_type = "ReceiveData")]
    #[allow(clippy::too_many_arguments)]
    pub async fn witness_receive(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online | null")] online: JsValue,
        #[wasm_bindgen(js_name = "assetId")] asset_id: Option<String>,
        #[wasm_bindgen(unchecked_param_type = "AssignmentInput")] assignment: JsValue,
        #[wasm_bindgen(
            js_name = "receiveAmountPolicy",
            unchecked_param_type = "ReceiveAmountPolicy"
        )]
        receive_amount_policy: JsValue,
        #[wasm_bindgen(
            js_name = "expirationTimestamp",
            unchecked_param_type = "bigint | number"
        )]
        expiration_timestamp_js: JsValue,
        #[wasm_bindgen(js_name = "transportEndpoints", unchecked_param_type = "string[]")]
        transport_endpoints_js: JsValue,
        #[wasm_bindgen(js_name = "minConfirmations", unchecked_param_type = "number")]
        min_confirmations: JsValue,
        #[wasm_bindgen(unchecked_optional_param_type = "Encryption | null")] encryption: Option<
            String,
        >,
        #[wasm_bindgen(unchecked_optional_param_type = "number | null")] quota: JsValue,
        #[wasm_bindgen(unchecked_optional_param_type = "string | null")] address: Option<String>,
        #[wasm_bindgen(unchecked_optional_param_type = "AbortSignal | null")] signal: Option<
            JsAbortSignal,
        >,
    ) -> Result<JsValue, JsValue> {
        let min_confirmations: u8 = from_js(min_confirmations, "minConfirmations")?;
        let quota: Option<u32> = from_js(quota, "quota")?;
        let online = from_js::<Option<Online>>(online, "Online object")?;
        let expiration_timestamp: u64 = from_js(expiration_timestamp_js, "expiration timestamp")?;
        let assignment: rgb_lib_wasm::Assignment = from_js(assignment, "assignment")?;
        let receive_amount_policy: rgb_lib_wasm::ReceiveAmountPolicy =
            from_js(receive_amount_policy, "receiveAmountPolicy")?;
        let transport_endpoints: Vec<String> =
            from_js(transport_endpoints_js, "transport endpoints")?;
        let encryption = parse_encryption(encryption)?;
        let mut wallet = self.inner.borrow_mut();
        let data = abortable(
            signal,
            wallet.witness_receive(
                online,
                asset_id,
                assignment,
                receive_amount_policy,
                expiration_timestamp,
                transport_endpoints,
                min_confirmations,
                encryption,
                quota,
                address,
            ),
        )
        .await?;
        to_js(&data)
    }

    /// Return a new Bitcoin address from the vanilla wallet, or always the first one when
    /// `addressReuseVanilla` is on.
    #[wasm_bindgen(js_name = "getAddress")]
    pub fn get_address(&self) -> Result<String, JsValue> {
        self.inner.borrow_mut().get_address().map_err(js_err)
    }

    /// Delete failed transfers. Returns true if any were deleted.
    #[wasm_bindgen(js_name = "deleteTransfers")]
    pub fn delete_transfers(
        &self,
        #[wasm_bindgen(
            js_name = "batchTransferIdx",
            unchecked_param_type = "number | null | undefined"
        )]
        batch_transfer_idx: JsValue,
        #[wasm_bindgen(js_name = "noAssetOnly")] no_asset_only: bool,
    ) -> Result<bool, JsValue> {
        let batch_transfer_idx = batch_idx_from_js(batch_transfer_idx)?;
        self.inner
            .borrow()
            .delete_transfers(batch_transfer_idx, no_asset_only)
            .map_err(js_err)
    }

    /// Go online: connect to an indexer. Takes the online options as a JS object and returns
    /// Online data as a JS object.
    #[wasm_bindgen(js_name = "goOnline", unchecked_return_type = "Online")]
    pub async fn go_online(
        &self,
        #[wasm_bindgen(js_name = "onlineOptions", unchecked_param_type = "OnlineOptions")]
        online_options: JsValue,
        signal: Option<JsAbortSignal>,
    ) -> Result<JsValue, JsValue> {
        let evm_chains = js_sys::Reflect::get(&online_options, &"evmChains".into())
            .unwrap_or(JsValue::UNDEFINED);
        if !online_options.is_object() || !evm_chains.is_instance_of::<js_sys::Map>() {
            return Err(arg_err(
                "Invalid OnlineOptions object: evmChains must be a Map".to_string(),
            ));
        }
        let online_options: OnlineOptions = from_js(online_options, "OnlineOptions object")?;
        let abort = JsAbort::new(signal)?;
        let mut wallet = self.inner.borrow_mut();
        let online = wallet
            .with_abort(JsAbort::signal(&abort), async move |w| {
                w.go_online(online_options).await
            })
            .await
            .map_err(js_err)?;
        to_js(&online)
    }

    /// Sync one keychain (`{keychain: "Colored" | {Vanilla: {lookback}}, strategy: "FullScan" |
    /// "FullSync" | "FastSync"}`). Call once per keychain to sync both.
    pub async fn sync(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online")] online: JsValue,
        #[wasm_bindgen(unchecked_param_type = "SyncOptions")] options: JsValue,
        signal: Option<JsAbortSignal>,
    ) -> Result<(), JsValue> {
        let online: Online = from_js(online, "Online object")?;
        let options: SyncOptions = from_js(options, "sync options")?;
        let abort = JsAbort::new(signal)?;
        let mut wallet = self.inner.borrow_mut();
        wallet
            .with_abort(JsAbort::signal(&abort), async move |w| {
                w.sync(online, options).await
            })
            .await
            .map_err(js_err)
    }

    /// Create UTXOs: begin, sign with the wallet keys and end. Returns the number of created UTXOs.
    /// If `exact` is true, create exactly the requested number of UTXOs, or fail with the
    /// insufficient-funds error and reserve nothing.
    #[wasm_bindgen(js_name = "createUtxos")]
    #[allow(clippy::too_many_arguments)]
    pub async fn create_utxos(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online")] online: JsValue,
        #[wasm_bindgen(js_name = "upTo")] up_to: bool,
        exact: bool,
        #[wasm_bindgen(unchecked_param_type = "number | null | undefined")] num: JsValue,
        #[wasm_bindgen(unchecked_param_type = "number | null | undefined")] size: JsValue,
        #[wasm_bindgen(js_name = "feeRate", unchecked_param_type = "bigint | number")]
        fee_rate: JsValue,
        #[wasm_bindgen(js_name = "skipSync")] skip_sync: bool,
        signal: Option<JsAbortSignal>,
    ) -> Result<u8, JsValue> {
        let num: Option<u8> = from_js(num, "num")?;
        let size: Option<u32> = from_js(size, "size")?;
        let fee_rate: u64 = from_js(fee_rate, "fee rate")?;
        let online: Online = from_js(online, "Online object")?;
        let mut wallet = self.inner.borrow_mut();
        abortable(
            signal,
            wallet.create_utxos(online, up_to, exact, num, size, fee_rate, skip_sync),
        )
        .await
    }

    /// Create UTXOs (begin): prepare a PSBT to create new UTXOs for RGB allocations.
    /// If `dryRun` is true, the wallet records no pending operation and reserves no inputs.
    /// It does not change its backup info. `createUtxosEnd` refuses the PSBT with `UnknownTransfer`.
    /// If `exact` is true, create exactly the requested number of UTXOs, or fail with the
    /// insufficient-funds error and reserve nothing.
    /// Returns the unsigned PSBT string.
    #[wasm_bindgen(js_name = "createUtxosBegin")]
    #[allow(clippy::too_many_arguments)]
    pub async fn create_utxos_begin(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online")] online: JsValue,
        #[wasm_bindgen(js_name = "upTo")] up_to: bool,
        exact: bool,
        #[wasm_bindgen(unchecked_param_type = "number | null | undefined")] num: JsValue,
        #[wasm_bindgen(unchecked_param_type = "number | null | undefined")] size: JsValue,
        #[wasm_bindgen(js_name = "feeRate", unchecked_param_type = "bigint | number")]
        fee_rate: JsValue,
        #[wasm_bindgen(js_name = "skipSync")] skip_sync: bool,
        #[wasm_bindgen(js_name = "dryRun")] dry_run: bool,
        signal: Option<JsAbortSignal>,
    ) -> Result<String, JsValue> {
        let num: Option<u8> = from_js(num, "num")?;
        let size: Option<u32> = from_js(size, "size")?;
        let fee_rate: u64 = from_js(fee_rate, "fee rate")?;
        let online: Online = from_js(online, "Online object")?;
        let abort = JsAbort::new(signal)?;
        let mut wallet = self.inner.borrow_mut();
        wallet
            .with_abort(JsAbort::signal(&abort), async move |w| {
                w.create_utxos_begin(
                    online, up_to, exact, num, size, fee_rate, skip_sync, dry_run,
                )
                .await
            })
            .await
            .map_err(js_err)
    }

    /// Create UTXOs (end): broadcast a signed PSBT to create new UTXOs.
    /// Returns the number of created UTXOs.
    #[wasm_bindgen(js_name = "createUtxosEnd")]
    pub async fn create_utxos_end(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online")] online: JsValue,
        #[wasm_bindgen(js_name = "signedPsbt")] signed_psbt: &str,
    ) -> Result<u8, JsValue> {
        let online: Online = from_js(online, "Online object")?;
        let mut wallet = self.inner.borrow_mut();
        wallet
            .create_utxos_end(online, signed_psbt.to_string())
            .await
            .map_err(js_err)
    }

    /// Send RGB assets: begin, sign with the wallet keys and end. Returns an OperationResult JS
    /// object.
    ///
    /// The arguments are read as in `sendBegin`.
    #[wasm_bindgen(js_name = "send", unchecked_return_type = "OperationResult")]
    #[allow(clippy::too_many_arguments)]
    pub async fn send(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online")] online: JsValue,
        #[wasm_bindgen(
            js_name = "recipientMap",
            unchecked_param_type = "Record<string, RecipientInput[]>"
        )]
        recipient_map_js: JsValue,
        donation: bool,
        #[wasm_bindgen(js_name = "feeRate", unchecked_param_type = "bigint | number")]
        fee_rate: JsValue,
        #[wasm_bindgen(js_name = "minConfirmations", unchecked_param_type = "number")]
        min_confirmations: JsValue,
        #[wasm_bindgen(
            js_name = "expirationTimestamp",
            unchecked_param_type = "bigint | number"
        )]
        expiration_timestamp_js: JsValue,
        #[wasm_bindgen(js_name = "senderTransportEndpoint")] sender_transport_endpoint: Option<
            String,
        >,
        signal: Option<JsAbortSignal>,
    ) -> Result<JsValue, JsValue> {
        let min_confirmations: u8 = from_js(min_confirmations, "minConfirmations")?;
        let fee_rate: u64 = from_js(fee_rate, "fee rate")?;
        let expiration_timestamp: u64 = from_js(expiration_timestamp_js, "expiration timestamp")?;
        let online: Online = from_js(online, "Online object")?;
        let recipient_map = recipient_map(recipient_map_js)?;
        let mut wallet = self.inner.borrow_mut();
        let result = abortable(
            signal,
            wallet.send(
                online,
                recipient_map,
                donation,
                fee_rate,
                min_confirmations,
                expiration_timestamp,
                sender_transport_endpoint,
            ),
        )
        .await?;
        to_js(&result)
    }

    /// Send RGB assets (begin): prepare a PSBT. Returns a SendBeginResult JS object
    /// `{ psbt, batchTransferIdx, details }`.
    ///
    /// `recipientMap` is a JS object mapping asset IDs to arrays of Recipient objects.
    /// `expirationTimestamp` is a UTC timestamp in seconds, as a BigInt or a safe-integer Number.
    /// `senderTransportEndpoint` is the sender's own proxy (e.g. `rpc://127.0.0.1:3000/json-rpc`),
    /// where the proxy recipients post their ACK. Only a recipient with transport endpoints needs
    /// it.
    /// A recipient with empty `transportEndpoints` is out-of-band: the wallet does not contact a
    /// proxy for it. Hand over its consignment (`getConsignment`) and record its ACK with
    /// `provideOutOfBandAck`. Temporarily, a send that is not a donation cannot mix proxy and
    /// out-of-band recipients.
    /// If `dryRun` is true, the wallet saves no transfer and reserves no input, and `sendEnd`
    /// refuses the PSBT with `UnknownTransfer`.
    ///
    /// If `donation` is true, `sendEnd` broadcasts the transaction as soon as it is ready, without
    /// an ACK from the recipients. If `donation` is false, all recipients must ACK the transfer
    /// before the broadcast.
    ///
    /// Warning: donation transfers are less safe than standard transfers because the Bitcoin
    /// transaction is broadcast without confirmation that the recipients have successfully received
    /// and validated the consignment. This may result in irreversible asset loss. Standard
    /// transfers (`donation` set to false) are recommended for general-purpose payments.
    #[wasm_bindgen(js_name = "sendBegin", unchecked_return_type = "SendBeginResult")]
    #[allow(clippy::too_many_arguments)]
    pub async fn send_begin(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online")] online: JsValue,
        #[wasm_bindgen(
            js_name = "recipientMap",
            unchecked_param_type = "Record<string, RecipientInput[]>"
        )]
        recipient_map_js: JsValue,
        donation: bool,
        #[wasm_bindgen(js_name = "feeRate", unchecked_param_type = "bigint | number")]
        fee_rate: JsValue,
        #[wasm_bindgen(js_name = "minConfirmations", unchecked_param_type = "number")]
        min_confirmations: JsValue,
        #[wasm_bindgen(
            js_name = "expirationTimestamp",
            unchecked_param_type = "bigint | number"
        )]
        expiration_timestamp_js: JsValue,
        #[wasm_bindgen(js_name = "senderTransportEndpoint")] sender_transport_endpoint: Option<
            String,
        >,
        #[wasm_bindgen(
            js_name = "lockTime",
            unchecked_param_type = "number | null | undefined"
        )]
        lock_time: JsValue,
        #[wasm_bindgen(js_name = "dryRun")] dry_run: bool,
        signal: Option<JsAbortSignal>,
    ) -> Result<JsValue, JsValue> {
        let min_confirmations: u8 = from_js(min_confirmations, "minConfirmations")?;
        let lock_time: Option<u32> = from_js(lock_time, "lockTime")?;
        let fee_rate: u64 = from_js(fee_rate, "fee rate")?;
        let expiration_timestamp: u64 = from_js(expiration_timestamp_js, "expiration timestamp")?;
        let online: Online = from_js(online, "Online object")?;
        let recipient_map = recipient_map(recipient_map_js)?;
        let abort = JsAbort::new(signal)?;
        let mut wallet = self.inner.borrow_mut();
        let result = wallet
            .with_abort(JsAbort::signal(&abort), async move |w| {
                w.send_begin(
                    online,
                    recipient_map,
                    donation,
                    fee_rate,
                    min_confirmations,
                    expiration_timestamp,
                    sender_transport_endpoint,
                    lock_time,
                    dry_run,
                )
                .await
            })
            .await
            .map_err(js_err)?;
        to_js(&result)
    }

    /// Send RGB assets (end): broadcast a signed PSBT. Returns an OperationResult JS object.
    /// After a post error in a non-donation send, the sender proxy can revoke the signed TX. A
    /// later call then throws `SendCancelled`, unless the send has failed since.
    /// A send that already ended or failed throws `CannotEndTransfer`.
    #[wasm_bindgen(js_name = "sendEnd", unchecked_return_type = "OperationResult")]
    pub async fn send_end(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online")] online: JsValue,
        #[wasm_bindgen(js_name = "signedPsbt")] signed_psbt: &str,
    ) -> Result<JsValue, JsValue> {
        let online: Online = from_js(online, "Online object")?;
        let mut wallet = self.inner.borrow_mut();
        let result = wallet
            .send_end(online, signed_psbt.to_string())
            .await
            .map_err(js_err)?;
        to_js(&result)
    }

    /// Send BTC: begin, sign with the wallet keys and end. Returns the txid string.
    #[wasm_bindgen(js_name = "sendBtc")]
    pub async fn send_btc(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online")] online: JsValue,
        address: &str,
        #[wasm_bindgen(unchecked_param_type = "bigint | number")] amount: JsValue,
        #[wasm_bindgen(js_name = "feeRate", unchecked_param_type = "bigint | number")]
        fee_rate: JsValue,
        #[wasm_bindgen(js_name = "skipSync")] skip_sync: bool,
        signal: Option<JsAbortSignal>,
    ) -> Result<String, JsValue> {
        let amount: u64 = from_js(amount, "amount")?;
        let fee_rate: u64 = from_js(fee_rate, "fee rate")?;
        let online: Online = from_js(online, "Online object")?;
        let mut wallet = self.inner.borrow_mut();
        abortable(
            signal,
            wallet.send_btc(online, address.to_string(), amount, fee_rate, skip_sync),
        )
        .await
    }

    /// Send BTC (begin): prepare a PSBT. Returns the unsigned PSBT string.
    /// If `dryRun` is true, the wallet records no pending operation and reserves no inputs.
    /// It does not change its backup info. `sendBtcEnd` refuses the PSBT with `UnknownTransfer`.
    #[wasm_bindgen(js_name = "sendBtcBegin")]
    #[allow(clippy::too_many_arguments)]
    pub async fn send_btc_begin(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online")] online: JsValue,
        address: &str,
        #[wasm_bindgen(unchecked_param_type = "bigint | number")] amount: JsValue,
        #[wasm_bindgen(js_name = "feeRate", unchecked_param_type = "bigint | number")]
        fee_rate: JsValue,
        #[wasm_bindgen(js_name = "skipSync")] skip_sync: bool,
        #[wasm_bindgen(js_name = "dryRun")] dry_run: bool,
        signal: Option<JsAbortSignal>,
    ) -> Result<String, JsValue> {
        let amount: u64 = from_js(amount, "amount")?;
        let fee_rate: u64 = from_js(fee_rate, "fee rate")?;
        let online: Online = from_js(online, "Online object")?;
        let abort = JsAbort::new(signal)?;
        let mut wallet = self.inner.borrow_mut();
        wallet
            .with_abort(JsAbort::signal(&abort), async move |w| {
                w.send_btc_begin(
                    online,
                    address.to_string(),
                    amount,
                    fee_rate,
                    skip_sync,
                    dry_run,
                )
                .await
            })
            .await
            .map_err(js_err)
    }

    /// Send BTC (end): broadcast a signed PSBT. Returns the txid string.
    #[wasm_bindgen(js_name = "sendBtcEnd")]
    pub async fn send_btc_end(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online")] online: JsValue,
        #[wasm_bindgen(js_name = "signedPsbt")] signed_psbt: &str,
    ) -> Result<String, JsValue> {
        let online: Online = from_js(online, "Online object")?;
        let mut wallet = self.inner.borrow_mut();
        wallet
            .send_btc_end(online, signed_psbt.to_string())
            .await
            .map_err(js_err)
    }

    /// Refresh pending transfers. Returns a `Map` from the batch transfer index to
    /// `{ updatedStatus, failure }`. `failure` is null or an error as the calls throw it.
    ///
    /// `filter` is a JS array of RefreshFilter objects (or empty array for all).
    #[wasm_bindgen(unchecked_return_type = "RefreshResult")]
    pub async fn refresh(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online")] online: JsValue,
        #[wasm_bindgen(js_name = "assetId")] asset_id: Option<String>,
        #[wasm_bindgen(unchecked_param_type = "RefreshFilter[]")] filter: JsValue,
        #[wasm_bindgen(js_name = "skipSync")] skip_sync: bool,
        signal: Option<JsAbortSignal>,
    ) -> Result<JsValue, JsValue> {
        let online: Online = from_js(online, "Online object")?;
        let filter: Vec<RefreshFilter> = from_js(filter, "filter")?;
        let abort = JsAbort::new(signal)?;
        let mut wallet = self.inner.borrow_mut();
        let result = wallet
            .with_abort(JsAbort::signal(&abort), async move |w| {
                w.refresh(online, asset_id, filter, skip_sync).await
            })
            .await
            .map_err(js_err)?;
        refresh_result_to_js(result)
    }

    /// Receive a transfer whose consignment was exchanged out-of-band. Returns a `Map` from the
    /// batch transfer index to `{ updatedStatus, failure }`, as `refresh` does.
    ///
    /// `consignment` is the consignment bytes the sender handed over. `media` holds the bytes of
    /// the media an unknown asset needs; each one matches an attachment by its SHA-256 digest.
    /// An attachment the wallet already has needs no bytes. A missing attachment fails the
    /// receive.
    #[wasm_bindgen(
        js_name = "provideOutOfBandConsignment",
        unchecked_return_type = "RefreshResult"
    )]
    pub async fn provide_out_of_band_consignment(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online")] online: JsValue,
        #[wasm_bindgen(unchecked_param_type = "Uint8Array")] consignment: Vec<u8>,
        media: Vec<js_sys::Uint8Array>,
        signal: Option<JsAbortSignal>,
    ) -> Result<JsValue, JsValue> {
        let online: Online = from_js(online, "Online object")?;
        let media = media.iter().map(|m| m.to_vec()).collect();
        let abort = JsAbort::new(signal)?;
        let mut wallet = self.inner.borrow_mut();
        let result = wallet
            .with_abort(JsAbort::signal(&abort), async move |w| {
                w.provide_out_of_band_consignment(online, &consignment, media)
                    .await
            })
            .await
            .map_err(js_err)?;
        refresh_result_to_js(result)
    }

    /// Record the ACK of an out-of-band recipient of an outgoing `WaitingCounterparty` transfer.
    /// Returns the OperationResult when this ACK completes the batch and broadcasts its TX, or
    /// null while other recipients still need to ACK. The call takes no abort signal.
    #[wasm_bindgen(
        js_name = "provideOutOfBandAck",
        unchecked_return_type = "OperationResult | null"
    )]
    pub async fn provide_out_of_band_ack(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online")] online: JsValue,
        #[wasm_bindgen(js_name = "recipientId")] recipient_id: String,
    ) -> Result<JsValue, JsValue> {
        let online: Online = from_js(online, "Online object")?;
        let mut wallet = self.inner.borrow_mut();
        let result = wallet
            .provide_out_of_band_ack(online, recipient_id)
            .await
            .map_err(js_err)?;
        to_js(&result)
    }

    /// Fail pending transfers. Returns true if any transfers were failed.
    #[wasm_bindgen(js_name = "failTransfers")]
    pub async fn fail_transfers(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online")] online: JsValue,
        #[wasm_bindgen(
            js_name = "batchTransferIdx",
            unchecked_param_type = "number | null | undefined"
        )]
        batch_transfer_idx: JsValue,
        #[wasm_bindgen(js_name = "noAssetOnly")] no_asset_only: bool,
        #[wasm_bindgen(js_name = "skipSync")] skip_sync: bool,
        signal: Option<JsAbortSignal>,
    ) -> Result<bool, JsValue> {
        let batch_transfer_idx = batch_idx_from_js(batch_transfer_idx)?;
        let online: Online = from_js(online, "Online object")?;
        let mut wallet = self.inner.borrow_mut();
        abortable(
            signal,
            wallet.fail_transfers(online, batch_transfer_idx, no_asset_only, skip_sync),
        )
        .await
    }

    /// Get fee estimation for a target number of blocks.
    #[wasm_bindgen(js_name = "getFeeEstimation")]
    pub async fn get_fee_estimation(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online")] online: JsValue,
        #[wasm_bindgen(unchecked_param_type = "number")] blocks: JsValue,
        signal: Option<JsAbortSignal>,
    ) -> Result<f64, JsValue> {
        let blocks: u16 = from_js(blocks, "blocks")?;
        let online: Online = from_js(online, "Online object")?;
        let wallet = self.inner.borrow();
        abortable(signal, wallet.get_fee_estimation(online, blocks)).await
    }

    /// Drain all wallet funds: begin, sign with the wallet keys and end. Returns the txid string.
    /// It spends the colored UTXOs too and destroys their assets.
    #[wasm_bindgen(js_name = "drainTo")]
    pub async fn drain_to(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online")] online: JsValue,
        address: &str,
        #[wasm_bindgen(js_name = "feeRate", unchecked_param_type = "bigint | number")]
        fee_rate: JsValue,
        signal: Option<JsAbortSignal>,
    ) -> Result<String, JsValue> {
        let fee_rate: u64 = from_js(fee_rate, "fee rate")?;
        let online: Online = from_js(online, "Online object")?;
        let mut wallet = self.inner.borrow_mut();
        abortable(
            signal,
            wallet.drain_to(online, address.to_string(), fee_rate),
        )
        .await
    }

    /// Drain all wallet funds (begin): prepare a PSBT. Returns the unsigned PSBT string.
    /// It spends the colored UTXOs too and destroys their assets.
    /// If `dryRun` is true, the wallet records no pending operation and reserves no inputs.
    /// It does not change its backup info. `drainToEnd` refuses the PSBT with `UnknownTransfer`.
    #[wasm_bindgen(js_name = "drainToBegin")]
    pub async fn drain_to_begin(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online")] online: JsValue,
        address: &str,
        #[wasm_bindgen(js_name = "feeRate", unchecked_param_type = "bigint | number")]
        fee_rate: JsValue,
        #[wasm_bindgen(js_name = "dryRun")] dry_run: bool,
        signal: Option<JsAbortSignal>,
    ) -> Result<String, JsValue> {
        let fee_rate: u64 = from_js(fee_rate, "fee rate")?;
        let online: Online = from_js(online, "Online object")?;
        let abort = JsAbort::new(signal)?;
        let mut wallet = self.inner.borrow_mut();
        wallet
            .with_abort(JsAbort::signal(&abort), async move |w| {
                w.drain_to_begin(online, address.to_string(), fee_rate, dry_run)
                    .await
            })
            .await
            .map_err(js_err)
    }

    /// Drain all wallet funds (end): broadcast a signed PSBT. Returns the txid string.
    #[wasm_bindgen(js_name = "drainToEnd")]
    pub async fn drain_to_end(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online")] online: JsValue,
        #[wasm_bindgen(js_name = "signedPsbt")] signed_psbt: &str,
    ) -> Result<String, JsValue> {
        let online: Online = from_js(online, "Online object")?;
        let mut wallet = self.inner.borrow_mut();
        wallet
            .drain_to_end(online, signed_psbt.to_string())
            .await
            .map_err(js_err)
    }

    /// Inflate an IFA asset: begin, sign with the wallet keys and end. Returns an OperationResult
    /// JS object.
    ///
    /// `inflationAmounts` is a JS array of u64 values.
    #[wasm_bindgen(js_name = "inflate", unchecked_return_type = "OperationResult")]
    pub async fn inflate(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online")] online: JsValue,
        #[wasm_bindgen(js_name = "assetId")] asset_id: &str,
        #[wasm_bindgen(
            js_name = "inflationAmounts",
            unchecked_param_type = "(bigint | number)[]"
        )]
        inflation_amounts_js: JsValue,
        #[wasm_bindgen(js_name = "feeRate", unchecked_param_type = "bigint | number")]
        fee_rate: JsValue,
        #[wasm_bindgen(js_name = "minConfirmations", unchecked_param_type = "number")]
        min_confirmations: JsValue,
        signal: Option<JsAbortSignal>,
    ) -> Result<JsValue, JsValue> {
        let min_confirmations: u8 = from_js(min_confirmations, "minConfirmations")?;
        let fee_rate: u64 = from_js(fee_rate, "fee rate")?;
        let online: Online = from_js(online, "Online object")?;
        let inflation_amounts: Vec<u64> = from_js(inflation_amounts_js, "inflation_amounts array")?;
        let mut wallet = self.inner.borrow_mut();
        let result = abortable(
            signal,
            wallet.inflate(
                online,
                asset_id.to_string(),
                inflation_amounts,
                fee_rate,
                min_confirmations,
            ),
        )
        .await?;
        to_js(&result)
    }

    /// Inflate an IFA asset (begin): prepare a PSBT. Returns an InflateBeginResult JS object
    /// `{ psbt, batchTransferIdx, details }`.
    /// If `dryRun` is true, the wallet saves no transfer and reserves no input, and `inflateEnd`
    /// refuses the PSBT with `UnknownTransfer`.
    ///
    /// `inflationAmounts` is a JS array of u64 values.
    #[allow(clippy::too_many_arguments)]
    #[wasm_bindgen(js_name = "inflateBegin", unchecked_return_type = "InflateBeginResult")]
    pub async fn inflate_begin(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online")] online: JsValue,
        #[wasm_bindgen(js_name = "assetId")] asset_id: &str,
        #[wasm_bindgen(
            js_name = "inflationAmounts",
            unchecked_param_type = "(bigint | number)[]"
        )]
        inflation_amounts_js: JsValue,
        #[wasm_bindgen(js_name = "feeRate", unchecked_param_type = "bigint | number")]
        fee_rate: JsValue,
        #[wasm_bindgen(js_name = "minConfirmations", unchecked_param_type = "number")]
        min_confirmations: JsValue,
        #[wasm_bindgen(js_name = "dryRun")] dry_run: bool,
        signal: Option<JsAbortSignal>,
    ) -> Result<JsValue, JsValue> {
        let min_confirmations: u8 = from_js(min_confirmations, "minConfirmations")?;
        let fee_rate: u64 = from_js(fee_rate, "fee rate")?;
        let online: Online = from_js(online, "Online object")?;
        let inflation_amounts: Vec<u64> = from_js(inflation_amounts_js, "inflation_amounts array")?;
        let abort = JsAbort::new(signal)?;
        let mut wallet = self.inner.borrow_mut();
        let result = wallet
            .with_abort(JsAbort::signal(&abort), async move |w| {
                w.inflate_begin(
                    online,
                    asset_id.to_string(),
                    inflation_amounts,
                    fee_rate,
                    min_confirmations,
                    dry_run,
                )
                .await
            })
            .await
            .map_err(js_err)?;
        to_js(&result)
    }

    /// Inflate an IFA asset (end): broadcast a signed PSBT. Returns an OperationResult JS object.
    #[wasm_bindgen(js_name = "inflateEnd", unchecked_return_type = "OperationResult")]
    pub async fn inflate_end(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online")] online: JsValue,
        #[wasm_bindgen(js_name = "signedPsbt")] signed_psbt: &str,
    ) -> Result<JsValue, JsValue> {
        let online: Online = from_js(online, "Online object")?;
        let mut wallet = self.inner.borrow_mut();
        let result = wallet
            .inflate_end(online, signed_psbt.to_string())
            .await
            .map_err(js_err)?;
        to_js(&result)
    }

    /// Burn RGB assets: begin, sign with the wallet keys and end. Returns an OperationResult JS
    /// object.
    ///
    /// `burnReason` is an optional hex-encoded 32-byte value.
    #[wasm_bindgen(js_name = "burn", unchecked_return_type = "OperationResult")]
    #[allow(clippy::too_many_arguments)]
    pub async fn burn(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online")] online: JsValue,
        #[wasm_bindgen(js_name = "assetId")] asset_id: &str,
        #[wasm_bindgen(unchecked_param_type = "bigint | number")] amount: JsValue,
        #[wasm_bindgen(js_name = "burnReason")] burn_reason: Option<String>,
        #[wasm_bindgen(js_name = "feeRate", unchecked_param_type = "bigint | number")]
        fee_rate: JsValue,
        #[wasm_bindgen(js_name = "minConfirmations", unchecked_param_type = "number")]
        min_confirmations: JsValue,
        signal: Option<JsAbortSignal>,
    ) -> Result<JsValue, JsValue> {
        let min_confirmations: u8 = from_js(min_confirmations, "minConfirmations")?;
        let amount: u64 = from_js(amount, "amount")?;
        let fee_rate: u64 = from_js(fee_rate, "fee rate")?;
        let online: Online = from_js(online, "Online object")?;
        let mut wallet = self.inner.borrow_mut();
        let result = abortable(
            signal,
            wallet.burn(
                online,
                asset_id.to_string(),
                amount,
                burn_reason,
                fee_rate,
                min_confirmations,
            ),
        )
        .await?;
        to_js(&result)
    }

    /// Burn RGB assets (begin): prepare a PSBT. Returns a BurnBeginResult JS object.
    /// If `dryRun` is true, the wallet saves no transfer and reserves no input, and `burnEnd`
    /// refuses the PSBT with `UnknownTransfer`.
    #[allow(clippy::too_many_arguments)]
    #[wasm_bindgen(js_name = "burnBegin", unchecked_return_type = "BurnBeginResult")]
    pub async fn burn_begin(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online")] online: JsValue,
        #[wasm_bindgen(js_name = "assetId")] asset_id: &str,
        #[wasm_bindgen(unchecked_param_type = "bigint | number")] amount: JsValue,
        #[wasm_bindgen(js_name = "burnReason")] burn_reason: Option<String>,
        #[wasm_bindgen(js_name = "feeRate", unchecked_param_type = "bigint | number")]
        fee_rate: JsValue,
        #[wasm_bindgen(js_name = "minConfirmations", unchecked_param_type = "number")]
        min_confirmations: JsValue,
        #[wasm_bindgen(js_name = "dryRun")] dry_run: bool,
        signal: Option<JsAbortSignal>,
    ) -> Result<JsValue, JsValue> {
        let min_confirmations: u8 = from_js(min_confirmations, "minConfirmations")?;
        let amount: u64 = from_js(amount, "amount")?;
        let fee_rate: u64 = from_js(fee_rate, "fee rate")?;
        let online: Online = from_js(online, "Online object")?;
        let abort = JsAbort::new(signal)?;
        let mut wallet = self.inner.borrow_mut();
        let result = wallet
            .with_abort(JsAbort::signal(&abort), async move |w| {
                w.burn_begin(
                    online,
                    asset_id.to_string(),
                    amount,
                    burn_reason,
                    fee_rate,
                    min_confirmations,
                    dry_run,
                )
                .await
            })
            .await
            .map_err(js_err)?;
        to_js(&result)
    }

    /// Burn RGB assets (end): broadcast a signed PSBT. Returns an OperationResult JS object.
    #[wasm_bindgen(js_name = "burnEnd", unchecked_return_type = "OperationResult")]
    pub async fn burn_end(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online")] online: JsValue,
        #[wasm_bindgen(js_name = "signedPsbt")] signed_psbt: &str,
    ) -> Result<JsValue, JsValue> {
        let online: Online = from_js(online, "Online object")?;
        let mut wallet = self.inner.borrow_mut();
        let result = wallet
            .burn_end(online, signed_psbt.to_string())
            .await
            .map_err(js_err)?;
        to_js(&result)
    }

    /// Return the consignment of a transfer: Uint8Array | null.
    #[wasm_bindgen(
        js_name = "getConsignment",
        unchecked_return_type = "Uint8Array | null"
    )]
    pub fn get_consignment(
        &self,
        #[wasm_bindgen(js_name = "transferIdx", unchecked_param_type = "number")]
        transfer_idx: JsValue,
    ) -> Result<JsValue, JsValue> {
        let transfer_idx: i32 = from_js(transfer_idx, "transferIdx")?;
        let bytes = self
            .inner
            .borrow()
            .get_consignment(transfer_idx)
            .map_err(js_err)?;
        Ok(bytes.map_or(JsValue::NULL, |b| js_sys::Uint8Array::from(&b[..]).into()))
    }

    /// Link an IFA or BFA asset to another contract: begin, sign with the wallet keys and end.
    /// Returns an OperationResult JS object.
    #[wasm_bindgen(js_name = "link", unchecked_return_type = "OperationResult")]
    #[allow(clippy::too_many_arguments)]
    pub async fn link(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online")] online: JsValue,
        #[wasm_bindgen(js_name = "assetId")] asset_id: &str,
        #[wasm_bindgen(js_name = "linkedToContract")] linked_to_contract: &str,
        #[wasm_bindgen(js_name = "feeRate", unchecked_param_type = "bigint | number")]
        fee_rate: JsValue,
        #[wasm_bindgen(js_name = "minConfirmations", unchecked_param_type = "number")]
        min_confirmations: JsValue,
        #[wasm_bindgen(js_name = "skipContractChecks")] skip_contract_checks: bool,
        signal: Option<JsAbortSignal>,
    ) -> Result<JsValue, JsValue> {
        let min_confirmations: u8 = from_js(min_confirmations, "minConfirmations")?;
        let fee_rate: u64 = from_js(fee_rate, "fee rate")?;
        let online: Online = from_js(online, "Online object")?;
        let mut wallet = self.inner.borrow_mut();
        let result = abortable(
            signal,
            wallet.link(
                online,
                asset_id.to_string(),
                linked_to_contract.to_string(),
                fee_rate,
                min_confirmations,
                skip_contract_checks,
            ),
        )
        .await?;
        to_js(&result)
    }

    /// Link an IFA or BFA asset to another contract (begin): prepare a PSBT. Returns a
    /// LinkBeginResult JS object.
    /// If `dryRun` is true, the wallet saves no transfer and reserves no input, and `linkEnd`
    /// refuses the PSBT with `UnknownTransfer`.
    #[wasm_bindgen(js_name = "linkBegin", unchecked_return_type = "LinkBeginResult")]
    #[allow(clippy::too_many_arguments)]
    pub async fn link_begin(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online")] online: JsValue,
        #[wasm_bindgen(js_name = "assetId")] asset_id: &str,
        #[wasm_bindgen(js_name = "linkedToContract")] linked_to_contract: &str,
        #[wasm_bindgen(js_name = "feeRate", unchecked_param_type = "bigint | number")]
        fee_rate: JsValue,
        #[wasm_bindgen(js_name = "minConfirmations", unchecked_param_type = "number")]
        min_confirmations: JsValue,
        #[wasm_bindgen(js_name = "skipContractChecks")] skip_contract_checks: bool,
        #[wasm_bindgen(js_name = "dryRun")] dry_run: bool,
        signal: Option<JsAbortSignal>,
    ) -> Result<JsValue, JsValue> {
        let min_confirmations: u8 = from_js(min_confirmations, "minConfirmations")?;
        let fee_rate: u64 = from_js(fee_rate, "fee rate")?;
        let online: Online = from_js(online, "Online object")?;
        let abort = JsAbort::new(signal)?;
        let mut wallet = self.inner.borrow_mut();
        let result = wallet
            .with_abort(JsAbort::signal(&abort), async move |w| {
                w.link_begin(
                    online,
                    asset_id.to_string(),
                    linked_to_contract.to_string(),
                    fee_rate,
                    min_confirmations,
                    skip_contract_checks,
                    dry_run,
                )
                .await
            })
            .await
            .map_err(js_err)?;
        to_js(&result)
    }

    /// Link an IFA or BFA asset to another contract (end): broadcast a signed PSBT. Returns an
    /// OperationResult JS object.
    #[wasm_bindgen(js_name = "linkEnd", unchecked_return_type = "OperationResult")]
    pub async fn link_end(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online")] online: JsValue,
        #[wasm_bindgen(js_name = "signedPsbt")] signed_psbt: &str,
    ) -> Result<JsValue, JsValue> {
        let online: Online = from_js(online, "Online object")?;
        let mut wallet = self.inner.borrow_mut();
        let result = wallet
            .link_end(online, signed_psbt.to_string())
            .await
            .map_err(js_err)?;
        to_js(&result)
    }

    /// Begin a BFA mint. Returns a MintBeginResult object.
    #[wasm_bindgen(js_name = "mintBegin", unchecked_return_type = "MintBeginResult")]
    #[allow(clippy::too_many_arguments)]
    pub async fn mint_begin(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online")] online: JsValue,
        #[wasm_bindgen(js_name = "assetId")] asset_id: &str,
        #[wasm_bindgen(unchecked_param_type = "RecipientInput")] recipient: JsValue,
        #[wasm_bindgen(js_name = "beforeBlock", unchecked_param_type = "bigint | number")]
        before_block: JsValue,
        #[wasm_bindgen(js_name = "feeRate", unchecked_param_type = "bigint | number")]
        fee_rate: JsValue,
        #[wasm_bindgen(js_name = "minConfirmations", unchecked_param_type = "number")]
        min_confirmations: JsValue,
        #[wasm_bindgen(js_name = "senderTransportEndpoint")] sender_transport_endpoint: &str,
        signal: Option<JsAbortSignal>,
    ) -> Result<JsValue, JsValue> {
        let min_confirmations: u8 = from_js(min_confirmations, "minConfirmations")?;
        let before_block: u64 = from_js(before_block, "before block")?;
        let fee_rate: u64 = from_js(fee_rate, "fee rate")?;
        let online: Online = from_js(online, "Online object")?;
        let recipient: Recipient = from_js::<RecipientInput>(recipient, "Recipient object")?.into();
        let abort = JsAbort::new(signal)?;
        let mut wallet = self.inner.borrow_mut();
        let result = wallet
            .with_abort(JsAbort::signal(&abort), async move |w| {
                w.mint_begin(
                    online,
                    asset_id.to_string(),
                    recipient,
                    before_block,
                    fee_rate,
                    min_confirmations,
                    sender_transport_endpoint.to_string(),
                )
                .await
            })
            .await
            .map_err(js_err)?;
        to_js(&result)
    }

    /// Complete a BFA mint. Returns an OperationResult object.
    #[wasm_bindgen(js_name = "mintEnd", unchecked_return_type = "OperationResult")]
    pub async fn mint_end(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Online")] online: JsValue,
        #[wasm_bindgen(js_name = "signedPsbt")] signed_psbt: &str,
    ) -> Result<JsValue, JsValue> {
        let online: Online = from_js(online, "Online object")?;
        let mut wallet = self.inner.borrow_mut();
        let result = wallet
            .mint_end(online, signed_psbt.to_string())
            .await
            .map_err(js_err)?;
        to_js(&result)
    }

    /// Return the checked mints received on a recipient ID as an array of ReceivedMint objects.
    /// The array has one item per transfer and can be empty.
    #[wasm_bindgen(js_name = "getReceivedMint", unchecked_return_type = "ReceivedMint[]")]
    pub fn get_received_mint(
        &self,
        #[wasm_bindgen(js_name = "recipientId")] recipient_id: &str,
    ) -> Result<JsValue, JsValue> {
        let received_mints = self
            .inner
            .borrow()
            .get_received_mint(recipient_id.to_string())
            .map_err(js_err)?;
        to_js(&received_mints)
    }

    /// Create an encrypted backup of the wallet state. Returns backup bytes as Uint8Array.
    pub fn backup(&self, password: &str) -> Result<Vec<u8>, JsValue> {
        self.inner.borrow().backup(password).map_err(js_err)
    }

    /// Check if the wallet needs a backup. Returns true if modified since last backup.
    #[wasm_bindgen(js_name = "backupInfo")]
    pub fn backup_info(&self) -> Result<bool, JsValue> {
        self.inner.borrow().backup_info().map_err(js_err)
    }

    /// Configure VSS (cloud) backup for this wallet.
    ///
    /// `serverUrl` is `https`, or `http` on a loopback host.
    /// `signingKey` signs the requests and `encryptionKey` encrypts the backup. Each one is a
    /// 32-byte secret key as a `Uint8Array`. Derive them independently: with equal keys, each
    /// backup call fails.
    ///
    /// **Security note:** The call copies the keys into wasm memory. Zero the arrays after the call.
    #[wasm_bindgen(js_name = "configureVssBackup")]
    pub fn configure_vss_backup(
        &self,
        #[wasm_bindgen(js_name = "serverUrl")] server_url: &str,
        #[wasm_bindgen(js_name = "storeId")] store_id: &str,
        #[wasm_bindgen(js_name = "signingKey", unchecked_param_type = "Uint8Array")]
        signing_key: &[u8],
        #[wasm_bindgen(js_name = "encryptionKey", unchecked_param_type = "Uint8Array")]
        encryption_key: &[u8],
    ) -> Result<(), JsValue> {
        let signing_key = parse_key(signing_key)?;
        let encryption_key = parse_key(encryption_key)?;
        let config = rgb_lib_wasm::wallet::vss::VssBackupConfig::new(
            server_url.to_string(),
            store_id.to_string(),
            signing_key,
            encryption_key,
        );
        self.inner.borrow_mut().configure_vss_backup(&config);
        Ok(())
    }

    /// Configure an app backup store (see the `BackupStore` TypeScript interface).
    ///
    /// `storeId` names the store on this device. Use another `storeId` for another store.
    /// `encryptionKey` is the 32-byte encryption key as a `Uint8Array`.
    /// The store receives only encrypted data.
    /// The library checks versioned writes on the first call and refuses a store that fails.
    /// A store written to lie on purpose can pass this check.
    ///
    /// **Security note:** The call copies the key into wasm memory. Zero the array after the call.
    #[wasm_bindgen(js_name = "configureBackupStore")]
    pub fn configure_backup_store(
        &self,
        store: JsBackupStore,
        #[wasm_bindgen(js_name = "storeId")] store_id: &str,
        #[wasm_bindgen(js_name = "encryptionKey", unchecked_param_type = "Uint8Array")]
        encryption_key: &[u8],
    ) -> Result<(), JsValue> {
        let key = parse_key(encryption_key)?;
        let store =
            rgb_lib_wasm::wallet::backup_store::JsKvStore::new(store.into()).map_err(js_err)?;
        self.inner
            .borrow_mut()
            .configure_backup_store(Box::new(store), store_id, key);
        Ok(())
    }

    /// Disable the configured backup store (VSS or the app's).
    #[wasm_bindgen(js_name = "disableBackupStore")]
    pub fn disable_backup_store(&self) {
        self.inner.borrow_mut().disable_backup_store();
    }

    /// Upload an encrypted backup to the configured backup store (VSS or the app's).
    /// Returns the store version.
    /// The upload stops on `signal` only before it starts.
    #[wasm_bindgen(js_name = "backupToStore", unchecked_return_type = "bigint")]
    pub async fn backup_to_store(&self, signal: Option<JsAbortSignal>) -> Result<JsValue, JsValue> {
        let wallet = self.inner.borrow();
        let version = abortable(signal, wallet.backup_to_store()).await?;
        Ok(JsValue::from(version))
    }

    /// Upload a backup when the wallet has changes not yet backed up or an upload that did not finish.
    /// Returns the server version, or null when no upload is needed.
    #[wasm_bindgen(
        js_name = "ensureInitialBackup",
        unchecked_return_type = "bigint | null"
    )]
    pub async fn ensure_initial_backup(
        &self,
        signal: Option<JsAbortSignal>,
    ) -> Result<JsValue, JsValue> {
        let wallet = self.inner.borrow();
        let version = abortable(signal, wallet.ensure_initial_backup()).await?;
        Ok(version.map_or(JsValue::NULL, JsValue::from))
    }

    /// Download and restore wallet state from the configured backup store (VSS or the app's).
    /// The restore stops on `signal` only before it applies the backup.
    #[wasm_bindgen(js_name = "restoreFromStore")]
    pub async fn restore_from_store(&self, signal: Option<JsAbortSignal>) -> Result<(), JsValue> {
        let mut wallet = self.inner.borrow_mut();
        abortable(signal, wallet.restore_from_store()).await
    }

    /// Query the status of the configured backup store (VSS or the app's).
    #[wasm_bindgen(js_name = "backupStoreInfo", unchecked_return_type = "BackupStoreInfo")]
    pub async fn backup_store_info(
        &self,
        signal: Option<JsAbortSignal>,
    ) -> Result<JsValue, JsValue> {
        let wallet = self.inner.borrow();
        let info = abortable(signal, wallet.backup_store_info()).await?;
        let js = to_js(&info)?;
        let last_backup_error = info.last_backup_error.map_or(JsValue::NULL, js_err);
        js_sys::Reflect::set(&js, &"lastBackupError".into(), &last_backup_error)?;
        Ok(js)
    }
}

/// An RGB invoice parsed from a string. Exposes structured invoice data to JavaScript.
#[wasm_bindgen(js_name = "Invoice")]
pub struct WasmInvoice {
    inner: rgb_lib_wasm::wallet::Invoice,
}

#[wasm_bindgen(js_class = "Invoice")]
impl WasmInvoice {
    /// Parse an RGB invoice string. Throws if the string is not a valid RGB invoice.
    #[wasm_bindgen(constructor)]
    pub fn new(
        #[wasm_bindgen(js_name = "invoiceString")] invoice_string: &str,
    ) -> Result<WasmInvoice, JsValue> {
        let invoice =
            rgb_lib_wasm::wallet::Invoice::new(invoice_string.to_string()).map_err(js_err)?;
        Ok(WasmInvoice { inner: invoice })
    }

    /// Return the parsed invoice data as a JS object.
    #[wasm_bindgen(js_name = "invoiceData", unchecked_return_type = "InvoiceData")]
    pub fn invoice_data(&self) -> Result<JsValue, JsValue> {
        to_js(&self.inner.invoice_data())
    }

    /// Return the original invoice string.
    #[wasm_bindgen(js_name = "invoiceString")]
    pub fn invoice_string(&self) -> String {
        self.inner.invoice_string()
    }
}

/// The network and type of a recipient ID.
#[wasm_bindgen(js_name = "RecipientInfo")]
pub struct WasmRecipientInfo {
    inner: rgb_lib_wasm::wallet::RecipientInfo,
}

#[wasm_bindgen(js_class = "RecipientInfo")]
impl WasmRecipientInfo {
    /// Parse a recipient ID. Throws if it is not valid.
    #[wasm_bindgen(constructor)]
    pub fn new(
        #[wasm_bindgen(js_name = "recipientId")] recipient_id: &str,
    ) -> Result<WasmRecipientInfo, JsValue> {
        let inner =
            rgb_lib_wasm::wallet::RecipientInfo::new(recipient_id.to_string()).map_err(js_err)?;
        Ok(WasmRecipientInfo { inner })
    }

    /// Return the BitcoinNetwork name.
    #[wasm_bindgen(unchecked_return_type = "BitcoinNetwork")]
    pub fn network(&self) -> Result<JsValue, JsValue> {
        to_js(&self.inner.network)
    }

    /// Return the RecipientType name.
    #[wasm_bindgen(js_name = "recipientType", unchecked_return_type = "RecipientType")]
    pub fn recipient_type(&self) -> Result<JsValue, JsValue> {
        to_js(&self.inner.recipient_type)
    }
}

/// A transport endpoint.
#[wasm_bindgen(js_name = "TransportEndpoint")]
pub struct WasmTransportEndpoint {
    inner: rgb_lib_wasm::wallet::TransportEndpoint,
}

#[wasm_bindgen(js_class = "TransportEndpoint")]
impl WasmTransportEndpoint {
    /// Parse a transport endpoint string. Throws if it is not valid.
    #[wasm_bindgen(constructor)]
    pub fn new(
        #[wasm_bindgen(js_name = "transportEndpoint")] transport_endpoint: &str,
    ) -> Result<WasmTransportEndpoint, JsValue> {
        let inner = rgb_lib_wasm::wallet::TransportEndpoint::new(transport_endpoint.to_string())
            .map_err(js_err)?;
        Ok(WasmTransportEndpoint { inner })
    }

    /// Return the TransportType name.
    #[wasm_bindgen(js_name = "transportType", unchecked_return_type = "TransportType")]
    pub fn transport_type(&self) -> Result<JsValue, JsValue> {
        to_js(&self.inner.transport_type())
    }
}

/// A Bitcoin address checked against a network.
#[wasm_bindgen(js_name = "Address")]
pub struct WasmAddress {}

#[wasm_bindgen(js_class = "Address")]
impl WasmAddress {
    /// Parse an address of `bitcoinNetwork`. Throws if it is not valid for that network.
    #[wasm_bindgen(constructor)]
    pub fn new(
        #[wasm_bindgen(js_name = "addressString")] address_string: &str,
        #[wasm_bindgen(js_name = "bitcoinNetwork", unchecked_param_type = "BitcoinNetwork")]
        bitcoin_network: &str,
    ) -> Result<WasmAddress, JsValue> {
        let network = js_to_network(bitcoin_network)?;
        rgb_lib_wasm::wallet::Address::new(address_string.to_string(), network).map_err(js_err)?;
        Ok(WasmAddress {})
    }
}

/// Check whether the provided URL points to a valid RGB proxy server.
#[wasm_bindgen(js_name = "checkProxyUrl")]
pub async fn check_proxy_url(
    #[wasm_bindgen(js_name = "proxyUrl")] proxy_url: &str,
    signal: Option<JsAbortSignal>,
) -> Result<(), JsValue> {
    abortable(
        signal,
        rgb_lib_wasm::wallet::rust_only::check_proxy_url(proxy_url),
    )
    .await
}

/// Check that the URL points to a valid indexer for the network. Return its protocol.
#[wasm_bindgen(js_name = "checkIndexerUrl", unchecked_return_type = "IndexerProtocol")]
pub async fn check_indexer_url(
    #[wasm_bindgen(js_name = "indexerUrl")] indexer_url: &str,
    #[wasm_bindgen(js_name = "bitcoinNetwork", unchecked_param_type = "BitcoinNetwork")]
    network: &str,
    signal: Option<JsAbortSignal>,
) -> Result<JsValue, JsValue> {
    let bitcoin_network = js_to_network(network)?;
    let protocol = abortable(
        signal,
        rgb_lib_wasm::wallet::check_indexer_url(indexer_url, bitcoin_network),
    )
    .await?;
    to_js(&protocol)
}

/// Fill in the SPV proofs a transfer consignment misses, from an esplora indexer.
/// `indexerConfig` is `{ Esplora: { url } }`.
/// Returns { withoutProof: [{ txid, details }], rewritten, consignment: Uint8Array | null }.
#[wasm_bindgen(js_name = "fillSpvProofs", unchecked_return_type = "SpvProofFill")]
pub async fn fill_spv_proofs(
    #[wasm_bindgen(js_name = "consignmentBytes", unchecked_param_type = "Uint8Array")]
    consignment_bytes: &[u8],
    #[wasm_bindgen(js_name = "indexerConfig", unchecked_param_type = "IndexerConfig")]
    indexer_config: JsValue,
    signal: Option<JsAbortSignal>,
) -> Result<JsValue, JsValue> {
    let indexer_config: rgb_lib_wasm::no_wallet::IndexerConfig =
        from_js(indexer_config, "IndexerConfig object")?;
    let (fill, bytes) = abortable(
        signal,
        rgb_lib_wasm::no_wallet::fill_spv_proofs(consignment_bytes, &indexer_config),
    )
    .await?;
    let obj = to_js(&fill)?;
    let consignment = bytes.map_or(JsValue::NULL, |b| js_sys::Uint8Array::from(&b[..]).into());
    js_sys::Reflect::set(&obj, &"consignment".into(), &consignment)?;
    Ok(obj)
}

/// Validate a consignment without a wallet, as rgb-lib does.
/// `evmRpcUrls` maps an EVM chain ID to its RPC URL.
/// `options.inspect` takes a bundle filter, as `inspectConsignment` does; the result then has the inspection.
#[wasm_bindgen(
    js_name = "validateConsignment",
    unchecked_return_type = "ConsignmentValidation"
)]
pub async fn validate_consignment(
    #[wasm_bindgen(js_name = "consignmentBytes", unchecked_param_type = "Uint8Array")]
    consignment_bytes: &[u8],
    #[wasm_bindgen(js_name = "indexerConfig", unchecked_param_type = "IndexerConfig")]
    indexer_config: JsValue,
    #[wasm_bindgen(
        js_name = "evmRpcUrls",
        unchecked_param_type = "Map<bigint | number, string>"
    )]
    evm_rpc_urls: JsValue,
    #[wasm_bindgen(js_name = "minConfirmations", unchecked_param_type = "number | null")]
    min_confirmations: JsValue,
    #[wasm_bindgen(unchecked_param_type = "ValidationOptions")] options: JsValue,
    signal: Option<JsAbortSignal>,
) -> Result<JsValue, JsValue> {
    if !evm_rpc_urls.is_instance_of::<js_sys::Map>() {
        return Err(arg_err("Invalid evmRpcUrls: it must be a Map".to_string()));
    }
    let indexer_config: rgb_lib_wasm::no_wallet::IndexerConfig =
        from_js(indexer_config, "IndexerConfig object")?;
    let evm_rpc_urls: HashMap<u64, String> = from_js(evm_rpc_urls, "evmRpcUrls")?;
    let options: rgb_lib_wasm::no_wallet::ValidationOptions =
        from_js(options, "ValidationOptions object")?;
    let min_confirmations: Option<u8> = from_js(min_confirmations, "minConfirmations")?;
    let validation = abortable(
        signal,
        rgb_lib_wasm::no_wallet::validate_consignment(
            consignment_bytes,
            &indexer_config,
            &evm_rpc_urls,
            min_confirmations,
            &options,
        ),
    )
    .await?;
    let js = to_js(&validation)?;
    if let Some(inspection) = &validation.inspection {
        set_close_methods(
            &js_sys::Reflect::get(&js, &"inspection".into())?,
            &inspection.witnesses,
        )?;
    }
    Ok(js)
}

/// Inspect an RGB consignment (raw bytes) without a wallet.
///
/// The bundle filter is `"All"`, `"Terminals"` or `{ Witness: "<txid>" }`.
#[wasm_bindgen(
    js_name = "inspectConsignment",
    unchecked_return_type = "ConsignmentInspection"
)]
pub fn inspect_consignment(
    #[wasm_bindgen(js_name = "consignmentBytes", unchecked_param_type = "Uint8Array")]
    consignment_bytes: &[u8],
    #[wasm_bindgen(js_name = "bundleFilter", unchecked_param_type = "BundleFilter")] bundle_filter: JsValue,
) -> Result<JsValue, JsValue> {
    let bundle_filter: rgb_lib_wasm::no_wallet::BundleFilter =
        from_js(bundle_filter, "bundle filter")?;
    let inspection = rgb_lib_wasm::no_wallet::inspect_consignment(consignment_bytes, bundle_filter)
        .map_err(js_err)?;
    let js = to_js(&inspection)?;
    set_close_methods(&js, &inspection.witnesses)?;
    Ok(js)
}

/// Inspect a PSBT and the fascia of its RGB operation without a wallet.
///
/// `maxFasciaSize` (a BigInt or a safe-integer Number) limits the fascia size in bytes.
/// `maxBundles` (number) limits the bundle count.
/// `assetSchemas` maps asset IDs to schemas, or is `null`. Only the structure of the transitions
/// of the assets in the map is checked; each operation reports its `checkedSchema`.
#[wasm_bindgen(js_name = "inspectFascia", unchecked_return_type = "RgbInspection")]
pub fn inspect_fascia(
    psbt: &str,
    #[wasm_bindgen(unchecked_param_type = "Uint8Array")] fascia: &[u8],
    #[wasm_bindgen(unchecked_param_type = "bigint | number | null")] entropy: JsValue,
    #[wasm_bindgen(js_name = "maxFasciaSize", unchecked_param_type = "bigint | number")]
    max_fascia_size: JsValue,
    #[wasm_bindgen(js_name = "maxBundles", unchecked_param_type = "number")] max_bundles: JsValue,
    #[wasm_bindgen(js_name = "bitcoinNetwork", unchecked_param_type = "BitcoinNetwork")]
    network: &str,
    #[wasm_bindgen(
        js_name = "assetSchemas",
        unchecked_param_type = "Record<string, AssetSchema> | null"
    )]
    asset_schemas: JsValue,
) -> Result<JsValue, JsValue> {
    let max_bundles: u32 = from_js(max_bundles, "maxBundles")?;
    let entropy: Option<u64> = from_js(entropy, "entropy")?;
    let max_fascia_size: u64 = from_js(max_fascia_size, "max fascia size")?;
    let asset_schemas: Option<HashMap<String, rgb_lib_wasm::AssetSchema>> =
        from_js(asset_schemas, "asset schemas")?;
    let bitcoin_network = js_to_network(network)?;
    let inspection = rgb_lib_wasm::no_wallet::inspect_fascia(
        psbt.to_string(),
        fascia,
        entropy,
        max_fascia_size,
        max_bundles,
        bitcoin_network,
        asset_schemas,
    )
    .map_err(js_err)?;
    let js = to_js(&inspection)?;
    set_close_method(&js, &inspection.close_method)?;
    Ok(js)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn convert(json: &str) -> rgb_lib_wasm::bdk_wallet::SignOptions {
        serde_json::from_str::<SignOptions>(json).unwrap().into()
    }

    #[test]
    fn sign_options_conversion() {
        let d = rgb_lib_wasm::bdk_wallet::SignOptions::default();
        let o = convert("{}");
        assert_eq!(o.trust_witness_utxo, d.trust_witness_utxo);
        assert_eq!(o.assume_height, d.assume_height);
        assert_eq!(o.allow_all_sighashes, d.allow_all_sighashes);
        assert_eq!(o.try_finalize, d.try_finalize);
        assert_eq!(o.sign_with_tap_internal_key, d.sign_with_tap_internal_key);
        assert_eq!(o.allow_grinding, d.allow_grinding);

        let o = convert(
            r#"{"trustWitnessUtxo":true,"assumeHeight":7,"allowAllSighashes":true,
            "tryFinalize":false,"signWithTapInternalKey":false,"allowGrinding":false}"#,
        );
        assert!(o.trust_witness_utxo);
        assert_eq!(o.assume_height, Some(7));
        assert!(o.allow_all_sighashes);
        assert!(!o.try_finalize);
        assert!(!o.sign_with_tap_internal_key);
        assert!(!o.allow_grinding);
    }
}
