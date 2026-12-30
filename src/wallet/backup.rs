//! WASM backup: encrypt/decrypt wallet state to/from bytes.

use amplify::s;
use chacha20poly1305::{Key, KeyInit, XChaCha20Poly1305, XNonce, aead::Aead};
use scrypt::{Params, phc::Salt, scrypt};
use serde::{Deserialize, Serialize};

use crate::Error;
use crate::error::InternalError;

pub(crate) const BACKUP_VERSION: u8 = 1;
/// 24-byte nonce for XChaCha20Poly1305 (single-shot mode).
const NONCE_LEN: usize = 24;

pub(crate) fn parse_backup_timestamp(timestamp: &str) -> i128 {
    timestamp.parse().expect("backup timestamp is an integer")
}

/// The scrypt params of a backup.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub(crate) struct ScryptParams {
    log_n: u8,
    r: u32,
    p: u32,
    len: usize,
}

impl Default for ScryptParams {
    fn default() -> Self {
        Self {
            log_n: Params::RECOMMENDED_LOG_N,
            r: Params::RECOMMENDED_R,
            p: Params::RECOMMENDED_P,
            len: 32,
        }
    }
}

impl TryFrom<&ScryptParams> for Params {
    type Error = Error;

    fn try_from(p: &ScryptParams) -> Result<Self, Self::Error> {
        Params::new_with_output_len(p.log_n, p.r, p.p, p.len).map_err(|e| Error::Internal {
            details: format!("invalid params {e}"),
        })
    }
}

/// Public (unencrypted) metadata stored alongside the encrypted payload.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct BackupPubData {
    pub(crate) scrypt_params: ScryptParams,
    pub(crate) salt: String,
    pub(crate) nonce: String, // hex-encoded 24-byte nonce
    pub(crate) version: u8,
}

/// The serializable wallet state that gets encrypted.
#[derive(Serialize, Deserialize)]
pub(crate) struct WalletBackupPayload {
    pub(crate) db: crate::database::memory_db::InMemoryDb,
    pub(crate) bdk_changeset: Option<bdk_wallet::ChangeSet>,
    /// Encoded RGB store, base64
    pub(crate) rgb_store: String,
    /// Artifacts of RGB operations, and the consignments of ended ones, keyed by TXID.
    #[serde(default)]
    pub(crate) transfer_artifacts:
        std::collections::HashMap<String, crate::wallet::TransferArtifacts>,
    pub(crate) received_consignments: std::collections::HashMap<String, Vec<u8>>,
    pub(crate) received_consignment_meta:
        std::collections::HashMap<String, super::ReceivedConsignmentMeta>,
    pub(crate) received_unsafe_txids:
        std::collections::HashMap<String, std::collections::BTreeSet<String>>,
    pub(crate) received_signed_txs: std::collections::HashMap<String, Vec<u8>>,
    /// Received mints, keyed by receive dir of the transfer.
    pub(crate) received_mints: std::collections::HashMap<String, super::ReceivedMint>,
    /// Mint locks a received consignment waits for, keyed by receive dir of the transfer.
    pub(crate) pending_mint_locks: std::collections::HashMap<String, super::PendingMintLocks>,
    /// Media bytes keyed by hex digest.
    pub(crate) media: std::collections::HashMap<String, Vec<u8>>,
    /// Settings and public keys of the wallet.
    pub(crate) manifest: super::WalletManifest,
}

/// Derive a 32-byte key from password + salt using Scrypt.
pub(crate) fn derive_key(
    password: &str,
    salt_b64: &str,
    params: &ScryptParams,
) -> Result<Key, Error> {
    let salt = Salt::from_b64(salt_b64).map_err(InternalError::from)?;
    let mut key = [0u8; 32];
    scrypt(
        password.as_bytes(),
        salt.as_ref(),
        &Params::try_from(params)?,
        &mut key,
    )
    .map_err(|e| Error::Internal {
        details: e.to_string(),
    })?;
    Ok(key.into())
}

/// Generate a random base64 salt.
fn generate_salt() -> Result<String, Error> {
    let mut bytes = [0u8; Salt::RECOMMENDED_LENGTH];
    getrandom::getrandom(&mut bytes).map_err(|e| Error::Internal {
        details: format!("RNG unavailable: {e}"),
    })?;
    Ok(Salt::new(&bytes).map_err(InternalError::from)?.to_string())
}

/// Encrypt plaintext bytes using XChaCha20Poly1305.
pub(crate) fn encrypt_payload(
    plaintext: &[u8],
    password: &str,
) -> Result<(Vec<u8>, BackupPubData), Error> {
    let salt = generate_salt()?;
    let scrypt_params = ScryptParams::default();
    let key = derive_key(password, &salt, &scrypt_params)?;

    let mut nonce_bytes = [0u8; NONCE_LEN];
    getrandom::getrandom(&mut nonce_bytes).map_err(|e| Error::Internal {
        details: format!("RNG unavailable: {e}"),
    })?;
    let nonce = XNonce::from(nonce_bytes);

    let cipher = XChaCha20Poly1305::new(&key);
    let ciphertext = cipher
        .encrypt(&nonce, plaintext)
        .map_err(|e| InternalError::AeadError(e.to_string()))?;

    let pub_data = BackupPubData {
        scrypt_params,
        salt,
        nonce: hex::encode(nonce_bytes),
        version: BACKUP_VERSION,
    };
    Ok((ciphertext, pub_data))
}

/// Decrypt ciphertext bytes using XChaCha20Poly1305.
pub(crate) fn decrypt_payload(
    ciphertext: &[u8],
    password: &str,
    pub_data: &BackupPubData,
) -> Result<Vec<u8>, Error> {
    if pub_data.version != BACKUP_VERSION {
        return Err(Error::UnsupportedBackupVersion {
            version: pub_data.version.to_string(),
        });
    }
    let key = derive_key(password, &pub_data.salt, &pub_data.scrypt_params)?;
    let nonce_bytes =
        hex::decode(&pub_data.nonce).map_err(|e| InternalError::HexError(e.to_string()))?;
    let nonce = XNonce::try_from(nonce_bytes.as_slice()).map_err(|_| Error::InvalidBackup)?;

    let cipher = XChaCha20Poly1305::new(&key);
    cipher
        .decrypt(&nonce, ciphertext)
        .map_err(|_| Error::WrongPassword)
}

/// Encode: `[4-byte LE pub_data_len][pub_data JSON][encrypted payload]`
pub(crate) fn encode_backup(ciphertext: &[u8], pub_data: &BackupPubData) -> Result<Vec<u8>, Error> {
    let pub_json = serde_json::to_vec(pub_data).map_err(InternalError::from)?;
    let pub_len = (pub_json.len() as u32).to_le_bytes();
    let mut out = Vec::with_capacity(4 + pub_json.len() + ciphertext.len());
    out.extend_from_slice(&pub_len);
    out.extend_from_slice(&pub_json);
    out.extend_from_slice(ciphertext);
    Ok(out)
}

/// Decode: split backup bytes into (BackupPubData, ciphertext).
pub(crate) fn decode_backup(data: &[u8]) -> Result<(BackupPubData, &[u8]), Error> {
    let (len, rest) = data.split_first_chunk::<4>().ok_or(Error::InvalidBackup)?;
    let pub_len = u32::from_le_bytes(*len) as usize;
    let (pub_json, ciphertext) = rest.split_at_checked(pub_len).ok_or(Error::InvalidBackup)?;
    let pub_data: BackupPubData =
        serde_json::from_slice(pub_json).map_err(|_| Error::InvalidBackup)?;
    Ok((pub_data, ciphertext))
}

impl super::Wallet {
    /// Create an encrypted backup of the wallet state.
    /// Returns the backup as bytes (password-protected).
    pub fn backup(&self, password: &str) -> Result<Vec<u8>, Error> {
        let prev = self.database.get_backup_info()?;
        self.update_backup_info(true)?;
        let res = self
            .serialize_backup_payload()
            .and_then(|json| encrypt_payload(&json, password))
            .and_then(|(ciphertext, pub_data)| encode_backup(&ciphertext, &pub_data));
        match res {
            Ok(bytes) => {
                // A failed save does not stop the export. The next call returns the save error.
                let _ = self.queue_save();
                Ok(bytes)
            }
            Err(e) => {
                self.database.replace_backup_info(prev);
                Err(e)
            }
        }
    }

