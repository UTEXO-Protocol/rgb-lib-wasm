//! VSS (Versioned Storage Service) cloud backup module. The protocol is in `vss-client-lib`.

#![allow(missing_docs)]

use std::time::Duration;

use bdk_wallet::bitcoin::secp256k1::SecretKey;
use vss_client_lib::{FetchTransport, KvStore as _, Timeouts};

use super::backup_store::{KvStore, StoreFuture, StoredValue};
use crate::Error;
use crate::utils::INDEXER_TIMEOUT;

/// Configuration for VSS backup.
#[derive(Clone)]
pub struct VssBackupConfig {
    pub server_url: String,
    pub store_id: String,
    pub signing_key: SecretKey,
    /// Encrypts the backup. It must differ from `signing_key`.
    pub encryption_key: SecretKey,
}

impl VssBackupConfig {
    pub fn new(
        server_url: String,
        store_id: String,
        signing_key: SecretKey,
        encryption_key: SecretKey,
    ) -> Self {
        Self {
            server_url,
            store_id,
            signing_key,
            encryption_key,
        }
    }
}

/// The VSS adapter of [`KvStore`]. It stores `namespace/key` in one VSS store.
pub struct VssStore {
    inner: vss_client_lib::VssStore<FetchTransport>,
}

impl VssStore {
    pub fn new(config: &VssBackupConfig) -> Self {
        let inner = vss_client_lib::VssStore::new(
            config.server_url.clone(),
            config.store_id.clone(),
            config.signing_key,
            FetchTransport,
        )
        .with_timeouts(Timeouts::fixed(Duration::from_secs(INDEXER_TIMEOUT.into())));
        Self { inner }
    }

    /// Set the page size of `list` calls.
    #[cfg(all(test, target_arch = "wasm32"))]
    pub(crate) fn with_list_page_size(self, size: u16) -> Self {
        let size = std::num::NonZeroU16::new(size).expect("page size is not zero");
        Self {
            inner: self.inner.with_list_page_size(size),
        }
    }
}

fn store_err(details: &str) -> Error {
    Error::BackupStoreError {
        details: details.to_string(),
    }
}

fn check_key(ns: &str, key: &str) -> Result<(), Error> {
    vss_client_lib::store::vss_key(ns, key)
        .map(drop)
        .map_err(|_| store_err("invalid namespace or key"))
}

