//! The rgb-lib paths of the supported features resolve in this crate.
#![allow(unused_imports)]

use std::marker::PhantomData;

mod root {
    use rgb_lib_wasm::{
        AssetSchema, Assignment, AssignmentType, BitcoinNetwork, BridgeLocation, BuilderSeal,
        ChainNet, Claim, ClaimResolverError, CloseMethod, ConsignmentExt, ContractId, Encryption,
        Error, EvmAddress, EvmContract, Fascia, FileContent, Genesis, GraphSeal, LoadError, LockId,
        OpId, Opout, ReceiveAmountPolicy, ResolveClaim, ResolveSpvProof, ResolveWitness,
        RetrievedSpvProofs, RgbTransfer, RgbTxid, SchemaId, SpvProof, TransferStatus,
        TransportType, TypeOfAssignment, TypeOfTransition, UpdateRes, WalletTransactionType,
        WitnessBundle, WitnessOrd, WitnessPos, WitnessResolverError, WitnessStatus, bdk_wallet,
        bitcoin,
    };
}

mod keys {
    use rgb_lib_wasm::keys::{Keys, WitnessVersion, generate_keys, restore_keys};
}

mod no_wallet {
    use rgb_lib_wasm::no_wallet::{
        BitcoinNetwork, BundleFilter, ConsignmentInspection, ConsignmentValidation, EvmRejectList,
        EvmRejectListEntry, Invoice, InvoiceData, Opout, Outpoint, RecipientInfo, RecipientType,
        RejectListSource, ResolveRejectList, RgbBridgeLocationInfo, RgbEvmContractInfo,
        RgbGenesisInfo, RgbInputInfo, RgbInspection, RgbMediaInfo, RgbOperationInfo, RgbOutputInfo,
        RgbRejectListInfo, RgbTransitionInfo, TransitionGlobal, TransitionMetadata,
        TransportEndpoint, ValidatedWitness, ValidationOptions, ValidationWarning,
        WitnessValidationStatus, inspect_consignment, inspect_fascia, recipient_id_from_script_buf,
        script_buf_from_recipient_id, validate_consignment_with_resolver,
    };
    #[cfg(feature = "esplora")]
    use rgb_lib_wasm::no_wallet::{
        IndexerConfig, IndexerProtocol, SpvProofFill, WitnessWithoutProof, fill_spv_proofs,
        validate_consignment,
    };
}

mod wallet {
    #[cfg(feature = "esplora")]
    use rgb_lib_wasm::wallet::rust_only::check_proxy_url;
    use rgb_lib_wasm::wallet::rust_only::{
        AssetBeneficiariesMap, AssetColoringInfo, ColoringInfo, load_fascia,
    };
    use rgb_lib_wasm::wallet::utils::{
        get_account_data, recipient_id_from_script_buf, script_buf_from_recipient_id,
    };
    use rgb_lib_wasm::wallet::{
        Address, AssetBFA, AssetCFA, AssetFilter, AssetIFA, AssetNIA, AssetUDA, Assets,
        AssignmentsCollection, Balance, BlockTime, BtcBalance, ConsignmentValidation, DatabaseType,
        EmbeddedMedia, Invoice, InvoiceData, MAX_EXPIRATION_SECS, Media, Metadata, Online,
        Outpoint, PendingVanillaTx, ProofOfReserves, PsbtInputInfo, PsbtInspection, PsbtOutputInfo,
        ReceiveData, ReceivedMint, Recipient, RecipientInfo, RecipientType, RgbAllocation,
        RgbInputInfo, RgbInspection, RgbOperationInfo, RgbOutputInfo, RgbTransitionInfo,
        SinglesigKeys, Token, TokenLight, Transaction, TransactionType, Transfer, TransferKind,
        TransferScope, TransferTransportEndpoint, TransitionGlobal, TransitionMetadata,
        TransportEndpoint, TypeOfAssignment, TypeOfTransition, Unspent, Utxo, ValidatedWitness,
        ValidationOptions, ValidationWarning, Wallet, WalletData, WalletDescriptors, WitnessData,
        WitnessValidationStatus, restore_backup,
    };
    #[cfg(feature = "esplora")]
    use rgb_lib_wasm::wallet::{
        BurnBeginResult, BurnDetails, EvmChain, IndexerConfig, IndexerProtocol, InflateBeginResult,
        InflateDetails, LinkBeginResult, LinkDetails, MintBeginResult, MintDetails, OnlineOptions,
        OperationResult, RefreshFilter, RefreshResult, RefreshTransferStatus, RefreshedTransfer,
        SendBeginResult, SendDetails, SpvProofFill, SyncKeychain, SyncOptions, SyncStrategy,
        WitnessWithoutProof, check_indexer_url,
    };
}

macro_rules! sig {
    ($f:expr, fn($($a:ty),* $(,)?) -> $r:ty) => {{
        fn check<F: Fn($($a),*) -> $r>(_: F) {}
        check($f)
    }};
}

macro_rules! async_sig {
    ($f:expr, fn($($a:ty),* $(,)?) -> $r:ty) => {{
        fn check<'a, F: Fn($($a),*) -> Fut, Fut: std::future::Future<Output = $r>>(_: F) {}
        check($f)
    }};
}