    /// Restore the wallet and the RGB stock from a backup payload. Both restore paths use it.
    fn restore_payload(&mut self, payload: WalletBackupPayload) -> Result<(), Error> {
        if payload.manifest.bitcoin_network != self.wallet_data.bitcoin_network {
            return Err(Error::BitcoinNetworkMismatch);
        }
        // Without a BDK changeset the restore skips the descriptor check.
        if payload.bdk_changeset.is_none() && self.bdk_database.get_data().is_some() {
            return Err(Error::InvalidBackup);
        }

        let snapshot = super::idb_store::WalletSnapshot {
            writer: 0,
            sequence: 0,
            db: payload.db,
            bdk_changeset: payload.bdk_changeset,
            transfer_artifacts: payload.transfer_artifacts,
            received_consignments: payload.received_consignments,
            received_consignment_meta: payload.received_consignment_meta,
            received_unsafe_txids: payload.received_unsafe_txids,
            received_signed_txs: payload.received_signed_txs,
            received_mints: payload.received_mints,
            pending_mint_locks: payload.pending_mint_locks,
            media: payload.media,
            rgb_store: payload.rgb_store,
            manifest: payload.manifest,
            backup_versions: self.backup_versions.borrow().clone(),
            backup_attempts: self.backup_attempts.borrow().clone(),
        };
        self.restore_from_snapshot(snapshot)
    }

    /// Returns true if the wallet has been modified since the last backup.
    pub fn backup_info(&self) -> Result<bool, Error> {
        Ok(self.database.get_backup_info()?.is_some_and(|info| {
            parse_backup_timestamp(&info.last_operation_timestamp)
                > parse_backup_timestamp(&info.last_backup_timestamp)
        }))
    }
}

fn parse_payload(json: &[u8]) -> Result<WalletBackupPayload, Error> {
    serde_json::from_slice(json).map_err(|_| Error::InvalidBackup)
}

/// Decode, decrypt and parse a backup.
pub(crate) fn open_backup(
    backup_bytes: &[u8],
    password: &str,
) -> Result<WalletBackupPayload, Error> {
    let (pub_data, ciphertext) = decode_backup(backup_bytes)?;
    parse_payload(&decrypt_payload(ciphertext, password, &pub_data)?)
}

/// Build the wallet of a backup payload in `data_dir`.
pub(crate) fn wallet_from_payload(
    payload: WalletBackupPayload,
    data_dir: &str,
) -> Result<super::Wallet, Error> {
    let (wallet_data, keys) = payload.manifest.clone().into_parts(data_dir.into(), None);
    let mut wallet = super::Wallet::build(wallet_data, keys)?;
    wallet.restore_payload(payload)?;
    Ok(wallet)
}

/// Restore an encrypted backup into `data_dir`. Open the wallet with [`super::Wallet::load`].
/// A key that already holds a value gives [`Error::WalletDirAlreadyExists`].
pub async fn restore_backup(
    backup_bytes: &[u8],
    password: &str,
    data_dir: &str,
) -> Result<(), Error> {
    let payload = open_backup(backup_bytes, password)?;
    let key = super::offline::idb_key_for(
        &std::path::PathBuf::from(data_dir).join(&payload.manifest.master_fingerprint),
    );
    if super::idb_store::snapshot_exists(&key)
        .await
        .map_err(|details| Error::Database { details })?
    {
        return Err(Error::WalletDirAlreadyExists { path: key });
    }
    let wallet = wallet_from_payload(payload, data_dir)?;
    wallet.flush().await?;
    super::idb_store::request_persistent_storage();
    Ok(())
}

use std::rc::Rc;

use bdk_wallet::bitcoin::secp256k1::{PublicKey, Secp256k1, SecretKey};

use super::backup_store::BackupStoreInfo;
use vss_client_lib::backup::{Backup, TargetState};

use super::backup_store::{BackupTarget, CrateStore, KvStore, backup_key, store_label};
use super::vss::{VssBackupConfig, VssStore};

impl super::Wallet {
    fn set_backup_target(&mut self, store: Box<dyn KvStore>, id: String, key: SecretKey) {
        self.backup_store = Some(Rc::new(BackupTarget {
            store,
            id,
            key,
            lock: tokio::sync::Mutex::new(()),
        }));
    }

    /// Configure VSS backup for this wallet.
    pub fn configure_vss_backup(&mut self, config: &VssBackupConfig) {
        let pubkey = PublicKey::from_secret_key(&Secp256k1::signing_only(), &config.signing_key);
        let id = store_label(
            "vss",
            &[
                config.server_url.trim_end_matches('/'),
                &config.store_id,
                &pubkey.to_string(),
            ],
        );
        self.set_backup_target(Box::new(VssStore::new(config)), id, config.encryption_key);
    }

    /// Configure an app backup store. `store_id` names the store on this device. The store must
    /// honour expected versions: the library relies on it to never overwrite a newer backup.
    pub fn configure_backup_store(
        &mut self,
        store: Box<dyn KvStore>,
        store_id: &str,
        encryption_key: SecretKey,
    ) {
        let id = store_label("app", &[store_id]);
        self.set_backup_target(store, id, encryption_key);
    }

    /// Disable the backup store.
    pub fn disable_backup_store(&mut self) {
        self.backup_store = None;
    }

    fn store_key(&self) -> String {
        backup_key(
            &self.keys.master_fingerprint,
            self.wallet_data.bitcoin_network,
        )
    }

    /// An upload that did not finish leaves an attempt.
    fn upload_pending(&self, target: &BackupTarget) -> bool {
        self.backup_attempts.borrow().contains_key(&target.id)
    }

    fn backup_target(&self) -> Result<Rc<BackupTarget>, Error> {
        self.backup_store.clone().ok_or(Error::Internal {
            details: s!("VSS backup not configured"),
        })
    }

    /// Upload an encrypted backup to the configured backup store. Return the store version.
    /// A write over a version that this wallet did not see fails with a conflict.
    pub async fn backup_to_store(&self) -> Result<i64, Error> {
        let target = self.backup_target()?;
        let _guard = target.lock.lock().await;

        crate::abort::check()?;
        let prev = self.database.get_backup_info()?;
        self.update_backup_info(true)?;
        let res: Result<i64, Error> = async {
            let payload = self.serialize_backup_payload()?;
            // The snapshot keeps the old backup info until the write succeeds.
            let new_info = self.database.get_backup_info()?;
            self.database.replace_backup_info(prev.clone());
            let store = CrateStore(&*target.store);
            let backup = Backup {
                store: &store,
                key: self.store_key(),
                fingerprint: &self.keys.master_fingerprint,
                encryption_key: target.key.as_ref(),
            };
            let state = TargetState {
                version: self.backup_versions.borrow().get(&target.id).copied(),
                attempts: self
                    .backup_attempts
                    .borrow()
                    .get(&target.id)
                    .cloned()
                    .unwrap_or_default(),
            };
            // `prepare` may read the store: the signal stops it. An upload that started runs to its end.
            let upload = crate::abort::race(async {
                backup.prepare(&payload, state).await.map_err(Error::from)
            })
            .await?;
            crate::abort::end(async {
                let state = upload.state();
                if let Some(v) = state.version {
                    self.backup_versions
                        .borrow_mut()
                        .insert(target.id.clone(), v);
                }
                self.backup_attempts
                    .borrow_mut()
                    .insert(target.id.clone(), state.attempts.clone());
                // Save the attempt before the write.
                self.flush().await?;
                // Commit refuses a write above the version limit before it sends it.
                let version = upload.commit().await.map_err(|e| match e {
                    vss_client_lib::Error::InvalidRequest { details } => {
                        Error::BackupStoreError { details }
                    }
                    e => e.into(),
                })?;
                self.database.replace_backup_info(new_info);
                Ok(version)
            })
            .await
        }
        .await;
        match &res {
            Ok(version) => {
                self.backup_versions
                    .borrow_mut()
                    .insert(target.id.clone(), *version);
                self.backup_attempts.borrow_mut().remove(&target.id);
                *self.last_vss_backup_error.borrow_mut() = None;
            }
            Err(e) => {
                *self.last_vss_backup_error.borrow_mut() = Some(e.clone());
                self.database.replace_backup_info(prev);
            }
        }
        self.flush().await?;
        res
    }

