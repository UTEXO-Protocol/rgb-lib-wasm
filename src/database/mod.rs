pub(crate) mod memory_db;
pub(crate) mod rgb_store;

use super::*;

#[cfg(all(test, target_arch = "wasm32"))]
pub(crate) use crate::database::memory_db::DbWalletTransaction;
pub(crate) use crate::database::memory_db::{
    ActiveValue, DbAsset, DbAssetActMod, DbAssetTransfer, DbAssetTransferActMod, DbBackupInfo,
    DbBatchTransfer, DbBatchTransferActMod, DbColoring, DbColoringActMod, DbInvoice,
    DbInvoiceActMod, DbMedia, DbMediaActMod, DbPendingWitnessScriptActMod, DbReservedTxo, DbToken,
    DbTokenActMod, DbTokenMedia, DbTokenMediaActMod, DbTransfer, DbTransferActMod,
    DbTransferTransportEndpoint, DbTransferTransportEndpointActMod, DbTransportEndpoint,
    DbTransportEndpointActMod, DbTxo, DbTxoActMod, DbWalletTransactionActMod,
};

#[derive(Clone, Debug)]
pub(crate) struct DbAssetTransferData {
    pub(crate) asset_transfer: DbAssetTransfer,
    pub(crate) transfers: Vec<DbTransfer>,
}

impl DbBatchTransfer {
    #[cfg_attr(not(feature = "esplora"), allow(dead_code))]
    pub(crate) fn incoming(
        &self,
        asset_transfers: &[DbAssetTransfer],
        transfers: &[DbTransfer],
    ) -> Result<bool, Error> {
        let asset_transfer_ids: Vec<i32> = asset_transfers
            .iter()
            .filter(|t| t.batch_transfer_idx == self.idx)
            .map(|t| t.idx)
            .collect();
        Ok(transfers
            .iter()
            .filter(|t| asset_transfer_ids.contains(&t.asset_transfer_idx))
            .all(|t| t.incoming))
    }

    pub(crate) fn get_asset_transfers(
        &self,
        asset_transfers: &[DbAssetTransfer],
    ) -> Result<Vec<DbAssetTransfer>, InternalError> {
        Ok(asset_transfers
            .iter()
            .filter(|&t| t.batch_transfer_idx == self.idx)
            .cloned()
            .collect())
    }

    #[cfg_attr(not(feature = "esplora"), allow(dead_code))]
    pub(crate) fn get_transfers(
        &self,
        asset_transfers: &[DbAssetTransfer],
        transfers: &[DbTransfer],
    ) -> Result<DbBatchTransferData, InternalError> {
        let asset_transfers = self.get_asset_transfers(asset_transfers)?;
        let mut asset_transfers_data = vec![];
        for asset_transfer in asset_transfers {
            let transfers: Vec<DbTransfer> = transfers
                .iter()
                .filter(|&t| asset_transfer.idx == t.asset_transfer_idx)
                .cloned()
                .collect();
            asset_transfers_data.push(DbAssetTransferData {
                asset_transfer,
                transfers,
            })
        }
        Ok(DbBatchTransferData {
            asset_transfers_data,
        })
    }

    pub(crate) fn failed(&self) -> bool {
        self.status.failed()
    }

    /// Whether the transfer expiration has passed at `now`.
    #[cfg_attr(not(feature = "esplora"), allow(dead_code))]
    pub(crate) fn is_expired(&self, now: i64) -> bool {
        self.expiration.is_some_and(|expiration| expiration < now)
    }

    /// Whether the transfer expiration has passed at `now` by more than `margin` seconds, so it
    /// has passed for a counterparty whose clock is up to `margin` seconds behind this wallet's too.
    #[cfg_attr(not(feature = "esplora"), allow(dead_code))]
    pub(crate) fn is_expired_with_margin(&self, now: i64, margin: u32) -> bool {
        self.expiration
            .is_some_and(|expiration| expiration.saturating_add(i64::from(margin)) < now)
    }

    #[cfg_attr(not(feature = "esplora"), allow(dead_code))]
    pub(crate) fn waiting(&self) -> bool {
        self.status.waiting()
    }

    pub(crate) fn waiting_confirmations(&self) -> bool {
        self.status.waiting_confirmations()
    }

