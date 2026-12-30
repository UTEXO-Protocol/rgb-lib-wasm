//! Backup store: the key-value interface that the wallet backup goes through.

use std::future::Future;
use std::pin::Pin;

use bdk_wallet::bitcoin::secp256k1::SecretKey;
use js_sys::{Array, Function, JsString, Promise, Reflect, Uint8Array};
use serde::{Deserialize, Serialize};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;

use vss_client_lib::{MAX_BLOB_LEN, MAX_KEY_LEN, MAX_LIST_KEYS, MAX_VERSION};

pub use vss_client_lib::StoredValue;

use crate::{BitcoinNetwork, Error};

/// Info returned by `backup_store_info()`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "camel_case", serde(rename_all = "camelCase"))]
pub struct BackupStoreInfo {
    /// Whether the store holds a backup
    pub backup_exists: bool,
    /// Version of the stored backup
    pub server_version: Option<i64>,
    /// Whether the wallet has changes not yet backed up, or an upload that did not finish
    pub backup_required: bool,
    /// Error of the most recent failed backup upload, cleared on success
    pub last_backup_error: Option<Error>,
}

/// Return the key of a wallet backup. It holds the fingerprint and the network, no secret and no xpub.
pub(crate) fn backup_key(master_fingerprint: &str, bitcoin_network: BitcoinNetwork) -> String {
    vss_client_lib::backup::backup_key(master_fingerprint, &bitcoin_network.to_string())
}

/// The future that a [`KvStore`] method returns.
pub type StoreFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, Error>> + 'a>>;

/// A versioned key-value store for the wallet backup.
///
/// - A version is a safe integer of 1 or more.
/// - `read` returns `None` when the key is absent.
/// - `write` without an expected version creates the key. It fails with
///   [`Error::BackupStoreVersionConflict`] when the key exists.
/// - `write` with an expected version writes only when the stored version is equal to it.
///   Otherwise it fails with [`Error::BackupStoreVersionConflict`], also when the key is absent.
/// - `write` returns the new version: greater than the expected one, or 1 or more for a create.
/// - `remove` with a version removes only that version. It fails with
///   [`Error::BackupStoreVersionConflict`] on another version or an absent key.
/// - `remove` without a version removes the key. An absent key is not an error.
/// - `list` returns the keys of the namespace.
pub trait KvStore {
    /// Read the value and version of a key.
    fn read<'a>(&'a self, namespace: &'a str, key: &'a str)
    -> StoreFuture<'a, Option<StoredValue>>;
    /// Write a value when the stored version is the expected one. Return the new version.
    fn write<'a>(
        &'a self,
        namespace: &'a str,
        key: &'a str,
        value: Vec<u8>,
        expected_version: Option<i64>,
    ) -> StoreFuture<'a, i64>;
    /// Remove a key, only at `version` when it is set.
    fn remove<'a>(
        &'a self,
        namespace: &'a str,
        key: &'a str,
        version: Option<i64>,
    ) -> StoreFuture<'a, ()>;
    /// List the keys of a namespace.
    fn list<'a>(&'a self, namespace: &'a str) -> StoreFuture<'a, Vec<String>>;
    /// Read the version of a key. The default reads the value.
    fn version<'a>(&'a self, namespace: &'a str, key: &'a str) -> StoreFuture<'a, Option<i64>> {
        Box::pin(async move { Ok(self.read(namespace, key).await?.map(|v| v.version)) })
    }
    /// Return the SHA-256 of the key that signs the requests, or `None` when the store signs
    /// nothing. A store that forwards to another store returns that store's answer.
    fn signing_key_digest(&self) -> Option<[u8; 32]> {
        None
    }
}

/// Return a local label for a store. JSON quoting keeps different parts from colliding.
pub(crate) fn store_label(kind: &str, parts: &[&str]) -> String {
    serde_json::to_string(&(kind, parts)).expect("strings serialize")
}