    /// Upload a backup if the wallet has no backup record, has changes not yet backed up, or has an
    /// upload that did not finish. Call after `configure_vss_backup` or `configure_backup_store`, so
    /// the store is not left empty.
    /// Returns the new server version, or `None` when no upload was needed.
    pub async fn ensure_initial_backup(&self) -> Result<Option<i64>, Error> {
        let target = self.backup_target()?;
        if self.database.get_backup_info()?.is_some()
            && !self.backup_info()?
            && !self.upload_pending(&target)
        {
            return Ok(None);
        }
        self.backup_to_store().await.map(Some)
    }

    /// Download and restore wallet state from the configured backup store.
    /// A failed restore changes nothing, unless only the save fails.
    /// Then the restored state stays in memory and the call returns [`Error::Database`].
    /// A backup of another network gives [`Error::BitcoinNetworkMismatch`].
    pub async fn restore_from_store(&mut self) -> Result<(), Error> {
        let target = self.backup_target()?;
        let _guard = target.lock.lock().await;

        let store = CrateStore(&*target.store);
        let backup = Backup {
            store: &store,
            key: self.store_key(),
            fingerprint: &self.keys.master_fingerprint,
            encryption_key: target.key.as_ref(),
        };
        let (payload, version) =
            crate::abort::race(async { backup.download().await.map_err(Error::from) })
                .await?
                .ok_or(Error::BackupNotFound)?;
        crate::abort::end(async {
            self.restore_payload(parse_payload(&payload)?)?;
            self.backup_versions
                .borrow_mut()
                .insert(target.id.clone(), version);
            self.backup_attempts.borrow_mut().remove(&target.id);

            // Persist restored state to IndexedDB so it survives page reloads
            self.flush().await?;
            super::idb_store::request_persistent_storage();

            Ok(())
        })
        .await
    }

    /// Query the backup status of the configured backup store.
    pub async fn backup_store_info(&self) -> Result<BackupStoreInfo, Error> {
        let target = self.backup_target()?;
        let _guard = target.lock.lock().await;
        let store = CrateStore(&*target.store);
        let backup = Backup {
            store: &store,
            key: self.store_key(),
            fingerprint: &self.keys.master_fingerprint,
            encryption_key: target.key.as_ref(),
        };
        let server_version =
            crate::abort::race(async { backup.version().await.map_err(Error::from) }).await?;
        let backup_required = self.backup_info()? || self.upload_pending(&target);

        Ok(BackupStoreInfo {
            backup_exists: server_version.is_some(),
            server_version,
            backup_required,
            last_backup_error: self.last_vss_backup_error.borrow().clone(),
        })
    }