impl KvStore for VssStore {
    fn read<'a>(
        &'a self,
        namespace: &'a str,
        key: &'a str,
    ) -> StoreFuture<'a, Option<StoredValue>> {
        Box::pin(async move {
            check_key(namespace, key)?;
            Ok(self.inner.read(namespace, key).await?)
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
            check_key(namespace, key)?;
            if expected_version.is_some_and(|v| v < 1) {
                return Err(store_err("invalid expected version"));
            }
            if expected_version.is_some_and(|v| v >= vss_client_lib::MAX_VERSION) {
                return Err(store_err("backup store version overflow"));
            }
            Ok(self
                .inner
                .write(namespace, key, value, expected_version)
                .await?)
        })
    }

    fn remove<'a>(
        &'a self,
        namespace: &'a str,
        key: &'a str,
        version: Option<i64>,
    ) -> StoreFuture<'a, ()> {
        Box::pin(async move {
            check_key(namespace, key)?;
            Ok(self.inner.remove(namespace, key, version).await?)
        })
    }

    fn list<'a>(&'a self, namespace: &'a str) -> StoreFuture<'a, Vec<String>> {
        Box::pin(async move {
            check_key(namespace, "x")?;
            Ok(self.inner.list(namespace).await?)
        })
    }

    fn version<'a>(&'a self, namespace: &'a str, key: &'a str) -> StoreFuture<'a, Option<i64>> {
        Box::pin(async move {
            check_key(namespace, key)?;
            Ok(self.inner.version(namespace, key).await?)
        })
    }

    fn signing_key_digest(&self) -> Option<[u8; 32]> {
        self.inner.signing_key_digest()
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::block_on;
    use vss_client_lib::Error as E;

    #[test]
    fn crate_errors_keep_codes_and_texts() {
        let d = |s: &str| s.to_string();
        let auth = Error::VssAuth { details: d("no") };
        for (e, want) in [
            (
                E::Conflict { details: d("c") },
                Error::BackupStoreVersionConflict { details: d("c") },
            ),
            (
                E::Auth { details: d("a") },
                Error::VssAuth { details: d("a") },
            ),
            (
                E::InvalidRequest { details: d("r") },
                store_err("Invalid request: r"),
            ),
            (E::Server { details: d("s") }, store_err("Server error: s")),
            (
                E::InvalidResponse {
                    status: 401,
                    details: d("HTTP 401, decode error: x"),
                },
                store_err("HTTP 401, decode error: x"),
            ),
            (
                E::InvalidResponse {
                    status: 200,
                    details: d("store returned no new version: versioned writes are required"),
                },
                store_err("backup store returned no new version: versioned writes are required"),
            ),
            (
                E::Network {
                    details: d("HTTP error: x"),
                },
                store_err("HTTP error: x"),
            ),
            (
                E::TooLarge {
                    details: d("store list has too many keys"),
                },
                store_err("backup store list has too many keys"),
            ),
            (
                E::TooLarge {
                    details: d("backup is larger than 268435456 bytes"),
                },
                store_err("backup is larger than 268435456 bytes"),
            ),
            (
                E::InvalidResponse {
                    status: 404,
                    details: d("Unknown error code 4"),
                },
                Error::BackupNotFound,
            ),
            (
                E::InvalidResponse {
                    status: 404,
                    details: d("Unknown error code 4: x"),
                },
                store_err("Unknown error code 4: x"),
            ),
            (
                E::InvalidRequest {
                    details: d("store version overflow"),
                },
                store_err("Invalid request: store version overflow"),
            ),
            (
                E::InvalidResponse {
                    status: 200,
                    details: d("store version overflow"),
                },
                store_err("backup store version overflow"),
            ),
            (E::Store(Box::new(auth.clone())), auth),
            (
                E::Store(Box::new(std::io::Error::other("io"))),
                store_err("io"),
            ),
            (E::InvalidBlob, Error::InvalidBackup),
            (
                E::UnsupportedVersion { version: 2 },
                Error::UnsupportedBackupVersion { version: d("2") },
            ),
            (E::FingerprintMismatch, Error::FingerprintMismatch),
            (
                E::Decryption,
                store_err("Decryption failed: wrong encryption key or corrupted data"),
            ),
            (
                E::Rng { details: d("x") },
                Error::Internal {
                    details: d("RNG unavailable: x"),
                },
            ),
        ] {
            assert_eq!(Error::from(e), want);
        }
    }

    #[test]
    fn vss_store_keeps_input_texts() {
        let store = VssStore::new(&VssBackupConfig::new(
            "http://127.0.0.1:9/".to_string(),
            "s".to_string(),
            SecretKey::from_slice(&[1; 32]).unwrap(),
            SecretKey::from_slice(&[2; 32]).unwrap(),
        ));
        let bad_key = store_err("invalid namespace or key");
        assert_eq!(
            block_on(store.write("", "k", vec![], None)).unwrap_err(),
            bad_key
        );
        assert_eq!(
            block_on(store.write("backup", "k", vec![], Some(0))).unwrap_err(),
            store_err("invalid expected version")
        );
        assert_eq!(block_on(store.list("a/b")).unwrap_err(), bad_key);
        assert_eq!(
            block_on(store.write("backup", "k", vec![], Some(vss_client_lib::MAX_VERSION)))
                .unwrap_err(),
            store_err("backup store version overflow")
        );
        // The crate counts the slash between the namespace and the key.
        let limit = vss_client_lib::MAX_KEY_LEN;
        assert!(check_key("backup", &"k".repeat(limit - 1 - 6)).is_ok());
        assert_eq!(
            check_key("backup", &"k".repeat(limit - 6)).unwrap_err(),
            bad_key
        );
    }
}