/// The configured backup store of a wallet.
pub(crate) struct BackupTarget {
    pub(crate) store: Box<dyn KvStore>,
    pub(crate) id: String,
    pub(crate) key: SecretKey,
    pub(crate) lock: tokio::sync::Mutex<()>,
}

/// The wasm store as a store of the crate.
pub(crate) struct CrateStore<'a>(pub(crate) &'a dyn KvStore);

fn to_crate(e: Error) -> vss_client_lib::Error {
    match e {
        Error::BackupStoreVersionConflict { details } => {
            vss_client_lib::Error::Conflict { details }
        }
        e => vss_client_lib::Error::Store(Box::new(e)),
    }
}

impl vss_client_lib::KvStore for CrateStore<'_> {
    fn read<'a>(
        &'a self,
        namespace: &'a str,
        key: &'a str,
    ) -> vss_client_lib::StoreFuture<'a, Option<vss_client_lib::StoredValue>> {
        Box::pin(async move { self.0.read(namespace, key).await.map_err(to_crate) })
    }

    fn write<'a>(
        &'a self,
        namespace: &'a str,
        key: &'a str,
        value: Vec<u8>,
        expected_version: Option<i64>,
    ) -> vss_client_lib::StoreFuture<'a, i64> {
        Box::pin(async move {
            self.0
                .write(namespace, key, value, expected_version)
                .await
                .map_err(to_crate)
        })
    }

    fn remove<'a>(
        &'a self,
        namespace: &'a str,
        key: &'a str,
        version: Option<i64>,
    ) -> vss_client_lib::StoreFuture<'a, ()> {
        Box::pin(async move {
            self.0
                .remove(namespace, key, version)
                .await
                .map_err(to_crate)
        })
    }

    fn list<'a>(&'a self, namespace: &'a str) -> vss_client_lib::StoreFuture<'a, Vec<String>> {
        Box::pin(async move { self.0.list(namespace).await.map_err(to_crate) })
    }

    fn version<'a>(
        &'a self,
        namespace: &'a str,
        key: &'a str,
    ) -> vss_client_lib::StoreFuture<'a, Option<i64>> {
        Box::pin(async move { self.0.version(namespace, key).await.map_err(to_crate) })
    }

    fn signing_key_digest(&self) -> Option<[u8; 32]> {
        self.0.signing_key_digest()
    }
}

/// A [`KvStore`] that calls a JS object with the methods `read`, `write`, `remove` and `list`.
///
/// A method may return a promise. A conflict is an error with `code` equal to `"CONFLICT"`.
pub struct JsKvStore {
    obj: JsValue,
    read: Function,
    write: Function,
    remove: Function,
    list: Function,
}

fn js_store_error(e: JsValue) -> Error {
    let field = |name: &str| {
        e.is_object()
            .then(|| Reflect::get(&e, &JsValue::from_str(name)).ok())
            .flatten()
    };
    let details = field("message")
        .and_then(|m| m.dyn_into::<JsString>().ok())
        .map(|m| String::from(m.slice(0, 200)))
        .unwrap_or_else(|| "backup store error".to_string());
    if field("code").is_some_and(|c| c == "CONFLICT") {
        Error::BackupStoreVersionConflict { details }
    } else {
        Error::BackupStoreError { details }
    }
}

fn js_version(v: &JsValue) -> Option<i64> {
    let n = if v.is_bigint() {
        i64::try_from(v.clone()).ok()
    } else {
        v.as_f64()
            .filter(|_| js_sys::Number::is_safe_integer(v))
            .map(|n| n as i64)
    };
    n.filter(|n| (1..=MAX_VERSION).contains(n))
}

fn js_opt_version(v: Option<i64>) -> JsValue {
    v.map_or(JsValue::UNDEFINED, JsValue::from)
}