fn method_signatures() {
    use rgb_lib_wasm::bdk_wallet::{LocalOutput, SignOptions};
    use rgb_lib_wasm::bitcoin::{
        Psbt, ScriptBuf,
        bip32::{Fingerprint, Xpriv, Xpub},
    };
    use rgb_lib_wasm::keys::{Keys, WitnessVersion, generate_keys, restore_keys};
    use rgb_lib_wasm::no_wallet::{
        BundleFilter, ConsignmentInspection, ConsignmentValidation, ResolveRejectList,
        ValidationOptions, inspect_consignment, inspect_fascia, recipient_id_from_script_buf,
        script_buf_from_recipient_id, validate_consignment_with_resolver,
    };
    use rgb_lib_wasm::wallet::rust_only::{AssetBeneficiariesMap, ColoringInfo, load_fascia};
    use rgb_lib_wasm::wallet::utils::get_account_data;
    use rgb_lib_wasm::wallet::{
        AssetBFA, AssetFilter, AssetIFA, AssetNIA, Assets, Balance, BtcBalance, ExportedContract,
        Media, Metadata, Online, PendingVanillaTx, PsbtInspection, ReceiveData, ReceivedMint,
        RgbInspection, SinglesigKeys, Transaction, Transfer, TransferScope, Unspent, Wallet,
        WalletData, WalletDescriptors, restore_backup,
    };
    use rgb_lib_wasm::{
        AssetSchema, Assignment, BitcoinNetwork, ContractId, Encryption, Error, Fascia,
        ReceiveAmountPolicy, ResolveClaim, ResolveWitness, RgbTransfer, RgbTxid, UpdateRes,
        WitnessOrd,
    };
    use std::collections::{HashMap, HashSet};
    use std::num::NonZeroU32;

    async_sig!(
        Wallet::new,
        fn(WalletData, SinglesigKeys) -> Result<Wallet, Error>
    );
    async_sig!(
        Wallet::load,
        fn(&'a str, &'a str, Option<String>) -> Result<Wallet, Error>
    );
    async_sig!(
        Wallet::abort_pending_vanilla_tx,
        fn(&'a Wallet, String) -> Result<(), Error>
    );
    sig!(Wallet::backup, fn(&Wallet, &str) -> Result<Vec<u8>, Error>);
    sig!(Wallet::backup_info, fn(&Wallet) -> Result<bool, Error>);
    async_sig!(
        Wallet::blind_receive,
        fn(
            &'a mut Wallet,
            Option<Online>,
            Option<String>,
            Assignment,
            ReceiveAmountPolicy,
            u64,
            Vec<String>,
            u8,
            Option<Encryption>,
            Option<u32>,
        ) -> Result<ReceiveData, Error>
    );
    sig!(
        Wallet::color_psbt,
        fn(&Wallet, &mut Psbt, ColoringInfo) -> Result<(Fascia, AssetBeneficiariesMap), Error>
    );
    async_sig!(
        Wallet::color_psbt_and_consume,
        fn(&'a Wallet, &'a mut Psbt, ColoringInfo) -> Result<Vec<RgbTransfer>, Error>
    );
    async_sig!(
        Wallet::consume_fascia,
        fn(&'a Wallet, Fascia, Option<WitnessOrd>) -> Result<(), Error>
    );
    async_sig!(
        Wallet::create_consignments,
        fn(&'a Wallet, String) -> Result<(), Error>
    );
    sig!(
        Wallet::delete_transfers,
        fn(&Wallet, Option<i32>, bool) -> Result<bool, Error>
    );
    sig!(
        Wallet::export_contract,
        fn(&Wallet, String) -> Result<ExportedContract, Error>
    );
    sig!(
        Wallet::finalize_psbt,
        fn(&Wallet, String, Option<SignOptions>) -> Result<String, Error>
    );
    sig!(
        Wallet::get_address,
        fn(&mut Wallet) -> Result<String, Error>
    );
    sig!(
        Wallet::get_asset_balance,
        fn(&Wallet, String) -> Result<Balance, Error>
    );
    sig!(
        Wallet::get_asset_metadata,
        fn(&Wallet, String) -> Result<Metadata, Error>
    );
    async_sig!(
        Wallet::get_btc_balance,
        fn(&'a mut Wallet, Option<Online>, bool) -> Result<BtcBalance, Error>
    );
    sig!(
        Wallet::get_consignment,
        fn(&Wallet, i32) -> Result<Option<Vec<u8>>, Error>
    );
    sig!(Wallet::get_descriptors, fn(&Wallet) -> WalletDescriptors);
    sig!(Wallet::get_keys, fn(&Wallet) -> SinglesigKeys);
    sig!(
        Wallet::get_received_mint,
        fn(&Wallet, String) -> Result<Vec<ReceivedMint>, Error>
    );
    sig!(
        Wallet::get_send_consignment,
        fn(&Wallet, &str, &str) -> Option<Vec<u8>>
    );
    sig!(Wallet::get_wallet_data, fn(&Wallet) -> WalletData);
    sig!(
        Wallet::import_contract,
        fn(&Wallet, &[u8], Vec<Vec<u8>>) -> Result<(), Error>
    );
    sig!(
        Wallet::inspect_fascia,
        fn(&Wallet, String, &[u8], Option<u64>, u64, u32) -> Result<RgbInspection, Error>
    );
    sig!(
        Wallet::inspect_psbt,
        fn(&Wallet, String) -> Result<PsbtInspection, Error>
    );
    sig!(
        Wallet::is_asset_known,
        fn(&Wallet, ContractId) -> Result<bool, Error>
    );
    sig!(
        Wallet::issue_asset_bfa,
        fn(
            &Wallet,
            Option<String>,
            String,
            u8,
            u8,
            u64,
            String,
            Option<String>,
            bool,
            Option<String>,
            bool,
        ) -> Result<AssetBFA, Error>
    );
    sig!(
        Wallet::issue_asset_ifa,
        fn(
            &Wallet,
            Option<String>,
            String,
            u8,
            Vec<u64>,
            Vec<u64>,
            Option<String>,
            bool,
            Option<String>,
            bool,
        ) -> Result<AssetIFA, Error>
    );
    sig!(
        Wallet::issue_asset_nia,
        fn(&Wallet, String, String, u8, Vec<u64>) -> Result<AssetNIA, Error>
    );
    sig!(
        Wallet::list_asset_media,
        fn(&Wallet, String) -> Result<HashSet<Media>, Error>
    );
    sig!(
        Wallet::list_assets,
        fn(&Wallet, Vec<AssetSchema>) -> Result<Assets, Error>
    );
    sig!(
        Wallet::list_pending_vanilla_txs,
        fn(&Wallet) -> Result<Vec<PendingVanillaTx>, Error>
    );
    async_sig!(
        Wallet::list_transactions,
        fn(&'a mut Wallet, Option<Online>, bool) -> Result<Vec<Transaction>, Error>
    );
    sig!(
        Wallet::list_transfers,
        fn(&Wallet, AssetFilter, TransferScope) -> Result<Vec<Transfer>, Error>
    );
    async_sig!(
        Wallet::list_unspents,
        fn(&'a mut Wallet, Option<Online>, bool, bool) -> Result<Vec<Unspent>, Error>
    );
    sig!(
        Wallet::sign_psbt,
        fn(&Wallet, String, Option<SignOptions>) -> Result<String, Error>
    );
    async_sig!(
        Wallet::upsert_witness,
        fn(&'a Wallet, RgbTxid, WitnessOrd) -> Result<(), Error>
    );
    async_sig!(
        Wallet::witness_receive,
        fn(
            &'a mut Wallet,
            Option<Online>,
            Option<String>,
            Assignment,
            ReceiveAmountPolicy,
            u64,
            Vec<String>,
            u8,
            Option<Encryption>,
            Option<u32>,
            Option<String>,
        ) -> Result<ReceiveData, Error>
    );

    sig!(generate_keys, fn(BitcoinNetwork, WitnessVersion) -> Keys);
    sig!(
        restore_keys,
        fn(BitcoinNetwork, String, WitnessVersion) -> Result<Keys, Error>
    );
    async_sig!(
        restore_backup,
        fn(&'a [u8], &'a str, &'a str) -> Result<(), Error>
    );
    sig!(
        RgbInspection::has_unchecked_operations,
        fn(&RgbInspection) -> bool
    );
    sig!(
        inspect_consignment,
        fn(&[u8], BundleFilter) -> Result<ConsignmentInspection, Error>
    );
    sig!(
        inspect_fascia,
        fn(
            String,
            &[u8],
            Option<u64>,
            u64,
            u32,
            BitcoinNetwork,
            Option<HashMap<String, AssetSchema>>,
        ) -> Result<RgbInspection, Error>
    );
    sig!(
        validate_consignment_with_resolver,
        fn(
            &[u8],
            &dyn ResolveWitness,
            Option<&dyn ResolveClaim>,
            Option<&dyn ResolveRejectList>,
            Option<NonZeroU32>,
            &ValidationOptions,
        ) -> Result<ConsignmentValidation, Error>
    );
    sig!(load_fascia, fn(&[u8]) -> Result<Fascia, Error>);
    sig!(
        get_account_data,
        fn(
            &BitcoinNetwork,
            &str,
            bool,
            WitnessVersion,
        ) -> Result<(Xpriv, Xpub, Fingerprint), Error>
    );
    sig!(
        recipient_id_from_script_buf,
        fn(ScriptBuf, BitcoinNetwork) -> String
    );
    sig!(
        script_buf_from_recipient_id,
        fn(String) -> Result<Option<ScriptBuf>, Error>
    );
    #[cfg(feature = "esplora")]
    {
        use rgb_lib_wasm::no_wallet::{
            IndexerConfig, SpvProofFill, fill_spv_proofs, validate_consignment,
        };
        use rgb_lib_wasm::wallet::rust_only::check_proxy_url;
        use rgb_lib_wasm::wallet::{
            BurnBeginResult, IndexerProtocol, InflateBeginResult, LinkBeginResult, MintBeginResult,
            OnlineOptions, OperationResult, Recipient, RefreshFilter, RefreshResult,
            SendBeginResult, SyncOptions, check_indexer_url,
        };
        async_sig!(
            Wallet::accept_transfer_consignment,
            fn(
                &'a mut Wallet,
                Online,
                &'a [u8],
                String,
                u32,
                u64,
            ) -> Result<(RgbTransfer, Vec<Assignment>, HashSet<String>), Error>
        );
        async_sig!(
            Wallet::burn,
            fn(
                &'a mut Wallet,
                Online,
                String,
                u64,
                Option<String>,
                u64,
                u8,
            ) -> Result<OperationResult, Error>
        );
        async_sig!(
            Wallet::burn_begin,
            fn(
                &'a mut Wallet,
                Online,
                String,
                u64,
                Option<String>,
                u64,
                u8,
                bool,
            ) -> Result<BurnBeginResult, Error>
        );
        async_sig!(
            Wallet::burn_end,
            fn(&'a mut Wallet, Online, String) -> Result<OperationResult, Error>
        );
        async_sig!(
            Wallet::create_utxos,
            fn(
                &'a mut Wallet,
                Online,
                bool,
                bool,
                Option<u8>,
                Option<u32>,
                u64,
                bool,
            ) -> Result<u8, Error>
        );
        async_sig!(
            Wallet::create_utxos_begin,
            fn(
                &'a mut Wallet,
                Online,
                bool,
                bool,
                Option<u8>,
                Option<u32>,
                u64,
                bool,
                bool,
            ) -> Result<String, Error>
        );
        async_sig!(
            Wallet::create_utxos_end,
            fn(&'a mut Wallet, Online, String) -> Result<u8, Error>
        );
        async_sig!(
            Wallet::drain_to,
            fn(&'a mut Wallet, Online, String, u64) -> Result<String, Error>
        );
        async_sig!(
            Wallet::drain_to_begin,
            fn(&'a mut Wallet, Online, String, u64, bool) -> Result<String, Error>
        );
        async_sig!(
            Wallet::drain_to_end,
            fn(&'a mut Wallet, Online, String) -> Result<String, Error>
        );
        async_sig!(
            Wallet::fail_transfers,
            fn(&'a mut Wallet, Online, Option<i32>, bool, bool) -> Result<bool, Error>
        );
        async_sig!(
            Wallet::get_fee_estimation,
            fn(&'a Wallet, Online, u16) -> Result<f64, Error>
        );
        async_sig!(
            Wallet::get_tx_height,
            fn(&'a Wallet, Online, String) -> Result<Option<u32>, Error>
        );
        async_sig!(
            Wallet::go_online,
            fn(&'a mut Wallet, OnlineOptions) -> Result<Online, Error>
        );
        async_sig!(
            Wallet::inflate,
            fn(&'a mut Wallet, Online, String, Vec<u64>, u64, u8) -> Result<OperationResult, Error>
        );
        async_sig!(
            Wallet::inflate_begin,
            fn(
                &'a mut Wallet,
                Online,
                String,
                Vec<u64>,
                u64,
                u8,
                bool,
            ) -> Result<InflateBeginResult, Error>
        );
        async_sig!(
            Wallet::inflate_end,
            fn(&'a mut Wallet, Online, String) -> Result<OperationResult, Error>
        );
        async_sig!(
            Wallet::link,
            fn(
                &'a mut Wallet,
                Online,
                String,
                String,
                u64,
                u8,
                bool,
            ) -> Result<OperationResult, Error>
        );
        async_sig!(
            Wallet::link_begin,
            fn(
                &'a mut Wallet,
                Online,
                String,
                String,
                u64,
                u8,
                bool,
                bool,
            ) -> Result<LinkBeginResult, Error>
        );
        async_sig!(
            Wallet::link_end,
            fn(&'a mut Wallet, Online, String) -> Result<OperationResult, Error>
        );
        async_sig!(
            Wallet::list_unspents_vanilla,
            fn(&'a mut Wallet, Online, u8, bool) -> Result<Vec<LocalOutput>, Error>
        );
        async_sig!(
            Wallet::mint_begin,
            fn(
                &'a mut Wallet,
                Online,
                String,
                Recipient,
                u64,
                u64,
                u8,
                String,
            ) -> Result<MintBeginResult, Error>
        );
        async_sig!(
            Wallet::mint_end,
            fn(&'a mut Wallet, Online, String) -> Result<OperationResult, Error>
        );
        async_sig!(
            Wallet::provide_out_of_band_ack,
            fn(&'a mut Wallet, Online, String) -> Result<Option<OperationResult>, Error>
        );
        async_sig!(
            Wallet::provide_out_of_band_consignment,
            fn(&'a mut Wallet, Online, &'a [u8], Vec<Vec<u8>>) -> Result<RefreshResult, Error>
        );
        async_sig!(
            Wallet::refresh,
            fn(
                &'a mut Wallet,
                Online,
                Option<String>,
                Vec<RefreshFilter>,
                bool,
            ) -> Result<RefreshResult, Error>
        );
        async_sig!(
            Wallet::save_new_asset,
            fn(&'a Wallet, Online, RgbTransfer, String) -> Result<(), Error>
        );
        async_sig!(
            Wallet::send,
            fn(
                &'a mut Wallet,
                Online,
                HashMap<String, Vec<Recipient>>,
                bool,
                u64,
                u8,
                u64,
                Option<String>,
            ) -> Result<OperationResult, Error>
        );
        async_sig!(
            Wallet::send_begin,
            fn(
                &'a mut Wallet,
                Online,
                HashMap<String, Vec<Recipient>>,
                bool,
                u64,
                u8,
                u64,
                Option<String>,
                Option<u32>,
                bool,
            ) -> Result<SendBeginResult, Error>
        );
        async_sig!(
            Wallet::send_btc,
            fn(&'a mut Wallet, Online, String, u64, u64, bool) -> Result<String, Error>
        );
        async_sig!(
            Wallet::send_btc_begin,
            fn(&'a mut Wallet, Online, String, u64, u64, bool, bool) -> Result<String, Error>
        );
        async_sig!(
            Wallet::send_btc_end,
            fn(&'a mut Wallet, Online, String) -> Result<String, Error>
        );
        async_sig!(
            Wallet::send_end,
            fn(&'a mut Wallet, Online, String) -> Result<OperationResult, Error>
        );
        async_sig!(
            Wallet::send_end_db_update_only,
            fn(&'a mut Wallet, Online, String) -> Result<OperationResult, Error>
        );
        async_sig!(
            Wallet::sync,
            fn(&'a mut Wallet, Online, SyncOptions) -> Result<(), Error>
        );
        async_sig!(
            Wallet::update_witnesses,
            fn(&'a Wallet, Online, u32, Vec<RgbTxid>) -> Result<UpdateRes, Error>
        );
        async_sig!(
            validate_consignment,
            fn(
                &'a [u8],
                &'a IndexerConfig,
                &'a HashMap<u64, String>,
                Option<u8>,
                &'a ValidationOptions,
            ) -> Result<ConsignmentValidation, Error>
        );
        async_sig!(
            fill_spv_proofs,
            fn(&'a [u8], &'a IndexerConfig) -> Result<(SpvProofFill, Option<Vec<u8>>), Error>
        );
        async_sig!(check_proxy_url, fn(&'a str) -> Result<(), Error>);
        async_sig!(
            check_indexer_url,
            fn(&'a str, BitcoinNetwork) -> Result<IndexerProtocol, Error>
        );
    }
}

fn error_variants(e: rgb_lib_wasm::Error) {
    match e {
        rgb_lib_wasm::Error::AllocationsAlreadyAvailable => {}
        rgb_lib_wasm::Error::AssetAlreadyKnown { asset_id: _ } => {}
        rgb_lib_wasm::Error::AssetIdMismatch {
            expected: _,
            actual: _,
        } => {}
        rgb_lib_wasm::Error::AssetNotFound { asset_id: _ } => {}
        rgb_lib_wasm::Error::BatchTransferNotFound { idx: _ } => {}
        rgb_lib_wasm::Error::BitcoinNetworkMismatch => {}
        rgb_lib_wasm::Error::CannotAbortPendingVanillaTx => {}
        rgb_lib_wasm::Error::CannotChangeOnline => {}
        rgb_lib_wasm::Error::CannotDeleteBatchTransfer => {}
        rgb_lib_wasm::Error::CannotEndTransfer { txid: _ } => {}
        rgb_lib_wasm::Error::CannotEstimateFees => {}
        rgb_lib_wasm::Error::CannotFailBatchTransfer => {}
        rgb_lib_wasm::Error::CannotFinalizePsbt => {}
        rgb_lib_wasm::Error::CannotLinkToItself => {}
        rgb_lib_wasm::Error::CannotProvideOutOfBandAck { details: _ } => {}
        rgb_lib_wasm::Error::CannotProvideOutOfBandConsignment { details: _ } => {}
        rgb_lib_wasm::Error::CannotReuseAddress { details: _ } => {}
        rgb_lib_wasm::Error::CannotUseSchemaOnMainnet { asset_schema: _ } => {}
        rgb_lib_wasm::Error::ConsignmentRejected { opouts: _ } => {}
        rgb_lib_wasm::Error::ConsignmentValidationFailed { details: _ } => {}
        rgb_lib_wasm::Error::Database { details: _ } => {}
        rgb_lib_wasm::Error::DuplicateProxyAuthKey { details: _ } => {}
        rgb_lib_wasm::Error::EmptyFile { file_path: _ } => {}
        rgb_lib_wasm::Error::EvmChainIdMismatch {
            expected: _,
            actual: _,
        } => {}
        rgb_lib_wasm::Error::ExpirationInvalid => {}
        rgb_lib_wasm::Error::FailedBdkSync { details: _ } => {}
        rgb_lib_wasm::Error::FailedBroadcast { details: _ } => {}
        rgb_lib_wasm::Error::FailedIssuance { details: _ } => {}
        rgb_lib_wasm::Error::FileAlreadyExists { path: _ } => {}
        rgb_lib_wasm::Error::FileTooLarge { max_size: _ } => {}
        rgb_lib_wasm::Error::FingerprintMismatch => {}
        rgb_lib_wasm::Error::HashMismatch => {}
        rgb_lib_wasm::Error::IO { details: _ } => {}
        rgb_lib_wasm::Error::Inconsistency { details: _ } => {}
        rgb_lib_wasm::Error::Indexer { details: _ } => {}
        rgb_lib_wasm::Error::InexistentDataDir => {}
        rgb_lib_wasm::Error::InexistentWalletManifest { path: _ } => {}
        rgb_lib_wasm::Error::InsufficientAllocationSlots => {}
        #[cfg(feature = "esplora")]
        rgb_lib_wasm::Error::InsufficientAssignments {
            asset_id: _,
            available: _,
        } => {}
        rgb_lib_wasm::Error::InsufficientBitcoins {
            needed: _,
            available: _,
        } => {}
        rgb_lib_wasm::Error::Internal { details: _ } => {}
        rgb_lib_wasm::Error::InvalidAddress { details: _ } => {}
        rgb_lib_wasm::Error::InvalidAmountZero => {}
        rgb_lib_wasm::Error::InvalidAssignment => {}
        rgb_lib_wasm::Error::InvalidAttachments { details: _ } => {}
        rgb_lib_wasm::Error::InvalidBeforeBlock { details: _ } => {}
        rgb_lib_wasm::Error::InvalidBitcoinKeys => {}
        rgb_lib_wasm::Error::InvalidBitcoinNetwork { network: _ } => {}
        rgb_lib_wasm::Error::InvalidBurnReason { details: _ } => {}
        rgb_lib_wasm::Error::InvalidColoringInfo { details: _ } => {}
        rgb_lib_wasm::Error::InvalidConsignment => {}
        rgb_lib_wasm::Error::InvalidContentSignature => {}
        rgb_lib_wasm::Error::InvalidContract => {}
        rgb_lib_wasm::Error::InvalidContractId { contract_id: _ } => {}
        rgb_lib_wasm::Error::InvalidDetails { details: _ } => {}
        rgb_lib_wasm::Error::InvalidElectrum { details: _ } => {}
        rgb_lib_wasm::Error::InvalidEncryptedBlob { details: _ } => {}
        rgb_lib_wasm::Error::InvalidEndpointAuthSignature => {}
        rgb_lib_wasm::Error::InvalidEstimationBlocks => {}
        rgb_lib_wasm::Error::InvalidEvmChain { details: _ } => {}
        rgb_lib_wasm::Error::InvalidEvmContractAddress { details: _ } => {}
        rgb_lib_wasm::Error::InvalidEvmRpcUrl { details: _ } => {}
        rgb_lib_wasm::Error::InvalidExpiration => {}
        rgb_lib_wasm::Error::InvalidFeeRate { details: _ } => {}
        rgb_lib_wasm::Error::InvalidFilePath { file_path: _ } => {}
        rgb_lib_wasm::Error::InvalidFingerprint => {}
        rgb_lib_wasm::Error::InvalidIndexer { details: _ } => {}
        rgb_lib_wasm::Error::InvalidInvoice { details: _ } => {}
        rgb_lib_wasm::Error::InvalidLinkedContract {
            contract_id: _,
            details: _,
        } => {}
        rgb_lib_wasm::Error::InvalidMnemonic { details: _ } => {}
        rgb_lib_wasm::Error::InvalidName { details: _ } => {}
        rgb_lib_wasm::Error::InvalidPrecision { details: _ } => {}
        rgb_lib_wasm::Error::InvalidProxyAuthKey { details: _ } => {}
        rgb_lib_wasm::Error::InvalidProxyAuthSignature => {}
        rgb_lib_wasm::Error::InvalidProxyProtocol { version: _ } => {}
        rgb_lib_wasm::Error::InvalidPsbt { details: _ } => {}
        rgb_lib_wasm::Error::InvalidPubkey { details: _ } => {}
        rgb_lib_wasm::Error::InvalidQuota { details: _ } => {}
        rgb_lib_wasm::Error::InvalidRecipientData { details: _ } => {}
        rgb_lib_wasm::Error::InvalidRecipientID => {}
        rgb_lib_wasm::Error::InvalidRecipientMap => {}
        rgb_lib_wasm::Error::InvalidRecipientNetwork => {}
        rgb_lib_wasm::Error::InvalidRejectList { details: _ } => {}
        rgb_lib_wasm::Error::InvalidRejectListUrl { details: _ } => {}
        rgb_lib_wasm::Error::InvalidTicker { details: _ } => {}
        rgb_lib_wasm::Error::InvalidTransportEndpoint { details: _ } => {}
        rgb_lib_wasm::Error::InvalidTransportEndpoints { details: _ } => {}
        rgb_lib_wasm::Error::InvalidTxid => {}
        rgb_lib_wasm::Error::InvalidVanillaKeychain => {}
        rgb_lib_wasm::Error::InvalidWitnessVersion { witness_version: _ } => {}
        rgb_lib_wasm::Error::InvoiceExpired => {}
        rgb_lib_wasm::Error::InvoiceNotReserved => {}
        rgb_lib_wasm::Error::InvoiceQuotaExceeded => {}
        rgb_lib_wasm::Error::LastMintRight => {}
        rgb_lib_wasm::Error::MaxFeeExceeded { txid: _ } => {}
        rgb_lib_wasm::Error::MinFeeNotMet { txid: _ } => {}
        rgb_lib_wasm::Error::MintLockExpired {
            opid: _,
            before_block: _,
        } => {}
        rgb_lib_wasm::Error::MintLockNotFound { opid: _ } => {}
        rgb_lib_wasm::Error::Network { details: _ } => {}
        rgb_lib_wasm::Error::NoClaimResolver => {}
        rgb_lib_wasm::Error::NoBurnAmount => {}
        rgb_lib_wasm::Error::NoConsignment => {}
        rgb_lib_wasm::Error::NoEvmRpcUrl { chain_id: _ } => {}
        rgb_lib_wasm::Error::NoInflationAmounts => {}
        rgb_lib_wasm::Error::NoIssuanceAmounts => {}
        rgb_lib_wasm::Error::NoMaxAllocationsPerUtxo => {}
        rgb_lib_wasm::Error::NoMedia => {}
        rgb_lib_wasm::Error::NoMintRights => {}
        rgb_lib_wasm::Error::NoReceiveAmount => {}
        rgb_lib_wasm::Error::NoRejectListResolver => {}
        rgb_lib_wasm::Error::NoSupportedSchemas => {}
        rgb_lib_wasm::Error::NoValidTransportEndpoint => {}
        rgb_lib_wasm::Error::Offline => {}
        rgb_lib_wasm::Error::OffchainTxidNotFound { txid: _ } => {}
        rgb_lib_wasm::Error::OnlineNeeded => {}
        rgb_lib_wasm::Error::OperationExpired => {}
        rgb_lib_wasm::Error::OperationNotFound => {}
        rgb_lib_wasm::Error::OutputBelowDustLimit => {}
        rgb_lib_wasm::Error::Proxy { details: _ } => {}
        rgb_lib_wasm::Error::ProxyCannotChange { details: _ } => {}
        rgb_lib_wasm::Error::ProxyDraining => {}
        rgb_lib_wasm::Error::ProxyTooManyMedia => {}
        rgb_lib_wasm::Error::ProxyTxAlreadyReleased => {}
        rgb_lib_wasm::Error::PsbtInspection { details: _ } => {}
        rgb_lib_wasm::Error::RecipientIDAlreadyUsed => {}
        rgb_lib_wasm::Error::RecipientIDDuplicated => {}
        rgb_lib_wasm::Error::RejectListService { details: _ } => {}
        rgb_lib_wasm::Error::RestClientBuild { details: _ } => {}
        rgb_lib_wasm::Error::RgbInspection { details: _ } => {}
        rgb_lib_wasm::Error::SendCancelled => {}
        rgb_lib_wasm::Error::SignedTxCleared => {}
        rgb_lib_wasm::Error::TooHighInflationAmounts => {}
        rgb_lib_wasm::Error::TooHighIssuanceAmounts => {}
        rgb_lib_wasm::Error::TooManySignaturesInPsbt => {}
        rgb_lib_wasm::Error::TransferIDDeleted => {}
        rgb_lib_wasm::Error::TransferIDInUse => {}
        rgb_lib_wasm::Error::UnknownLinkedContract { contract_id: _ } => {}
        rgb_lib_wasm::Error::UnknownRgbSchema { schema_id: _ } => {}
        rgb_lib_wasm::Error::UnknownTransfer { txid: _ } => {}
        rgb_lib_wasm::Error::UnsupportedAddressReuse { details: _ } => {}
        rgb_lib_wasm::Error::UnsupportedBackupVersion { version: _ } => {}
        rgb_lib_wasm::Error::UnsupportedBurn { asset_schema: _ } => {}
        rgb_lib_wasm::Error::UnsupportedInflation { asset_schema: _ } => {}
        rgb_lib_wasm::Error::UnsupportedLayer1 { layer_1: _ } => {}
        rgb_lib_wasm::Error::UnsupportedLink { asset_schema: _ } => {}
        rgb_lib_wasm::Error::UnsupportedMint { asset_schema: _ } => {}
        rgb_lib_wasm::Error::UnsupportedSchema { asset_schema: _ } => {}
        rgb_lib_wasm::Error::UnsupportedTransportType => {}
        rgb_lib_wasm::Error::UnsupportedWalletManifestVersion { version: _ } => {}
        rgb_lib_wasm::Error::WalletDirAlreadyExists { path: _ } => {}
        rgb_lib_wasm::Error::WalletSettingMismatch {
            setting: _,
            expected: _,
            provided: _,
        } => {}
        rgb_lib_wasm::Error::WatchOnly => {}
        rgb_lib_wasm::Error::WrongOperation { txid: _ } => {}
        rgb_lib_wasm::Error::WrongPassword => {}
        _ => {}
    }
}

macro_rules! fields {
    ($($t:ident)::+ { $($f:ident),* $(,)? }) => {
        let _ = |$($t)::+ { $($f: _),* }: $($t)::+| {};
    };
}

fn field_sets() {
    use rgb_lib_wasm::{keys, no_wallet, wallet};

    fields! { keys::Keys {
        mnemonic, xpub, account_xpub_vanilla, account_xpub_colored, master_fingerprint,
        witness_version
    } }
    fields! { no_wallet::Opout { opid, assignment_type, index } }
    fields! { no_wallet::RgbInputInfo { opout, vin, assignment } }
    fields! { no_wallet::RgbOutputInfo {
        txid, vout, blinding, assignment, is_concealed, recipient_id, is_ours, is_terminal
    } }
    fields! { no_wallet::RgbTransitionInfo { opid, r#type, inputs, outputs, globals, metadata } }
    fields! { no_wallet::RgbOperationInfo {
        asset_id, committed_transition_count, committed_input_count, transitions, checked_schema
    } }
    fields! { no_wallet::RgbInspection { txid, close_method, commitment_hex, operations } }
    fields! { no_wallet::RgbMediaInfo { digest, mime } }
    fields! { no_wallet::RgbEvmContractInfo { chain_id, address } }
    fields! { no_wallet::RgbGenesisInfo {
        chain_net, timestamp, issuer, name, ticker, details, precision, issued_supply, max_supply,
        linked_from_contract, bridge_location, reject_list, media, outputs
    } }
    fields! { no_wallet::ConsignmentInspection {
        consignment_id, version, is_transfer, asset_id, asset_schema, genesis, witnesses
    } }
    fields! { no_wallet::Outpoint { txid, vout } }
    fields! { no_wallet::RecipientInfo { recipient_id, recipient_type, network } }
    fields! { no_wallet::TransportEndpoint { endpoint, transport_type } }
    fields! { no_wallet::InvoiceData {
        recipient_id, asset_schema, asset_id, assignment, assignment_name, network,
        expiration_timestamp, transport_endpoints, public_key, encryption, unknown_query_params
    } }
    fields! { no_wallet::ValidationOptions { bitcoin_network, offchain_txid, expected_asset_id, inspect } }
    fields! { no_wallet::ConsignmentValidation {
        consignment_id, is_transfer, asset_id, asset_schema, safe_height, witnesses, warnings, inspection
    } }
    fields! { no_wallet::ValidatedWitness { txid, status, from_consignment } }
    fields! { no_wallet::EvmRejectListEntry { opout, reject } }
    fields! { no_wallet::EvmRejectList { entries, finalized } }
    fields! { wallet::BtcBalance { vanilla, colored } }
    fields! { wallet::Media { file_path, digest, mime } }
    fields! { wallet::ExportedContract { contract, media } }
    fields! { wallet::Metadata {
        asset_schema, initial_supply, max_supply, known_circulating_supply, timestamp, name,
        precision, ticker, details, token, bridge_location, reject_list, linked_from_contract,
        linked_to_contract
    } }
    fields! { wallet::AssetNIA {
        asset_id, ticker, name, details, precision, issued_supply, timestamp, added_at, balance,
        media
    } }
    fields! { wallet::AssetIFA {
        asset_id, ticker, name, details, precision, initial_supply, max_supply,
        known_circulating_supply, timestamp, added_at, balance, media, reject_list
    } }
    fields! { wallet::AssetBFA {
        asset_id, ticker, name, details, precision, known_circulating_supply, timestamp, added_at,
        balance, media, bridge_location, reject_list
    } }
    fields! { wallet::EmbeddedMedia { mime, data } }
    fields! { wallet::ProofOfReserves { utxo, proof } }
    fields! { wallet::Token {
        index, ticker, name, details, embedded_media, media, attachments, reserves
    } }
    fields! { wallet::TokenLight {
        index, ticker, name, details, embedded_media, media, attachments, reserves
    } }
    fields! { wallet::AssetUDA {
        asset_id, ticker, name, details, precision, timestamp, added_at, balance, media, token
    } }
    fields! { wallet::AssetCFA {
        asset_id, name, details, precision, issued_supply, timestamp, added_at, balance, media
    } }
    fields! { wallet::Assets { nia, uda, cfa, ifa, bfa } }
    fields! { wallet::Balance { settled, future, spendable } }
    fields! { wallet::ReceiveData {
        invoice, recipient_id, expiration_timestamp, batch_transfer_idx, public_key, address
    } }
    fields! { wallet::Online { id } }
    fields! { wallet::Recipient {
        recipient_id, witness_data, assignment, transport_endpoints, public_key, encryption,
        expiration_timestamp
    } }
    fields! { wallet::ReceivedMint {
        opid, lock_id, amount, before_block, evm_chain_id, bridge_contract
    } }
    fields! { wallet::WitnessData { amount_sat, blinding } }
    fields! { wallet::RgbAllocation { asset_id, assignment, settled } }
    fields! { wallet::Transaction {
        transaction_type, txid, received, sent, fee, confirmation_time
    } }
    fields! { wallet::BlockTime { height, timestamp } }
    fields! { wallet::PsbtInputInfo { outpoint, amount_sat, is_mine } }
    fields! { wallet::PsbtOutputInfo {
        address, script_pubkey_hex, amount_sat, is_op_return, is_mine
    } }
    fields! { wallet::PsbtInspection {
        txid, inputs, outputs, total_input_sat, total_output_sat, fee_sat, signature_count,
        size_vbytes
    } }
    fields! { wallet::PendingVanillaTx { txid, r#type } }
    fields! { wallet::Transfer {
        idx, batch_transfer_idx, created_at, updated_at, status, requested_assignment,
        receive_amount_policy, assignments, kind, txid, recipient_id, receive_utxo, change_utxos, expiration_timestamp,
        transport_endpoints, sender_transport_endpoint, invoice_string, psbt, burn_reason
    } }
    fields! { wallet::TransferTransportEndpoint { endpoint, transport_type, used } }
    fields! { wallet::Unspent { utxo, rgb_allocations, pending_blinded } }
    fields! { wallet::Utxo { outpoint, btc_amount, colorable, exists, derivation_index } }
    fields! { wallet::WalletData {
        data_dir, bitcoin_network, database_type, max_allocations_per_utxo, supported_schemas,
        allow_reckless_schemas, address_reuse_vanilla, address_reuse_colored_auto
    } }
    fields! { wallet::SinglesigKeys {
        account_xpub_vanilla, account_xpub_colored, vanilla_keychain, master_fingerprint, mnemonic,
        witness_version
    } }
    fields! { wallet::WalletDescriptors { colored, vanilla } }
    fields! { wallet::AssignmentsCollection { fungible, non_fungible, inflation, link, mint } }
    fields! { wallet::rust_only::AssetColoringInfo { output_map, static_blinding } }
    fields! { wallet::rust_only::ColoringInfo { asset_info_map, static_blinding, nonce } }
    #[cfg(feature = "esplora")]
    {
        fields! { no_wallet::SpvProofFill { without_proof, rewritten } }
        fields! { no_wallet::WitnessWithoutProof { txid, details } }
        fields! { wallet::OperationResult { txid, batch_transfer_idx, entropy } }
        fields! { wallet::BurnBeginResult { psbt, batch_transfer_idx, details } }
        fields! { wallet::BurnDetails { fascia, min_confirmations, entropy, burn_reason } }
        fields! { wallet::LinkBeginResult { psbt, batch_transfer_idx, details } }
        fields! { wallet::LinkDetails { fascia, min_confirmations, entropy } }
        fields! { wallet::InflateBeginResult { psbt, batch_transfer_idx, details } }
        fields! { wallet::InflateDetails { fascia, min_confirmations, entropy } }
        fields! { wallet::MintBeginResult { psbt, batch_transfer_idx, details } }
        fields! { wallet::MintDetails { fascia, min_confirmations, entropy, opid } }
        fields! { wallet::SendBeginResult { psbt, batch_transfer_idx, details } }
        fields! { wallet::SendDetails { fascia, min_confirmations, entropy, is_donation } }
        fields! { wallet::SyncOptions { keychain, strategy } }
        fields! { wallet::OnlineOptions {
            indexer_config, skip_consistency_check, vanilla_sync_lookback,
            failed_witness_receive_grace_secs, proxy_auth_keys, evm_chains
        } }
        fields! { wallet::EvmChain { rpc_url, min_mint_lock_blocks, max_mint_lock_blocks } }
        fields! { wallet::RefreshFilter { status, incoming } }
        fields! { wallet::RefreshedTransfer { updated_status, failure } }
    }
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

    let _ = (method_signatures, error_variants, field_sets);
    derives::<Balance, BtcBalance, ReceiveData, TransactionType, Online>();
    assert!(!probe::<AssetNIA>().has_hash());
    assert!(!probe::<PendingVanillaTx>().has_partial_eq());
    // check that the probe finds derives that exist
    assert!(probe::<Balance>().has_hash());
    assert!(probe::<Balance>().has_partial_eq());
}
