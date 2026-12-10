//! RGB wallet
//!
//! This module defines the [`Wallet`] related modules.

pub(crate) mod backup;
pub mod backup_store;
pub(crate) mod idb_store;
pub(crate) mod memory_store;
pub(crate) mod offline;
#[cfg(feature = "esplora")]
pub(crate) mod online;
pub mod rust_only;
#[cfg(all(test, target_arch = "wasm32"))]
mod test_address_reuse;
#[cfg(all(test, target_arch = "wasm32"))]
mod test_bfa;
#[cfg(all(test, target_arch = "wasm32"))]
mod test_burn;
#[cfg(all(test, target_arch = "wasm32"))]
mod test_import;
#[cfg(all(test, target_arch = "wasm32"))]
mod test_invoice_reuse;
#[cfg(all(test, target_arch = "wasm32"))]
mod test_link;
#[cfg(all(test, target_arch = "wasm32"))]
mod test_mint;
#[cfg(all(test, target_arch = "wasm32"))]
mod test_persistence;
#[cfg(all(test, target_arch = "wasm32"))]
mod test_receive;
#[cfg(all(test, target_arch = "wasm32"))]
mod test_send;
#[cfg(all(test, target_arch = "wasm32"))]
mod test_uda_cfa;
#[cfg(all(test, target_arch = "wasm32"))]
mod test_vanilla;
pub mod utils;
pub mod vss;

pub use crate::database::enums::{TypeOfAssignment, TypeOfTransition};
pub use crate::no_wallet::{
    ConsignmentValidation, ValidatedWitness, ValidationOptions, ValidationWarning,
    WitnessValidationStatus,
};
#[cfg(feature = "esplora")]
pub use crate::no_wallet::{IndexerConfig, IndexerProtocol, SpvProofFill, WitnessWithoutProof};
pub use crate::no_wallet::{
    Invoice, InvoiceData, Outpoint, RecipientInfo, RecipientType, RgbInputInfo, RgbInspection,
    RgbOperationInfo, RgbOutputInfo, RgbTransitionInfo, TransitionGlobal, TransitionMetadata,
    TransportEndpoint,
};
pub use backup::restore_backup;
pub use offline::*;
#[cfg(feature = "esplora")]
pub use online::*;

use super::*;
