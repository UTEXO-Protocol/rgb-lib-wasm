//! The rgb-lib paths of the supported features resolve in this crate.
#![allow(unused_imports)]

use std::marker::PhantomData;

mod root {
    use rgb_lib_wasm::{
        AssetSchema, Assignment, AssignmentType, BitcoinNetwork, BridgeLocation, BuilderSeal,
        ChainNet, Claim, ClaimResolverError, CloseMethod, ConsignmentExt, ContractId, Encryption,
        Error, EvmAddress, EvmContract, Fascia, FileContent, Genesis, GraphSeal, LoadError, LockId,
        OpId, Opout, ResolveClaim, ResolveSpvProof, ResolveWitness, RetrievedSpvProofs,
        RgbTransfer, RgbTxid, SchemaId, SpvProof, TransferStatus, TransportType, TypeOfAssignment,
        TypeOfTransition, UpdateRes, WalletTransactionType, WitnessBundle, WitnessOrd, WitnessPos,
        WitnessResolverError, WitnessStatus, bdk_wallet, bitcoin,
    };
}

mod keys {
    use rgb_lib_wasm::keys::{Keys, WitnessVersion, generate_keys, restore_keys};
}

mod no_wallet {
    use rgb_lib_wasm::no_wallet::{
        BitcoinNetwork, BundleFilter, ConsignmentInspection, EvmRejectList, EvmRejectListEntry,
        IndexerConfig, IndexerProtocol, Invoice, InvoiceData, Opout, Outpoint, RecipientInfo,
        RecipientType, RejectListSource, ResolveRejectList, RgbBridgeLocationInfo,
        RgbEvmContractInfo, RgbGenesisInfo, RgbInputInfo, RgbInspection, RgbMediaInfo,
        RgbOperationInfo, RgbOutputInfo, RgbRejectListInfo, RgbTransitionInfo, SpvProofFill,
        TransitionGlobal, TransitionMetadata, TransportEndpoint, WitnessWithoutProof,
        fill_spv_proofs, inspect_consignment, inspect_fascia, recipient_id_from_script_buf,
        script_buf_from_recipient_id, validate_consignment_with_resolver,
    };
}

mod wallet {
    use rgb_lib_wasm::wallet::rust_only::{
        AssetBeneficiariesMap, AssetColoringInfo, ColoringInfo, check_proxy_url, load_fascia,
    };
    use rgb_lib_wasm::wallet::utils::{
        get_account_data, recipient_id_from_script_buf, script_buf_from_recipient_id,
    };
    use rgb_lib_wasm::wallet::{
        Address, AssetBFA, AssetFilter, AssetIFA, AssetNIA, Assets, AssignmentsCollection, Balance,
        BlockTime, BtcBalance, BurnBeginResult, BurnDetails, DatabaseType, EvmChain, IndexerConfig,
        IndexerProtocol, InflateBeginResult, InflateDetails, Invoice, InvoiceData, LinkBeginResult,
        LinkDetails, MAX_EXPIRATION_SECS, Media, Metadata, MintBeginResult, MintDetails, Online,
        OnlineOptions, OperationResult, Outpoint, PendingVanillaTx, PsbtInputInfo, PsbtInspection,
        PsbtOutputInfo, ReceiveData, ReceivedMint, Recipient, RecipientInfo, RecipientType,
        RefreshFilter, RefreshResult, RefreshTransferStatus, RefreshedTransfer, RgbAllocation,
        RgbInputInfo, RgbInspection, RgbOperationInfo, RgbOutputInfo, RgbTransitionInfo,
        SendBeginResult, SendDetails, SinglesigKeys, SpvProofFill, SyncKeychain, SyncOptions,
        SyncStrategy, Transaction, TransactionType, Transfer, TransferKind, TransferScope,
        TransferTransportEndpoint, TransitionGlobal, TransitionMetadata, TransportEndpoint,
        TypeOfAssignment, TypeOfTransition, Unspent, Utxo, Wallet, WalletData, WalletDescriptors,
        WitnessData, WitnessWithoutProof, check_indexer_url, restore_backup,
    };
}

struct Probe<T>(PhantomData<T>);

trait Lacks {
    fn has_hash(&self) -> bool {
        false
    }
    fn has_partial_eq(&self) -> bool {
        false
    }
}

impl<T> Lacks for Probe<T> {}

impl<T: std::hash::Hash> Probe<T> {
    fn has_hash(&self) -> bool {
        true
    }
}

impl<T: PartialEq> Probe<T> {
    fn has_partial_eq(&self) -> bool {
        true
    }
}

fn probe<T>() -> Probe<T> {
    Probe(PhantomData)
}

fn derives<B: Default, BB: Default + Eq, R: Eq, T: PartialEq, O: Copy>() {}

#[test]
fn rgb_lib_paths_resolve() {
    use rgb_lib_wasm::wallet::{
        AssetNIA, Balance, BtcBalance, Online, PendingVanillaTx, ReceiveData, TransactionType,
    };

    derives::<Balance, BtcBalance, ReceiveData, TransactionType, Online>();
    assert!(!probe::<AssetNIA>().has_hash());
    assert!(!probe::<PendingVanillaTx>().has_partial_eq());
    // check that the probe finds derives that exist
    assert!(probe::<Balance>().has_hash());
    assert!(probe::<Balance>().has_partial_eq());
}