    #[cfg_attr(not(feature = "esplora"), allow(dead_code))]
    pub(crate) fn is_fallible(&self) -> bool {
        self.status.is_fallible()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct DbBatchTransferData {
    pub(crate) asset_transfers_data: Vec<DbAssetTransferData>,
}

impl DbColoring {
    pub(crate) fn incoming(&self) -> bool {
        ColoringType::INCOMING.contains(&self.r#type)
    }
}

pub(crate) struct DbData {
    pub(crate) batch_transfers: Vec<DbBatchTransfer>,
    pub(crate) asset_transfers: Vec<DbAssetTransfer>,
    pub(crate) transfers: Vec<DbTransfer>,
    pub(crate) colorings: Vec<DbColoring>,
    pub(crate) txos: Vec<DbTxo>,
}

impl DbInvoice {
    /// Whether the invoice can still receive transfers.
    /// Until the deadline, a transfer created before expiration can still be discovered.
    pub(crate) fn live(&self, now: i64) -> bool {
        now < self.deadline
    }
}

impl DbTransfer {
    /// Whether the receive uses the out-of-band exchange: its invoice has no transports.
    pub(crate) fn uses_out_of_band_exchange(&self) -> bool {
        self.invoice_string
            .as_deref()
            .and_then(|s| RgbInvoice::from_str(s).ok())
            .map(|invoice| invoice.transports.is_empty())
            .unwrap_or(false)
    }

    pub(crate) fn related_transfers(
        &self,
        asset_transfers: &[DbAssetTransfer],
        batch_transfers: &[DbBatchTransfer],
    ) -> Result<(DbAssetTransfer, DbBatchTransfer), InternalError> {
        let asset_transfer = asset_transfers
            .iter()
            .find(|t| t.idx == self.asset_transfer_idx)
            .expect("transfer should be connected to an asset transfer");
        let batch_transfer = batch_transfers
            .iter()
            .find(|t| t.idx == asset_transfer.batch_transfer_idx)
            .expect("asset transfer should be connected to a batch transfer");

        Ok((asset_transfer.clone(), batch_transfer.clone()))
    }
}

impl DbTxo {
    pub(crate) fn outpoint(&self) -> Outpoint {
        Outpoint {
            txid: self.txid.to_string(),
            vout: self.vout,
        }
    }
}

impl From<DbTxo> for BdkOutPoint {
    fn from(x: DbTxo) -> BdkOutPoint {
        BdkOutPoint::from_str(&x.outpoint().to_string())
            .expect("DB should contain a valid outpoint")
    }
}

impl From<LocalOutput> for DbTxoActMod {
    fn from(x: LocalOutput) -> DbTxoActMod {
        DbTxoActMod {
            idx: ActiveValue::NotSet,
            txid: ActiveValue::Set(x.outpoint.txid.to_string()),
            vout: ActiveValue::Set(x.outpoint.vout),
            btc_amount: ActiveValue::Set(x.txout.value.to_sat().to_string()),
            spent: ActiveValue::Set(x.is_spent),
            exists: ActiveValue::Set(true),
            pending_witness: ActiveValue::Set(false),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct LocalTransportEndpoint {
    pub transport_type: TransportType,
    pub endpoint: String,
    pub used: bool,
    pub usable: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct LocalUnspent {
    /// Database UTXO
    pub utxo: DbTxo,
    /// RGB allocations on the UTXO
    pub rgb_allocations: Vec<LocalRgbAllocation>,
    /// Number of pending blind receive operations
    pub pending_blinded: u32,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct LocalWitnessData {
    pub amount_sat: u64,
    pub blinding: Option<u64>,
    pub vout: u32,
}

impl std::fmt::Debug for LocalWitnessData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalWitnessData")
            .field("amount_sat", &self.amount_sat)
            .field("blinding", &self.blinding.as_ref().map(|_| crate::REDACTED))
            .field("vout", &self.vout)
            .finish()
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) enum LocalRecipientData {
    Blind(SecretSeal),
    Witness(LocalWitnessData),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct LocalRecipient {
    pub recipient_id: String,
    pub local_recipient_data: LocalRecipientData,
    pub assignment: Assignment,
    pub transport_endpoints: Vec<LocalTransportEndpoint>,
    /// Recipient's Ed25519 public key, empty when the recipient has no proxy
    pub public_key: Vec<u8>,
    pub encryption: Encryption,
    /// Invoice expiration (UTC unix seconds), `None` when the recipient has no proxy
    pub invoice_expiration: Option<i64>,
}

#[cfg(feature = "esplora")]
impl LocalRecipient {
    /// The IDs of the invoice and of the transfer to it on the proxy, given the hex-encoded pubkey
    /// of the sender operation.
    pub(crate) fn proxy_ids(&self, sender_pk_hex: &str) -> (String, String) {
        let invoice_id = invoice_id(&self.recipient_id, &hex::encode(&self.public_key));
        let transfer_id = transfer_id(&invoice_id, sender_pk_hex);
        (invoice_id, transfer_id)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) struct LocalRgbAllocation {
    /// Asset ID
    pub asset_id: Option<String>,
    /// RGB assignment
    pub assignment: Assignment,
    /// The status of the transfer that produced the RGB allocation
    pub status: TransferStatus,
    /// Defines if the allocation is incoming
    pub incoming: bool,
    /// Defines if the allocation is on a spent TXO
    pub txo_spent: bool,
}

impl LocalRgbAllocation {
    pub(crate) fn settled(&self) -> bool {
        !self.status.failed()
            && ((!self.txo_spent && self.incoming && self.status.settled())
                || (self.txo_spent && !self.incoming && self.status.waiting_confirmations()))
    }

    pub(crate) fn future(&self) -> bool {
        !self.txo_spent && self.incoming && !self.status.failed() && !self.settled()
    }
}

#[derive(Debug)]
pub(crate) struct TransferData {
    pub(crate) kind: TransferKind,
    pub(crate) status: TransferStatus,
    pub(crate) batch_transfer_idx: i32,
    pub(crate) assignments: Vec<Assignment>,
    pub(crate) txid: Option<String>,
    pub(crate) receive_utxo: Option<Outpoint>,
    pub(crate) change_utxos: Vec<Outpoint>,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
    pub(crate) expiration: Option<i64>,
    pub(crate) psbt: Option<Vec<u8>>,
}

pub(crate) mod enums;