    /// Serialize the wallet state to JSON bytes (shared by local backup and VSS).
    fn serialize_backup_payload(&self) -> Result<Vec<u8>, Error> {
        let stock_ref = self.rgb_stock.borrow();
        let stock = stock_ref.as_ref().ok_or_else(|| Error::Internal {
            details: s!("RGB stock is currently in use (runtime active)"),
        })?;

        let rgb_store =
            super::idb_store::serialize_stock(stock).ok_or_else(|| Error::Internal {
                details: s!("failed to serialize RGB stock"),
            })?;

        drop(stock_ref);

        let payload = WalletBackupPayload {
            db: self.database.as_ref().clone(),
            bdk_changeset: self.bdk_database.get_data().clone(),
            rgb_store,
            transfer_artifacts: self.transfer_artifacts.clone(),
            received_consignments: self.received_consignments.clone(),
            received_consignment_meta: self.received_consignment_meta.clone(),
            received_unsafe_txids: self.received_unsafe_txids.clone(),
            received_signed_txs: self.received_signed_txs.clone(),
            received_mints: self.received_mints.clone(),
            pending_mint_locks: self.pending_mint_locks.clone(),
            media: self.media.borrow().clone(),
            manifest: super::WalletManifest::new(&self.wallet_data, &self.keys),
        };

        serde_json::to_vec(&payload).map_err(|e| InternalError::from(e).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypt_decrypt_round_trip() {
        let plaintext = b"hello, RGB wallet backup!";
        let password = "strong_password_42";

        let (ciphertext, pub_data) = encrypt_payload(plaintext, password).unwrap();
        assert_ne!(ciphertext, plaintext);
        assert_eq!(pub_data.version, BACKUP_VERSION);

        let decrypted = decrypt_payload(&ciphertext, password, &pub_data).unwrap();
        assert_eq!(decrypted, plaintext);

        // the backup records its scrypt params and decrypt uses them
        let mut json = serde_json::to_value(&pub_data).unwrap();
        assert_eq!(
            json["scrypt_params"],
            serde_json::json!({"log_n": 17, "r": 8, "p": 1, "len": 32})
        );
        json["scrypt_params"]["log_n"] = serde_json::json!(10);
        let other: BackupPubData = serde_json::from_value(json).unwrap();
        assert!(matches!(
            decrypt_payload(&ciphertext, password, &other),
            Err(Error::WrongPassword)
        ));
    }

    #[test]
    fn wrong_password_fails() {
        let plaintext = b"secret data";
        let (ciphertext, pub_data) = encrypt_payload(plaintext, "correct").unwrap();

        let result = decrypt_payload(&ciphertext, "wrong", &pub_data);
        assert!(matches!(result, Err(Error::WrongPassword)));
    }

    #[test]
    fn decrypt_wrong_nonce_length_fails() {
        let (ciphertext, mut pub_data) = encrypt_payload(b"data", "pw").unwrap();
        pub_data.nonce = s!("00");

        let result = decrypt_payload(&ciphertext, "pw", &pub_data);
        assert!(matches!(result, Err(Error::InvalidBackup)));
    }

    #[test]
    fn unsupported_version_fails() {
        let plaintext = b"data";
        let (ciphertext, mut pub_data) = encrypt_payload(plaintext, "pw").unwrap();
        pub_data.version = 99;

        let result = decrypt_payload(&ciphertext, "pw", &pub_data);
        assert!(matches!(
            result,
            Err(Error::UnsupportedBackupVersion { .. })
        ));
    }

    #[test]
    fn encode_decode_round_trip() {
        let ciphertext = b"encrypted_blob_here";
        let pub_data = BackupPubData {
            scrypt_params: ScryptParams::default(),
            salt: "dGVzdHNhbHQ".to_string(),
            nonce: hex::encode([0xABu8; NONCE_LEN]),
            version: BACKUP_VERSION,
        };

        let encoded = encode_backup(ciphertext, &pub_data).unwrap();
        let (decoded_pub, decoded_ct) = decode_backup(&encoded).unwrap();

        assert_eq!(decoded_ct, ciphertext);
        assert_eq!(decoded_pub.salt, pub_data.salt);
        assert_eq!(decoded_pub.nonce, pub_data.nonce);
        assert_eq!(decoded_pub.version, BACKUP_VERSION);
    }

    #[test]
    fn decode_too_short_fails() {
        assert!(matches!(decode_backup(&[0, 1]), Err(Error::InvalidBackup)));
        assert!(matches!(decode_backup(&[]), Err(Error::InvalidBackup)));
    }

    #[test]
    fn decode_truncated_pub_data_fails() {
        // pub_len says 100 but only 5 bytes follow
        let data = [100u8, 0, 0, 0, 0, 0, 0, 0, 0];
        assert!(matches!(decode_backup(&data), Err(Error::InvalidBackup)));
    }

    #[test]
    fn derive_key_deterministic() {
        let salt = generate_salt().unwrap();
        let params = ScryptParams::default();
        let k1 = derive_key("password", &salt, &params).unwrap();
        let k2 = derive_key("password", &salt, &params).unwrap();
        assert_eq!(k1, k2);

        let k3 = derive_key("different", &salt, &params).unwrap();
        assert_ne!(k1, k3);
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn backup_info_is_false_without_row() {
        use crate::wallet::offline::test_wallet::make_test_wallet;

        let wallet = make_test_wallet();
        assert!(wallet.database.get_backup_info().unwrap().is_none());
        assert!(!wallet.backup_info().unwrap());
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn backup_info_compares_integer_timestamps() {
        use crate::database::memory_db::{ActiveValue, DbBackupInfoActMod};
        use crate::wallet::offline::test_wallet::make_test_wallet;

        let wallet = make_test_wallet();
        let info = wallet.update_backup_info(true).unwrap().unwrap();
        assert_eq!(info.last_operation_timestamp, "0");
        assert!(!wallet.backup_info().unwrap());

        wallet.update_backup_info(false).unwrap();
        assert!(wallet.backup_info().unwrap());

        // as text "10" < "9"
        wallet
            .database
            .update_backup_info(&mut DbBackupInfoActMod {
                last_backup_timestamp: ActiveValue::Set(s!("9")),
                last_operation_timestamp: ActiveValue::Set(s!("10")),
                ..Default::default()
            })
            .unwrap();
        assert!(wallet.backup_info().unwrap());
    }

    #[cfg(not(target_arch = "wasm32"))]
    // A sender proxy that has no ACK to serve.
    fn ack_proxy() -> (mockito::ServerGuard, mockito::Mock) {
        let mut server = mockito::Server::new();
        let mock = server
            .mock("POST", "/")
            .match_body(mockito::Matcher::Regex(s!("ack.get")))
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":null,"result":{"acks":{},"signatures":{}}}"#)
            .create();
        (server, mock)
    }

    #[cfg(not(target_arch = "wasm32"))]
    // Rows of one outgoing transfer after the ACK. `asset_id` is `None` for a sats-only send.
    #[cfg(feature = "esplora")]
    fn seed_acknowledged_transfer(
        wallet: &mut crate::wallet::Wallet,
        txid: &str,
        asset_id: Option<&str>,
        sender_proxy: &str,
    ) -> i32 {
        use crate::database::enums::{AssetSchema, TransferStatus};
        use crate::database::memory_db::{
            ActiveValue, DbAssetActMod, DbAssetTransferActMod, DbBatchTransferActMod,
            DbTransferActMod,
        };

        let batch_idx = wallet
            .database
            .set_batch_transfer(DbBatchTransferActMod {
                txid: ActiveValue::Set(Some(txid.to_string())),
                status: ActiveValue::Set(TransferStatus::WaitingCounterparty),
                expiration: ActiveValue::Set(Some(i64::MAX)),
                min_confirmations: ActiveValue::Set(1),
                operation_secret_key: ActiveValue::Set(Some(vec![7; 32])),
                ..Default::default()
            })
            .unwrap();
        if let Some(id) = asset_id {
            wallet
                .database
                .set_asset(DbAssetActMod {
                    id: ActiveValue::Set(id.to_string()),
                    schema: ActiveValue::Set(AssetSchema::Nia),
                    added_at: ActiveValue::Set(1000),
                    name: ActiveValue::Set(s!("Test Asset")),
                    precision: ActiveValue::Set(8),
                    initial_supply: ActiveValue::Set(s!("1000")),
                    timestamp: ActiveValue::Set(1000),
                    ..Default::default()
                })
                .unwrap();
        }
        let asset_transfer_idx = wallet
            .database
            .set_asset_transfer(DbAssetTransferActMod {
                user_driven: ActiveValue::Set(true),
                batch_transfer_idx: ActiveValue::Set(batch_idx),
                asset_id: ActiveValue::Set(asset_id.map(String::from)),
                ..Default::default()
            })
            .unwrap();
        let transfer_idx = wallet
            .database
            .set_transfer(DbTransferActMod {
                asset_transfer_idx: ActiveValue::Set(asset_transfer_idx),
                incoming: ActiveValue::Set(false),
                recipient_id: ActiveValue::Set(Some(s!("recipient"))),
                ack: ActiveValue::Set(Some(true)),
                proxy_transfer_id: ActiveValue::Set(Some(s!("transfer"))),
                ..Default::default()
            })
            .unwrap();
        wallet
            .save_sender_transport_endpoint(transfer_idx, sender_proxy)
            .unwrap();
        batch_idx
    }

    #[cfg(not(target_arch = "wasm32"))]
    // Rows and artifacts of one settled outgoing transfer without a recipient.
    fn seed_ended_without_recipient(
        wallet: &mut crate::wallet::Wallet,
        txid: &str,
        asset_id: &str,
        transition: crate::database::enums::TypeOfTransition,
        bytes: Vec<u8>,
    ) {
        use crate::database::enums::{AssetSchema, TransferStatus};
        use crate::database::memory_db::{
            ActiveValue, DbAssetActMod, DbAssetTransferActMod, DbBatchTransferActMod,
            DbTransferActMod,
        };
        use crate::wallet::offline::TransferArtifacts;

        let batch_idx = wallet
            .database
            .set_batch_transfer(DbBatchTransferActMod {
                txid: ActiveValue::Set(Some(txid.to_string())),
                status: ActiveValue::Set(TransferStatus::Settled),
                expiration: ActiveValue::Set(Some(i64::MAX)),
                min_confirmations: ActiveValue::Set(1),
                ..Default::default()
            })
            .unwrap();
        wallet
            .database
            .set_asset(DbAssetActMod {
                id: ActiveValue::Set(asset_id.to_string()),
                schema: ActiveValue::Set(AssetSchema::Ifa),
                added_at: ActiveValue::Set(1000),
                name: ActiveValue::Set(s!("Test Asset")),
                precision: ActiveValue::Set(8),
                initial_supply: ActiveValue::Set(s!("1000")),
                timestamp: ActiveValue::Set(1000),
                ..Default::default()
            })
            .unwrap();
        let asset_transfer_idx = wallet
            .database
            .set_asset_transfer(DbAssetTransferActMod {
                user_driven: ActiveValue::Set(true),
                batch_transfer_idx: ActiveValue::Set(batch_idx),
                asset_id: ActiveValue::Set(Some(asset_id.to_string())),
                transition_type: ActiveValue::Set(Some(transition)),
                ..Default::default()
            })
            .unwrap();
        wallet
            .database
            .set_transfer(DbTransferActMod {
                asset_transfer_idx: ActiveValue::Set(asset_transfer_idx),
                incoming: ActiveValue::Set(false),
                ..Default::default()
            })
            .unwrap();
        wallet.transfer_artifacts.insert(
            txid.to_string(),
            TransferArtifacts {
                signed_tx: Some(vec![1]),
                consignment_bytes: crate::HashMap::from([(asset_id.to_string(), bytes)]).into(),
                ..Default::default()
            },
        );
    }

    // A burn and a link return the consignment they sent.
    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn get_consignment_of_sent_transfers() {
        use crate::database::enums::TypeOfTransition;
        use crate::keys::generate_keys;
        use crate::wallet::offline::test_wallet::make_test_wallet_with_keys;
        use crate::wallet::{AssetFilter, TransferScope};

        let mut wallet = make_test_wallet_with_keys(generate_keys(
            crate::BitcoinNetwork::Regtest,
            crate::WitnessVersion::Taproot,
        ));
        seed_ended_without_recipient(
            &mut wallet,
            &"4".repeat(64),
            "rgb:burn",
            TypeOfTransition::Burn,
            vec![1, 2, 3],
        );
        seed_ended_without_recipient(
            &mut wallet,
            &"6".repeat(64),
            "rgb:link",
            TypeOfTransition::Link,
            vec![7],
        );

        let get = |asset_id: &str| {
            let transfers = wallet
                .list_transfers(AssetFilter::Id(asset_id.to_string()), TransferScope::All)
                .unwrap();
            wallet.get_consignment(transfers[0].idx)
        };
        assert_eq!(get("rgb:burn"), Ok(Some(vec![1, 2, 3])));
        assert_eq!(get("rgb:link"), Ok(Some(vec![7])));
        assert_eq!(
            wallet.get_consignment(999),
            Err(Error::BatchTransferNotFound { idx: 999 })
        );
    }

    #[cfg(feature = "esplora")]
    #[cfg(not(target_arch = "wasm32"))]
    fn refresh_after_restore_backup_reads_signed_tx_impl(asset_id: Option<&str>) {
        use crate::keys::generate_keys;
        use crate::utils::MemStock;
        use crate::wallet::Online;
        use crate::wallet::offline::TransferArtifacts;
        use crate::wallet::offline::test_wallet::make_test_wallet_with_keys;
        use crate::wallet::online::OnlineData;

        let txid = "1".repeat(64);
        let indexer_url = "http://127.0.0.1:1";
        let password = "pw";
        let keys = generate_keys(
            crate::BitcoinNetwork::Regtest,
            crate::WitnessVersion::Taproot,
        );

        let mut sender = make_test_wallet_with_keys(keys.clone());
        *sender.rgb_stock.borrow_mut() = Some(MemStock::default());
        let (proxy, _mock) = ack_proxy();
        let batch_idx = seed_acknowledged_transfer(&mut sender, &txid, asset_id, &proxy.url());
        // The stored TX is a sentinel: refresh rejects it only after it reads it back.
        sender.transfer_artifacts.insert(
            txid,
            TransferArtifacts {
                signed_tx: Some(vec![0xff]),
                ..Default::default()
            },
        );

        // The payload, encrypted and encoded as `backup()` does.
        let payload = sender.serialize_backup_payload().unwrap();
        let (ciphertext, pub_data) = encrypt_payload(&payload, password).unwrap();
        let backup_bytes = encode_backup(&ciphertext, &pub_data).unwrap();
        drop(sender);

        let mut rebuilt =
            wallet_from_payload(open_backup(&backup_bytes, password).unwrap(), ":memory:").unwrap();

        rebuilt.online_data = Some(OnlineData::for_test(indexer_url));
        let online = Online { id: 1 };
        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(rebuilt.refresh(online, None, vec![], true))
            .unwrap();

        let refreshed = &result[&batch_idx];
        assert!(
            matches!(&refreshed.failure, Some(Error::Internal { details }) if details.starts_with("invalid signed TX")),
            "rebuilt wallet lost the signed TX: {:?}",
            refreshed.failure
        );
    }

    #[cfg(feature = "esplora")]
    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn issue_after_restore() {
        use crate::wallet::offline::export_contract_tests::exporting_wallet;

        let password = "password";
        let wallet = exporting_wallet();
        let asset = wallet
            .issue_asset_nia(s!("NIA"), s!("Nia"), 0, vec![100])
            .unwrap();
        let backup_bytes = wallet.backup(password).unwrap();
        drop(wallet);

        let restored =
            wallet_from_payload(open_backup(&backup_bytes, password).unwrap(), ":memory:").unwrap();
        let balance = restored.get_asset_balance(asset.asset_id).unwrap();
        assert_eq!(
            (balance.settled, balance.future, balance.spendable),
            (100, 100, 100)
        );
        restored
            .issue_asset_nia(s!("NIA2"), s!("Nia 2"), 0, vec![200])
            .unwrap();
        let assets = restored.list_assets(vec![]).unwrap();
        assert_eq!(assets.nia.unwrap().len(), 2);
    }

    #[cfg(feature = "esplora")]
    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn refresh_after_restore_backup_reads_signed_tx() {
        refresh_after_restore_backup_reads_signed_tx_impl(None);
    }

    #[cfg(feature = "esplora")]
    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn refresh_after_restore_backup_reads_signed_tx_for_rgb_asset() {
        refresh_after_restore_backup_reads_signed_tx_impl(Some("rgb:test-asset"));
    }

    #[cfg(feature = "esplora")]
    #[cfg(not(target_arch = "wasm32"))]
    fn refresh_keeps_transfer_without_signed_tx_impl(asset_id: Option<&str>) {
        use crate::database::enums::TransferStatus;
        use crate::wallet::Online;
        use crate::wallet::offline::test_wallet::make_test_wallet;
        use crate::wallet::online::OnlineData;

        let txid = "1".repeat(64);
        let indexer_url = "http://127.0.0.1:1";
        // A wallet restored from a backup without artifacts, ACK already received.
        let mut wallet = make_test_wallet();
        let (proxy, _mock) = ack_proxy();
        let batch_idx = seed_acknowledged_transfer(&mut wallet, &txid, asset_id, &proxy.url());
        let seeded_expiration = wallet
            .database
            .get_db_data(false)
            .unwrap()
            .batch_transfers
            .iter()
            .find(|t| t.idx == batch_idx)
            .unwrap()
            .expiration;

        wallet.online_data = Some(OnlineData::for_test(indexer_url));
        let online = Online { id: 1 };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = rt
            .block_on(wallet.refresh(online.clone(), None, vec![], true))
            .unwrap();

        let refreshed = &result[&batch_idx];
        assert!(
            matches!(&refreshed.failure, Some(Error::MissingTransferArtifacts { txid: t }) if *t == txid),
            "unexpected failure: {:?}",
            refreshed.failure
        );
        assert_eq!(refreshed.updated_status, None);
        let batch = wallet
            .database
            .get_db_data(false)
            .unwrap()
            .batch_transfers
            .into_iter()
            .find(|t| t.idx == batch_idx)
            .unwrap();
        assert_eq!(batch.status, TransferStatus::WaitingCounterparty);
        assert_eq!(batch.expiration, seeded_expiration);
        let result = rt
            .block_on(wallet.refresh(online, None, vec![], true))
            .unwrap();
        assert!(matches!(
            &result[&batch_idx].failure,
            Some(Error::MissingTransferArtifacts { txid: t }) if *t == txid
        ));
    }

    #[cfg(feature = "esplora")]
    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn refresh_keeps_transfer_without_signed_tx() {
        refresh_keeps_transfer_without_signed_tx_impl(None);
    }

    #[cfg(feature = "esplora")]
    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn refresh_keeps_transfer_without_signed_tx_for_rgb_asset() {
        refresh_keeps_transfer_without_signed_tx_impl(Some("rgb:test-asset"));
    }

    #[cfg(feature = "esplora")]
    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn refresh_skips_and_fail_transfers_fails_expired_initiated_sends() {
        use crate::database::enums::TransferStatus;
        use crate::database::memory_db::{ActiveValue, DbBatchTransferActMod};
        use crate::wallet::offline::TransferArtifacts;
        use crate::wallet::offline::test_wallet::make_test_wallet;
        use crate::wallet::online::send_end_tests::esplora_route;
        use crate::wallet::online::{
            OnlineData, RefreshFilter, RefreshTransferStatus, fake_esplora,
        };
        use crate::wallet::{Online, Outpoint};

        // the indexer does not know the TXs
        let indexer_url = fake_esplora(esplora_route(None));
        let mut wallet = make_test_wallet();
        let (proxy, _mock) = ack_proxy();
        let mut seeded = vec![];
        for (txid, expiration) in [("1".repeat(64), 1), ("2".repeat(64), i64::MAX)] {
            let asset_id = format!("rgb:{}", &txid[..1]);
            let batch_idx =
                seed_acknowledged_transfer(&mut wallet, &txid, Some(&asset_id), &proxy.url());
            let batch_transfer = wallet
                .database
                .get_db_data(false)
                .unwrap()
                .batch_transfers
                .into_iter()
                .find(|t| t.idx == batch_idx)
                .unwrap();
            let mut updated: DbBatchTransferActMod = batch_transfer.into();
            updated.status = ActiveValue::Set(TransferStatus::Initiated);
            updated.expiration = ActiveValue::Set(Some(expiration));
            wallet.database.update_batch_transfer(&mut updated).unwrap();
            let input = Outpoint {
                txid: txid.clone(),
                vout: 0,
            };
            wallet
                .database
                .set_reserved_txos(vec![input.clone()], None, Some(batch_idx))
                .unwrap();
            wallet
                .transfer_artifacts
                .insert(txid, TransferArtifacts::default());
            seeded.push((batch_idx, input));
        }
        let [(expired_idx, _), (pending_idx, pending_input)] = <[_; 2]>::try_from(seeded).unwrap();

        wallet.online_data = Some(OnlineData::for_test(&indexer_url));
        let online = Online { id: 1 };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let filter = vec![RefreshFilter {
            status: RefreshTransferStatus::WaitingCounterparty,
            incoming: false,
        }];
        let result = rt
            .block_on(wallet.refresh(online.clone(), None, filter, true))
            .unwrap();
        assert!(result.is_empty());

        assert!(
            rt.block_on(wallet.fail_transfers(online, None, false, true))
                .unwrap()
        );
        let statuses: Vec<(i32, TransferStatus, Option<i64>)> = wallet
            .database
            .get_db_data(false)
            .unwrap()
            .batch_transfers
            .iter()
            .map(|t| (t.idx, t.status, t.expiration))
            .collect();
        // a failed batch keeps its expiration
        assert_eq!(
            statuses,
            vec![
                (expired_idx, TransferStatus::Failed, Some(1)),
                (pending_idx, TransferStatus::Initiated, Some(i64::MAX))
            ]
        );
        assert_eq!(
            wallet.get_reserved_outpoints().unwrap(),
            vec![pending_input]
        );
    }

    // The backup, which VSS shares, and the IndexedDB snapshot carry the transfer artifacts and
    // the data of the proxy v1 flow.
    #[test]
    fn vss_restore_payload_keeps_transfer_artifacts() {
        // restore_from_store uses restore_payload, so this covers the VSS path.
        use crate::BTreeSet;
        use crate::keys::generate_keys;
        use crate::utils::MemStock;
        use crate::wallet::offline::ReceivedConsignmentMeta;
        use crate::wallet::offline::TransferArtifacts;
        use crate::wallet::offline::test_wallet::make_test_wallet_with_keys;

        let txid = "2".repeat(64);
        let keys = generate_keys(
            crate::BitcoinNetwork::Regtest,
            crate::WitnessVersion::Taproot,
        );

        let mut sender = make_test_wallet_with_keys(keys.clone());
        *sender.rgb_stock.borrow_mut() = Some(MemStock::default());
        sender.transfer_artifacts.insert(
            txid.clone(),
            TransferArtifacts {
                signed_tx: Some(vec![1]),
                ..Default::default()
            },
        );
        let meta = ReceivedConsignmentMeta {
            proxy_url: Some(s!("http://127.0.0.1:3000")),
            transfer_id: Some(s!("transfer")),
            sender_transport_endpoint: s!("rpc://127.0.0.1:3000"),
            sender_pubkey: "11".repeat(32),
            consignment_hash: "22".repeat(32),
            batch: true,
        };
        let unsafe_txids = BTreeSet::from(["33".repeat(32)]);
        sender
            .received_unsafe_txids
            .insert(s!("recipient"), unsafe_txids.clone());
        sender
            .received_consignments
            .insert(s!("recipient"), vec![1, 2, 3]);
        sender
            .received_consignment_meta
            .insert(s!("recipient"), meta.clone());
        sender
            .received_signed_txs
            .insert(s!("recipient"), vec![4, 5, 6]);
        let pml = crate::wallet::offline::test_wallet::pending_mint_locks();
        sender
            .pending_mint_locks
            .insert(s!("recipient"), pml.clone());
        sender.media.borrow_mut().insert(s!("digest"), vec![7, 8]);
        let payload_json = sender.serialize_backup_payload().unwrap();

        let mut restored = make_test_wallet_with_keys(keys.clone());
        restored
            .restore_payload(parse_payload(&payload_json).unwrap())
            .unwrap();
        let mut from_snapshot = make_test_wallet_with_keys(keys);
        from_snapshot
            .restore_from_snapshot(sender.snapshot().unwrap())
            .unwrap();

        for restored in [&restored, &from_snapshot] {
            assert_eq!(
                restored
                    .transfer_artifacts
                    .get(&txid)
                    .and_then(|a| a.signed_tx.clone()),
                Some(vec![1])
            );
            assert_eq!(
                restored.received_consignments.get("recipient"),
                Some(&vec![1, 2, 3])
            );
            assert_eq!(
                restored.received_consignment_meta.get("recipient"),
                Some(&meta)
            );
            assert_eq!(
                restored.received_unsafe_txids.get("recipient"),
                Some(&unsafe_txids)
            );
            assert_eq!(
                restored.received_signed_txs.get("recipient"),
                Some(&vec![4, 5, 6])
            );
            assert_eq!(restored.pending_mint_locks.get("recipient"), Some(&pml));
            assert_eq!(restored.media.borrow().get("digest"), Some(&vec![7, 8]));
        }
    }

    // A wallet with one transfer, its artifacts and received data.
    #[cfg(feature = "esplora")]
    #[cfg(not(target_arch = "wasm32"))]
    fn wallet_with_transfer(keys: crate::keys::Keys) -> crate::wallet::Wallet {
        use crate::utils::MemStock;
        use crate::wallet::offline::TransferArtifacts;
        use crate::wallet::offline::test_wallet::make_test_wallet_with_keys;

        let mut wallet = make_test_wallet_with_keys(keys);
        *wallet.rgb_stock.borrow_mut() = Some(MemStock::default());
        seed_acknowledged_transfer(
            &mut wallet,
            &"3".repeat(64),
            Some("rgb:test-asset"),
            "rpc://127.0.0.1:1",
        );
        wallet.transfer_artifacts.insert(
            "3".repeat(64),
            TransferArtifacts {
                signed_tx: Some(vec![1]),
                ..Default::default()
            },
        );
        wallet
            .received_consignments
            .insert(s!("recipient"), vec![1, 2, 3]);
        wallet
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn backup_payload_of(keys: crate::wallet::SinglesigKeys) -> WalletBackupPayload {
        use crate::utils::MemStock;
        use crate::wallet::offline::test_wallet::make_test_wallet_with_singlesig_keys;

        let source = make_test_wallet_with_singlesig_keys(keys);
        *source.rgb_stock.borrow_mut() = Some(MemStock::default());
        serde_json::from_slice(&source.serialize_backup_payload().unwrap()).unwrap()
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn assert_failed_restore_keeps_wallet(
        wallet: &mut crate::wallet::Wallet,
        payload: &WalletBackupPayload,
    ) -> Error {
        let before = wallet.serialize_backup_payload().unwrap();

        let err = wallet
            .restore_payload(parse_payload(&serde_json::to_vec(payload).unwrap()).unwrap())
            .expect_err("restore of a broken backup succeeded");

        assert_eq!(
            wallet.serialize_backup_payload().unwrap(),
            before,
            "the failed restore changed the wallet"
        );
        err
    }

    #[cfg(feature = "esplora")]
    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn failed_restore_with_bad_rgb_store_keeps_wallet() {
        let keys = crate::keys::generate_keys(
            crate::BitcoinNetwork::Regtest,
            crate::WitnessVersion::Taproot,
        );
        let mut wallet = wallet_with_transfer(keys.clone());
        let mut payload = backup_payload_of(crate::wallet::SinglesigKeys::from_keys(&keys, None));
        payload.rgb_store = s!("not base64!");

        assert_failed_restore_keeps_wallet(&mut wallet, &payload);
    }

    #[cfg(feature = "esplora")]
    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn failed_restore_of_other_wallet_keeps_wallet() {
        use crate::keys::generate_keys;

        let mut wallet = wallet_with_transfer(generate_keys(
            crate::BitcoinNetwork::Regtest,
            crate::WitnessVersion::Taproot,
        ));
        let mut payload = backup_payload_of(crate::wallet::SinglesigKeys::from_keys(
            &generate_keys(
                crate::BitcoinNetwork::Regtest,
                crate::WitnessVersion::Taproot,
            ),
            None,
        ));
        assert!(payload.bdk_changeset.is_some());

        assert_failed_restore_keeps_wallet(&mut wallet, &payload);

        payload.bdk_changeset = None;
        assert_failed_restore_keeps_wallet(&mut wallet, &payload);
    }

    #[cfg(feature = "esplora")]
    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn restore_backup_refuses_changed_settings() {
        let keys = crate::keys::generate_keys(
            crate::BitcoinNetwork::Regtest,
            crate::WitnessVersion::Taproot,
        );
        let mut wallet = wallet_with_transfer(keys.clone());
        let payload = backup_payload_of(crate::wallet::SinglesigKeys::from_keys(&keys, Some(1)));

        let err = assert_failed_restore_keeps_wallet(&mut wallet, &payload);

        assert!(
            matches!(
                &err,
                Error::WalletSettingMismatch { setting, expected, provided }
                    if setting == "vanilla_keychain" && expected == "1" && provided == "0"
            ),
            "{err:?}"
        );

        let mut payload = backup_payload_of(crate::wallet::SinglesigKeys::from_keys(&keys, None));
        payload.manifest.bitcoin_network = crate::BitcoinNetwork::Signet;

        let err = assert_failed_restore_keeps_wallet(&mut wallet, &payload);

        assert!(matches!(err, Error::BitcoinNetworkMismatch), "{err:?}");
    }

    #[cfg(not(target_arch = "wasm32"))]
    use crate::wallet::backup_store::{StoreFuture, StoredValue};

    /// An in-memory store that follows the `KvStore` contract. Clones share the data.
    #[cfg(not(target_arch = "wasm32"))]
    #[derive(Clone, Default)]
    struct MemKvStore(
        Rc<std::cell::RefCell<std::collections::BTreeMap<(String, String), StoredValue>>>,
    );

    #[cfg(not(target_arch = "wasm32"))]
    impl KvStore for MemKvStore {
        fn read<'a>(
            &'a self,
            namespace: &'a str,
            key: &'a str,
        ) -> StoreFuture<'a, Option<StoredValue>> {
            let entry = self
                .0
                .borrow()
                .get(&(namespace.to_string(), key.to_string()))
                .cloned();
            Box::pin(async move { Ok(entry) })
        }

        fn write<'a>(
            &'a self,
            namespace: &'a str,
            key: &'a str,
            value: Vec<u8>,
            expected_version: Option<i64>,
        ) -> StoreFuture<'a, i64> {
            Box::pin(async move {
                let mut data = self.0.borrow_mut();
                let k = (namespace.to_string(), key.to_string());
                let cur = data.get(&k).map(|v| v.version);
                if cur != expected_version {
                    return Err(Error::BackupStoreVersionConflict {
                        details: s!("version"),
                    });
                }
                let version = cur.unwrap_or(0) + 1;
                data.insert(k, StoredValue { value, version });
                crate::utils::fault_point("write_response")?;
                Ok(version)
            })
        }

        fn remove<'a>(
            &'a self,
            namespace: &'a str,
            key: &'a str,
            _version: Option<i64>,
        ) -> StoreFuture<'a, ()> {
            self.0
                .borrow_mut()
                .remove(&(namespace.to_string(), key.to_string()));
            Box::pin(async { Ok(()) })
        }

        fn list<'a>(&'a self, _namespace: &'a str) -> StoreFuture<'a, Vec<String>> {
            unreachable!()
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn wallet_on(
        keys: &crate::keys::Keys,
        network: crate::BitcoinNetwork,
        store: &MemKvStore,
    ) -> crate::wallet::Wallet {
        use crate::utils::MemStock;
        use crate::wallet::offline::test_wallet::make_test_wallet_on_network;

        let mut wallet = make_test_wallet_on_network(
            crate::wallet::SinglesigKeys::from_keys(keys, None),
            network,
        );
        *wallet.rgb_stock.borrow_mut() = Some(MemStock::default());
        wallet.configure_backup_store(
            Box::new(store.clone()),
            "mem",
            SecretKey::from_slice(&[1; 32]).unwrap(),
        );
        wallet
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn backup_store_keeps_one_backup_per_network() {
        use crate::BitcoinNetwork::{Regtest, Signet};
        use crate::block_on;

        let keys = crate::keys::generate_keys(Regtest, crate::WitnessVersion::Taproot);
        let store = MemKvStore::default();
        let r = wallet_on(&keys, Regtest, &store);
        r.media.borrow_mut().insert(s!("regtest"), vec![1]);
        r.update_backup_info(false).unwrap();
        block_on(r.backup_to_store()).unwrap();

        let mut s = wallet_on(&keys, Signet, &store);
        assert!(!block_on(s.backup_store_info()).unwrap().backup_exists);
        assert!(matches!(
            block_on(s.restore_from_store()),
            Err(Error::BackupNotFound)
        ));
        s.media.borrow_mut().insert(s!("signet"), vec![2]);
        block_on(s.backup_to_store()).unwrap();

        let fp = &keys.master_fingerprint;
        assert_eq!(
            store.0.borrow().keys().cloned().collect::<Vec<_>>(),
            [
                (s!("backup"), format!("wallet/{fp}/Regtest")),
                (s!("backup"), format!("wallet/{fp}/Signet")),
            ]
        );
        for (network, own, other) in [
            (Regtest, "regtest", "signet"),
            (Signet, "signet", "regtest"),
        ] {
            let mut w = wallet_on(&keys, network, &store);
            let id = w.backup_target().unwrap().id.clone();
            for label in [id.as_str(), "other"] {
                w.backup_attempts
                    .borrow_mut()
                    .insert(label.to_string(), vec![s!("ab")]);
            }
            block_on(w.restore_from_store()).unwrap();
            assert!(!w.backup_attempts.borrow().contains_key(&id), "{network}");
            assert_eq!(w.backup_attempts.borrow()["other"], [s!("ab")]);
            // The attempt of another store does not ask for an upload.
            assert!(!block_on(w.backup_store_info()).unwrap().backup_required);
            assert_eq!(block_on(w.ensure_initial_backup()).unwrap(), None);
            assert!(w.media.borrow().contains_key(own), "{network}");
            assert!(!w.media.borrow().contains_key(other), "{network}");
        }
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn backup_store_refuses_other_network() {
        use crate::BitcoinNetwork::{Regtest, Signet};
        use crate::block_on;

        let keys = crate::keys::generate_keys(Regtest, crate::WitnessVersion::Taproot);
        let store = MemKvStore::default();
        block_on(wallet_on(&keys, Regtest, &store).backup_to_store()).unwrap();
        let mut s = wallet_on(&keys, Signet, &store);
        block_on(s.backup_to_store()).unwrap();
        {
            let fp = &keys.master_fingerprint;
            let mut data = store.0.borrow_mut();
            let regtest = data[&(s!("backup"), backup_key(fp, Regtest))].value.clone();
            let signet = data
                .get_mut(&(s!("backup"), backup_key(fp, Signet)))
                .unwrap();
            signet.value = regtest;
            signet.version += 1;
        }
        let before = s.serialize_backup_payload().unwrap();
        let versions = s.backup_versions.borrow().clone();

        let err = block_on(s.restore_from_store()).unwrap_err();

        assert!(matches!(err, Error::BitcoinNetworkMismatch), "{err:?}");
        assert_eq!(err.to_string(), "Bitcoin network mismatch");
        assert_eq!(s.serialize_backup_payload().unwrap(), before);
        assert_eq!(*s.backup_versions.borrow(), versions);
    }
    // Upload once, then move the stored version, so that the store rejects the next write.
    #[cfg(not(target_arch = "wasm32"))]
    fn wallet_after_upload() -> (
        crate::wallet::Wallet,
        crate::database::memory_db::DbBackupInfo,
    ) {
        use crate::block_on;

        let keys = crate::keys::generate_keys(
            crate::BitcoinNetwork::Regtest,
            crate::WitnessVersion::Taproot,
        );
        let store = MemKvStore::default();
        let w = wallet_on(&keys, crate::BitcoinNetwork::Regtest, &store);
        block_on(w.backup_to_store()).unwrap();
        let done = w.database.get_backup_info().unwrap().unwrap();
        for stored in store.0.borrow_mut().values_mut() {
            stored.version += 1;
        }
        (w, done)
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn failed_upload_keeps_last_backup_record() {
        use crate::block_on;

        let (w, done) = wallet_after_upload();
        assert!(block_on(w.backup_to_store()).is_err());
        assert_eq!(w.database.get_backup_info().unwrap().unwrap(), done);
        assert!(!w.backup_info().unwrap());
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn failed_upload_after_change_needs_backup() {
        use crate::block_on;

        let (w, done) = wallet_after_upload();
        w.update_backup_info(false).unwrap();
        assert!(block_on(w.backup_to_store()).is_err());
        assert!(w.backup_info().unwrap());
        assert_eq!(
            w.database
                .get_backup_info()
                .unwrap()
                .unwrap()
                .last_backup_timestamp,
            done.last_backup_timestamp
        );
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn failed_backup_keeps_last_backup_record() {
        use crate::block_on;
        use crate::utils::MemStock;
        use crate::wallet::offline::test_wallet::make_test_wallet;

        let keys = crate::keys::generate_keys(
            crate::BitcoinNetwork::Regtest,
            crate::WitnessVersion::Taproot,
        );
        let regtest = crate::BitcoinNetwork::Regtest;

        // local, after a good backup
        let w = make_test_wallet();
        *w.rgb_stock.borrow_mut() = Some(MemStock::default());
        w.backup("pw").unwrap();
        let done = w.database.get_backup_info().unwrap();
        *w.rgb_stock.borrow_mut() = None;
        assert!(w.backup("pw").is_err());
        assert_eq!(w.database.get_backup_info().unwrap(), done);
        assert!(!w.backup_info().unwrap());

        // local, never backed up
        let w = make_test_wallet();
        assert!(w.backup("pw").is_err());
        assert!(w.database.get_backup_info().unwrap().is_none());

        // VSS, after a good upload
        let w = wallet_on(&keys, regtest, &MemKvStore::default());
        block_on(w.backup_to_store()).unwrap();
        let done = w.database.get_backup_info().unwrap();
        *w.rgb_stock.borrow_mut() = None;
        assert!(block_on(w.backup_to_store()).is_err());
        assert_eq!(w.database.get_backup_info().unwrap(), done);
        assert!(!w.backup_info().unwrap());
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn backup_store_oversized_blob_is_invalid_backup() {
        use crate::BitcoinNetwork::Regtest;
        use crate::block_on;

        let keys = crate::keys::generate_keys(Regtest, crate::WitnessVersion::Taproot);
        let store = MemKvStore::default();
        store.0.borrow_mut().insert(
            (s!("backup"), backup_key(&keys.master_fingerprint, Regtest)),
            StoredValue {
                value: vec![1; vss_client_lib::MAX_BLOB_LEN + 1],
                version: 1,
            },
        );
        let mut w = wallet_on(&keys, Regtest, &store);
        assert_eq!(
            block_on(w.restore_from_store()).unwrap_err(),
            Error::InvalidBackup
        );
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn backup_store_upload_after_lost_response() {
        use crate::BitcoinNetwork::Regtest;
        use crate::block_on;

        let keys = crate::keys::generate_keys(Regtest, crate::WitnessVersion::Taproot);
        let store = MemKvStore::default();
        let w = wallet_on(&keys, Regtest, &store);
        let id = w.backup_target().unwrap().id.clone();
        assert_eq!(block_on(w.backup_to_store()).unwrap(), 1);
        w.update_backup_info(false).unwrap();
        let pre = w.database.get_backup_info().unwrap();
        crate::utils::FAULT.with(|f| f.set(Some("write_response")));

        let err = block_on(w.backup_to_store()).unwrap_err();

        assert!(matches!(err, Error::Internal { .. }), "{err:?}");
        let stored = store.0.borrow().values().next().unwrap().clone();
        assert_eq!(stored.version, 2);
        assert_eq!(
            w.backup_attempts.borrow()[&id],
            [vss_client_lib::backup::blob_id(&stored.value).unwrap()]
        );
        assert_eq!(w.backup_versions.borrow()[&id], 1);
        assert_eq!(w.database.get_backup_info().unwrap(), pre);
        assert!(w.backup_info().unwrap());

        assert_eq!(block_on(w.backup_to_store()).unwrap(), 3);
        assert!(!w.backup_attempts.borrow().contains_key(&id));
        assert!(!w.backup_info().unwrap());
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn backup_store_first_upload_after_lost_response() {
        use crate::BitcoinNetwork::Regtest;
        use crate::block_on;

        let keys = crate::keys::generate_keys(Regtest, crate::WitnessVersion::Taproot);
        // With a record, a local backup completes after each failed upload.
        for record in [false, true] {
            let w = wallet_on(&keys, Regtest, &MemKvStore::default());
            if record {
                w.update_backup_info(true).unwrap();
                w.update_backup_info(false).unwrap();
            }
            let status = || {
                let info = block_on(w.backup_store_info()).unwrap();
                (info.server_version, info.backup_required)
            };
            assert_eq!(status(), (None, record));
            // The second upload settles the first attempt, then loses its response too.
            for stored in [1, 2] {
                crate::utils::FAULT.with(|f| f.set(Some("write_response")));

                assert!(block_on(w.ensure_initial_backup()).is_err());

                assert_eq!(w.database.get_backup_info().unwrap().is_some(), record);
                if record {
                    w.update_backup_info(true).unwrap();
                    assert!(!w.backup_info().unwrap());
                }
                assert_eq!(status(), (Some(stored), true));
            }
            let id = &w.backup_target().unwrap().id;
            assert_eq!(w.backup_versions.borrow()[id], 1);
            assert_eq!(block_on(w.ensure_initial_backup()).unwrap(), Some(3));
            assert_eq!(status(), (Some(3), false));
        }
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn vss_store_label_ignores_trailing_slashes() {
        let mut a = crate::wallet::offline::test_wallet::make_test_wallet();
        let mut b = crate::wallet::offline::test_wallet::make_test_wallet();
        let config = |url: &str| {
            VssBackupConfig::new(
                url.to_string(),
                s!("store"),
                SecretKey::from_slice(&[1; 32]).unwrap(),
                SecretKey::from_slice(&[2; 32]).unwrap(),
            )
        };
        a.configure_vss_backup(&config("https://vss.invalid/vss/"));
        b.configure_vss_backup(&config("https://vss.invalid/vss"));
        assert_eq!(a.backup_target().unwrap().id, b.backup_target().unwrap().id);
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn vss_backup_refuses_equal_keys_and_plain_http() {
        use crate::BitcoinNetwork::Regtest;
        use crate::block_on;

        let keys = crate::keys::generate_keys(Regtest, crate::WitnessVersion::Taproot);
        let key = |b| SecretKey::from_slice(&[b; 32]).unwrap();
        for (url, encryption_key, text) in [
            (
                "https://vss.invalid/vss",
                key(1),
                "Invalid request: encryption key equals the signing key",
            ),
            (
                "http://vss.invalid/vss",
                key(2),
                "Invalid request: server URL is not https and not loopback",
            ),
        ] {
            let mut w = wallet_on(&keys, Regtest, &MemKvStore::default());
            w.update_backup_info(false).unwrap();
            let info = w.database.get_backup_info().unwrap();
            w.configure_vss_backup(&VssBackupConfig::new(
                url.to_string(),
                s!("store"),
                key(1),
                encryption_key,
            ));
            let want = Error::BackupStoreError {
                details: text.to_string(),
            };
            // The second upload first reads the stored attempt.
            assert_eq!(block_on(w.backup_to_store()).unwrap_err(), want);
            assert_eq!(block_on(w.backup_to_store()).unwrap_err(), want);
            assert_eq!(block_on(w.backup_store_info()).unwrap_err(), want);
            assert_eq!(block_on(w.restore_from_store()).unwrap_err(), want);
            assert_eq!(w.database.get_backup_info().unwrap(), info);
        }
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn backup_store_failed_flush_sends_nothing() {
        use crate::BitcoinNetwork::Regtest;
        use crate::block_on;
        use crate::utils::FAULT;

        let keys = crate::keys::generate_keys(Regtest, crate::WitnessVersion::Taproot);
        let store = MemKvStore::default();
        let w = wallet_on(&keys, Regtest, &store);
        assert_eq!(block_on(w.backup_to_store()).unwrap(), 1);
        let stored = store.0.borrow().clone();
        w.update_backup_info(false).unwrap();
        let pre = w.database.get_backup_info().unwrap();
        FAULT.with(|f| f.set(Some("flush")));

        assert!(block_on(w.backup_to_store()).is_err());

        FAULT.with(|f| f.set(None));
        assert_eq!(*store.0.borrow(), stored);
        assert_eq!(w.database.get_backup_info().unwrap(), pre);
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn backup_store_info_refuses_version_above_limit() {
        use crate::BitcoinNetwork::Regtest;
        use crate::block_on;

        let keys = crate::keys::generate_keys(Regtest, crate::WitnessVersion::Taproot);
        let store = MemKvStore::default();
        let mut w = wallet_on(&keys, Regtest, &store);
        assert_eq!(block_on(w.backup_to_store()).unwrap(), 1);
        let slot = store.0.borrow().keys().next().unwrap().clone();
        let max = vss_client_lib::MAX_VERSION;
        store.0.borrow_mut().get_mut(&slot).unwrap().version = max;
        let info = block_on(w.backup_store_info()).unwrap();
        assert_eq!(info.server_version, Some(max));
        let id = w.backup_store.as_ref().unwrap().id.clone();
        w.backup_versions.borrow_mut().insert(id, max);
        assert_eq!(
            block_on(w.backup_to_store()).unwrap_err(),
            Error::BackupStoreError {
                details: s!("backup store version overflow")
            }
        );
        store.0.borrow_mut().get_mut(&slot).unwrap().version = max + 1;
        assert!(matches!(
            block_on(w.backup_store_info()),
            Err(Error::BackupStoreError { .. })
        ));
        assert!(matches!(
            block_on(w.restore_from_store()),
            Err(Error::BackupStoreError { .. })
        ));
    }
}