impl JsKvStore {
    /// Wrap a JS object. Refuse a value that is not an object or that misses a method.
    pub fn new(store: JsValue) -> Result<Self, Error> {
        if !store.is_object() {
            return Err(Error::BackupStoreError {
                details: "backup store is not an object".to_string(),
            });
        }
        let method = |name: &str| {
            Reflect::get(&store, &JsValue::from_str(name))
                .ok()
                .and_then(|f| f.dyn_into::<Function>().ok())
                .ok_or_else(|| Error::BackupStoreError {
                    details: format!("backup store has no {name} method"),
                })
        };
        let (read, write, remove, list) = (
            method("read")?,
            method("write")?,
            method("remove")?,
            method("list")?,
        );
        Ok(Self {
            obj: store,
            read,
            write,
            remove,
            list,
        })
    }

    async fn call(&self, f: &Function, args: &[JsValue]) -> Result<JsValue, Error> {
        let args: Array = args.iter().collect();
        let ret = f.apply(&self.obj, &args).map_err(js_store_error)?;
        JsFuture::from(Promise::resolve(&ret))
            .await
            .map_err(js_store_error)
    }
}

impl KvStore for JsKvStore {
    fn read<'a>(
        &'a self,
        namespace: &'a str,
        key: &'a str,
    ) -> StoreFuture<'a, Option<StoredValue>> {
        Box::pin(async move {
            let ret = self
                .call(&self.read, &[namespace.into(), key.into()])
                .await?;
            if ret.is_null() || ret.is_undefined() {
                return Ok(None);
            }
            let invalid = || Error::BackupStoreError {
                details: "backup store returned an invalid read result".to_string(),
            };
            if !ret.is_object() {
                return Err(invalid());
            }
            let value = Reflect::get(&ret, &"value".into())
                .ok()
                .and_then(|v| v.dyn_into::<Uint8Array>().ok())
                .filter(|v| v.length() as usize <= MAX_BLOB_LEN)
                .ok_or_else(invalid)?;
            let version = Reflect::get(&ret, &"version".into())
                .ok()
                .and_then(|v| js_version(&v))
                .ok_or_else(invalid)?;
            Ok(Some(StoredValue {
                value: value.to_vec(),
                version,
            }))
        })
    }

    fn write<'a>(
        &'a self,
        namespace: &'a str,
        key: &'a str,
        value: Vec<u8>,
        expected_version: Option<i64>,
    ) -> StoreFuture<'a, i64> {
        Box::pin(async move {
            let overflow = || Error::BackupStoreError {
                details: "backup store version overflow".to_string(),
            };
            if expected_version.is_some_and(|v| v >= MAX_VERSION) {
                return Err(overflow());
            }
            let args = [
                namespace.into(),
                key.into(),
                Uint8Array::from(&value[..]).into(),
                js_opt_version(expected_version),
            ];
            let ret = self.call(&self.write, &args).await?;
            if ret.is_bigint() && ret.gt(&MAX_VERSION.into()) {
                return Err(overflow());
            }
            js_version(&ret).ok_or_else(|| Error::BackupStoreError {
                details:
                    "backup store does not support versioned writes: write returned no version"
                        .to_string(),
            })
        })
    }

    fn remove<'a>(
        &'a self,
        namespace: &'a str,
        key: &'a str,
        version: Option<i64>,
    ) -> StoreFuture<'a, ()> {
        Box::pin(async move {
            let args = [namespace.into(), key.into(), js_opt_version(version)];
            self.call(&self.remove, &args).await.map(|_| ())
        })
    }

    fn list<'a>(&'a self, namespace: &'a str) -> StoreFuture<'a, Vec<String>> {
        Box::pin(async move {
            let ret = self.call(&self.list, &[namespace.into()]).await?;
            let invalid = || Error::BackupStoreError {
                details: "backup store returned an invalid list result".to_string(),
            };
            if !Array::is_array(&ret) {
                return Err(invalid());
            }
            let keys: Array = ret.unchecked_into();
            if keys.length() as usize > MAX_LIST_KEYS {
                return Err(invalid());
            }
            keys.iter()
                .map(|k| {
                    k.dyn_into::<JsString>()
                        .ok()
                        .filter(|s| s.length() as usize <= MAX_KEY_LEN)
                        .map(String::from)
                        .ok_or_else(invalid)
                })
                .collect()
        })
    }
}
