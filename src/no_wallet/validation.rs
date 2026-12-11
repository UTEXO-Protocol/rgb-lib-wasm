//! Consignment validation without a wallet.

use super::*;

use crate::wallet::Wallet;
#[cfg(feature = "esplora")]
use crate::wallet::{
    Indexer,
    online::{connect_indexer, prefetch_proven},
};

/// Options for the [`validate_consignment`] and [`validate_consignment_with_resolver`] functions.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[cfg_attr(feature = "camel_case", serde(rename_all = "camelCase"))]
pub struct ValidationOptions {
    /// Bitcoin network the consignment is expected to be for
    pub bitcoin_network: BitcoinNetwork,
    /// TXID of a witness to take from the consignment, without a chain check. It can be
    /// unbroadcast, or conflict with a broadcast TX.
    pub offchain_txid: Option<String>,
    /// ID of the asset the consignment must be for. Another asset fails with
    /// [`Error::AssetIdMismatch`] before any witness is resolved.
    pub expected_asset_id: Option<String>,
    /// Bundles to inspect after the consignment is valid, as [`inspect_consignment`] does. The
    /// result is in [`ConsignmentValidation::inspection`]. A [`BundleFilter::Witness`] with an
    /// invalid TXID fails with [`Error::InvalidTxid`], and one with a witness that the consignment
    /// does not have fails with [`Error::RgbInspection`], before any witness is resolved.
    pub inspect: Option<BundleFilter>,
}

/// Result of validating a valid RGB consignment, see [`validate_consignment`] and
/// [`validate_consignment_with_resolver`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "camel_case", serde(rename_all = "camelCase"))]
pub struct ConsignmentValidation {
    /// ID of the consignment
    pub consignment_id: String,
    /// Whether this is a transfer consignment (`false` for a contract consignment)
    pub is_transfer: bool,
    /// ID of the asset
    pub asset_id: String,
    /// Schema of the asset
    pub asset_schema: AssetSchema,
    /// [`ValidationWarning::UnsafeHistory`] lists the witnesses that are unmined or mined above
    /// this height. `None` lists none, so the consignment can rely on a witness never mined
    pub safe_height: Option<u32>,
    /// Witness transactions of the consignment, sorted by TXID
    pub witnesses: Vec<ValidatedWitness>,
    /// Validation warnings, empty if there's none
    pub warnings: Vec<ValidationWarning>,
    /// Inspection of the validated consignment, for the bundles that
    /// [`ValidationOptions::inspect`] selects. `None` if no inspection was requested
    pub inspection: Option<ConsignmentInspection>,
}

/// A witness transaction of a validated consignment, see [`ConsignmentValidation::witnesses`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "camel_case", serde(rename_all = "camelCase"))]
pub struct ValidatedWitness {
    /// TXID of the witness transaction
    pub txid: String,
    /// Status of the witness transaction
    pub status: WitnessValidationStatus,
    /// Whether this is the [`ValidationOptions::offchain_txid`] witness, taken from the
    /// consignment without a chain check
    pub from_consignment: bool,
}

/// Status of a witness transaction of a validated consignment, see [`ValidatedWitness::status`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(
    feature = "camel_case",
    serde(rename_all = "camelCase", rename_all_fields = "camelCase")
)]
pub enum WitnessValidationStatus {
    /// Mined in a block
    Mined {
        /// Height of the block
        height: u32,
        /// Timestamp of the block
        timestamp: i64,
        /// Hash of the block, if the witness transaction has been proven mined in it by the SPV
        /// proof the consignment carries for it, `None` otherwise.
        ///
        /// A consignment may list the witness transaction with more than one bundle, each with
        /// an SPV proof of its own or with none: the first one listing it is the one the
        /// validation goes by, so the proofs the other ones carry are neither verified nor
        /// reported.
        ///
        /// The hash is not reported for a witness transaction that has been looked up instead, as
        /// it carries no SPV proof, its proof is invalid (see
        /// [`ValidationWarning::InvalidSpvProof`]) or the resolver doesn't provide block headers.
        /// It's not reported either if more than one header the resolver provided for that
        /// height has the block's timestamp and verifies the proof (competing blocks with the
        /// same transactions), as the one the witness transaction was proven mined in can't be
        /// told apart
        block_hash: Option<String>,
    },
    /// Not mined: in the mempool, or an unbroadcast witness from the consignment
    Tentative,
    /// The resolver reports it as ignored
    Ignored,
    /// The resolver reports it as archived, e.g. replaced or double spent
    Archived,
}

impl WitnessValidationStatus {
    /// The status of a witness resolved with `ord`, given the headers at the height of its SPV
    /// proof that verify the proof.
    fn new(ord: WitnessOrd, proving_headers: &[&BlockHeader]) -> Self {
        match ord {
            WitnessOrd::Mined(pos) => {
                // the proof was verified against the header with this timestamp. When more
                // headers have it, the block is unknown.
                let mut headers = proving_headers
                    .iter()
                    .filter(|header| i64::from(header.time) == pos.timestamp());
                let block_hash = match (headers.next(), headers.next()) {
                    (Some(header), None) => Some(header.block_hash().to_string()),
                    _ => None,
                };
                Self::Mined {
                    height: pos.height().get(),
                    timestamp: pos.timestamp(),
                    block_hash,
                }
            }
            WitnessOrd::Tentative => Self::Tentative,
            WitnessOrd::Ignored => Self::Ignored,
            WitnessOrd::Archived => Self::Archived,
        }
    }
}

/// A warning of a validated consignment, see [`ConsignmentValidation::warnings`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(
    feature = "camel_case",
    serde(rename_all = "camelCase", rename_all_fields = "camelCase")
)]
pub enum ValidationWarning {
    /// Witness transactions mined above the [`ConsignmentValidation::safe_height`], or not mined
    UnsafeHistory {
        /// TXIDs of the witness transactions, sorted
        txids: Vec<String>,
    },
    /// The consignment has an invalid SPV proof for a bundle. The validator resolves the witness
    /// without it
    InvalidSpvProof {
        /// ID of the bundle
        bundle_id: String,
        /// TXID of the witness transaction
        txid: String,
    },
    /// Another warning
    Other {
        /// Warning details
        details: String,
    },
}

impl From<&Warning> for ValidationWarning {
    fn from(warning: &Warning) -> Self {
        match warning {
            Warning::UnsafeHistory(unsafe_history) => {
                let mut txids: Vec<String> = unsafe_history
                    .values()
                    .flatten()
                    .map(|txid| txid.to_string())
                    .collect();
                txids.sort();
                Self::UnsafeHistory { txids }
            }
            Warning::InvalidSpvProof(bundle_id, txid) => Self::InvalidSpvProof {
                bundle_id: bundle_id.to_string(),
                txid: txid.to_string(),
            },
            Warning::Custom(details) => Self::Other {
                details: details.clone(),
            },
        }
    }
}

impl ConsignmentValidation {
    /// Report the validated consignment. `block_headers` are the block headers fetched while
    /// resolving the witnesses, by height.
    fn new<const TRANSFER: bool>(
        valid: &ValidConsignment<TRANSFER>,
        asset_schema: AssetSchema,
        safe_height: Option<NonZeroU32>,
        offchain_id: Option<RgbTxid>,
        block_headers: &HashMap<NonZeroU32, Vec<BlockHeader>>,
        inspection: Option<ConsignmentInspection>,
    ) -> Self {
        let status = valid.validation_status();
        // a proof proves its witness unless a warning reports it invalid or its header is unknown
        let invalid_spv_proofs: HashSet<RgbTxid> = status
            .warnings
            .iter()
            .filter_map(|warning| match warning {
                Warning::InvalidSpvProof(_, txid) => Some(*txid),
                _ => None,
            })
            .collect();
        // the validation resolves a witness by the first bundle that lists it, so only that proof
        // is verified
        let mut proving_headers: HashMap<RgbTxid, Vec<&BlockHeader>> = HashMap::new();
        for bw in valid.bundled_witnesses() {
            let txid = bw.witness_id();
            proving_headers.entry(txid).or_insert_with(|| {
                let Some(spv_proof) = bw.spv_proof.as_ref() else {
                    return vec![];
                };
                if invalid_spv_proofs.contains(&txid) {
                    return vec![];
                }
                // a reorg during the resolution can give more headers for one height
                block_headers
                    .get(&spv_proof.block_height)
                    .map_or(vec![], |headers| {
                        headers
                            .iter()
                            .filter(|header| spv_proof.validate(txid, header).is_ok())
                            .collect()
                    })
            });
        }
        let mut witnesses: Vec<ValidatedWitness> = status
            .tx_ord_map
            .iter()
            .map(|(txid, ord)| ValidatedWitness {
                txid: txid.to_string(),
                status: WitnessValidationStatus::new(
                    *ord,
                    proving_headers.get(txid).map_or(&[], Vec::as_slice),
                ),
                from_consignment: offchain_id == Some(*txid),
            })
            .collect();
        witnesses.sort_by(|a, b| a.txid.cmp(&b.txid));
        Self {
            consignment_id: valid.consignment_id().to_string(),
            is_transfer: TRANSFER,
            asset_id: valid.contract_id().to_string(),
            asset_schema,
            safe_height: safe_height.map(NonZeroU32::get),
            witnesses,
            warnings: status
                .warnings
                .iter()
                .map(ValidationWarning::from)
                .collect(),
            inspection,
        }
    }
}

/// Where a contract's reject list is published, see [`ResolveRejectList`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RejectListSource {
    /// A list of opouts served at a URL
    Url(String),
    /// A list of opouts kept by an `IRgbRejectList` EVM contract
    Evm(EvmContract),
}

impl From<RejectListLocation> for RejectListSource {
    fn from(location: RejectListLocation) -> Self {
        match location {
            RejectListLocation::Url(url) => Self::Url(url.to_string()),
            RejectListLocation::Evm(contract) => Self::Evm(contract),
        }
    }
}

/// Validate a consignment without a wallet. Check each witness against the chain, except the
/// [`ValidationOptions::offchain_txid`] one. Confirm mint claims through the EVM RPC of their
/// chain. Check the terminal operations against the asset's reject list.
///
/// With [`ValidationOptions::inspect`], inspect the selected bundles after the consignment is
/// valid, as [`inspect_consignment`] does, and return the result in
/// [`ConsignmentValidation::inspection`]. If the valid consignment cannot be inspected, return
/// the inspection error (normally [`Error::RgbInspection`]).
///
/// <div class="warning">
///
/// A consignment that passes the reject list check can still reveal allocations that the check
/// did not cover.
///
/// The check covers only the terminal operations and their history. The builder of the
/// consignment decides which operations are terminal: an operation stops being terminal when a
/// bundle of the consignment spends any of its outputs (for example its change). An output
/// that such an operation leaves unspent (for example the output to a recipient) gets partial
/// cover at most:
/// - the check never checks the output itself, so it misses a reject list entry for it
/// - the check walks the history of the output only from the terminal operations that descend
///   from its operation, so it misses a rejected opout when an allowed opout is on each path
///   between them
/// - the check does not walk the history when no terminal operation descends from its
///   operation, for example when a concealed transition spends the change. Nothing is checked
///   in place of a concealed transition
///
/// To rely on the check for an allocation, make sure that the inspection of the validated
/// consignment (see [`ValidationOptions::inspect`]) reports it as terminal (see
/// [`RgbOutputInfo::is_terminal`]). <https://github.com/RGB-Tools/rgb-lib/issues/162> tracks
/// this limit.
///
/// </div>
#[cfg(feature = "esplora")]
pub async fn validate_consignment(
    consignment_bytes: &[u8],
    indexer_config: &IndexerConfig,
    evm_rpc_urls: &HashMap<u64, String>,
    min_confirmations: Option<u8>,
    options: &ValidationOptions,
) -> Result<ConsignmentValidation, Error> {
    let indexer_url = indexer_config.url();
    #[cfg(target_arch = "wasm32")]
    let _hold = crate::utils::NoStoreHold::new(indexer_url);
    let indexer = connect_indexer(
        crate::utils::esplora_indexer(indexer_url),
        options.bitcoin_network,
        "not a valid esplora server",
    )
    .await?;
    let safe_height = match min_confirmations {
        Some(m) => NonZeroU32::new(
            indexer
                .get_latest_block_height()
                .await?
                .saturating_sub(m as u32)
                + 1,
        ),
        None => None,
    };
    let (offchain_id, expected_asset_id, bundle_selection) = parse_options(options)?;
    match UniversalFile::load(consignment_bytes) {
        Ok(UniversalFile::Transfer(c)) => {
            validate_loaded(
                &c,
                &indexer,
                evm_rpc_urls,
                safe_height,
                offchain_id,
                expected_asset_id,
                bundle_selection,
                options,
            )
            .await
        }
        Ok(UniversalFile::Contract(c)) => {
            validate_loaded(
                &c,
                &indexer,
                evm_rpc_urls,
                safe_height,
                offchain_id,
                expected_asset_id,
                bundle_selection,
                options,
            )
            .await
        }
        _ => Err(Error::InvalidConsignment),
    }
}

/// Trait to fetch the reject list of an asset, see [`validate_consignment_with_resolver`].
///
/// Return the list as published. The genesis sets the location, so limit the size and the fetch
/// time.
pub trait ResolveRejectList {
    /// Return the body of the list at `url`: one opout per line, `!` marks an allow.
    fn get_url_reject_list(&self, url: &str) -> Result<String, Error>;

    /// Return all entries of the `IRgbRejectList` contract as of the latest block.
    /// [`EvmRejectList::finalized`] counts the leading entries in finalized blocks. A count above
    /// the number of entries, or an invalid opout, gives [`Error::InvalidRejectList`].
    fn get_evm_reject_list(&self, contract: &EvmContract) -> Result<EvmRejectList, Error>;
}

/// Validate the consignment in `consignment_bytes` without a wallet, with caller-supplied resolvers.
/// The witness resolver must be for [`ValidationOptions::bitcoin_network`]. The claim resolver
/// must be for the chain of the asset's bridge. The consignment supplies the witness with
/// [`ValidationOptions::offchain_txid`], because it may not be broadcast yet.
///
/// The claim resolver is needed only if the consignment has claims. The reject list resolver is
/// needed only if the asset has a reject list. A missing one gives [`Error::NoClaimResolver`] or
/// [`Error::NoRejectListResolver`]. The reject list check does not cover every allocation that
/// the consignment reveals (see [`RgbOutputInfo::is_terminal`]).
///
/// The claim resolver confirms a mint only when its lock is final, made for the claim's
/// [`LockId`] and amount, and included before the block that the mint commits to. Otherwise the
/// call gives [`Error::MintLockNotFound`].
///
/// When `safe_height` is set, a witness mined above it, or not mined, gives a warning. With
/// [`ValidationOptions::inspect`], the result also has the inspection of the validated
/// consignment, as in [`validate_consignment`].
pub fn validate_consignment_with_resolver(
    consignment_bytes: &[u8],
    resolver: &dyn ResolveWitness,
    claim_resolver: Option<&dyn ResolveClaim>,
    reject_list_resolver: Option<&dyn ResolveRejectList>,
    safe_height: Option<NonZeroU32>,
    options: &ValidationOptions,
) -> Result<ConsignmentValidation, Error> {
    let (offchain_id, expected_asset_id, bundle_selection) = parse_options(options)?;
    match UniversalFile::load(consignment_bytes) {
        Ok(UniversalFile::Transfer(c)) => validate_loaded_with_resolver(
            &c,
            resolver,
            claim_resolver,
            reject_list_resolver,
            safe_height,
            offchain_id,
            expected_asset_id,
            bundle_selection,
            options,
        ),
        Ok(UniversalFile::Contract(c)) => validate_loaded_with_resolver(
            &c,
            resolver,
            claim_resolver,
            reject_list_resolver,
            safe_height,
            offchain_id,
            expected_asset_id,
            bundle_selection,
            options,
        ),
        _ => Err(Error::InvalidConsignment),
    }
}

/// Parse the offchain TXID, then the expected asset ID, then the bundles to inspect.
#[allow(clippy::type_complexity)]
fn parse_options(
    options: &ValidationOptions,
) -> Result<(Option<RgbTxid>, Option<ContractId>, Option<BundleSelection>), Error> {
    let offchain_id = options
        .offchain_txid
        .as_deref()
        .map(|txid| RgbTxid::from_str(txid).map_err(|_| Error::InvalidTxid))
        .transpose()?;
    let expected_asset_id = options
        .expected_asset_id
        .as_deref()
        .map(|asset_id| {
            ContractId::from_str(asset_id).map_err(|_| Error::InvalidContractId {
                contract_id: asset_id.to_string(),
            })
        })
        .transpose()?;
    let bundle_selection = options
        .inspect
        .as_ref()
        .map(BundleSelection::try_from)
        .transpose()?;
    Ok((offchain_id, expected_asset_id, bundle_selection))
}

/// Check the asset ID, the offchain TXID and the witness to inspect, then run the deterministic
/// validation.
fn validate_start<const TRANSFER: bool>(
    consignment: &Consignment<TRANSFER>,
    offchain_id: Option<RgbTxid>,
    expected_asset_id: Option<ContractId>,
    bundle_selection: Option<BundleSelection>,
    safe_height: Option<NonZeroU32>,
    options: &ValidationOptions,
) -> Result<(AssetSchema, PendingConsignment<TRANSFER>), Error> {
    if let Some(expected) = expected_asset_id
        && consignment.contract_id() != expected
    {
        return Err(Error::AssetIdMismatch {
            expected: expected.to_string(),
            actual: consignment.contract_id().to_string(),
        });
    }
    if let Some(txid) = offchain_id
        && !consignment
            .bundled_witnesses()
            .any(|bw| bw.witness_id() == txid)
    {
        return Err(Error::OffchainTxidNotFound {
            txid: txid.to_string(),
        });
    }
    // refuse a witness to inspect that the consignment does not have, before any witness is resolved
    if let Some(bundle_selection) = &bundle_selection {
        bundle_selection.check_witness(consignment)?;
    }

    let asset_schema = AssetSchema::try_from(consignment.schema_id())?;
    let config = ValidationConfig {
        chain_net: options.bitcoin_network.into(),
        build_ops_dag: asset_schema.supports_reject_list(),
        safe_height,
    };
    let pending = consignment
        .clone()
        .validate_deterministic(&asset_schema.schema_rules(), &config)
        .map_err(Wallet::validation_error)?;
    Ok((asset_schema, pending))
}

#[cfg(feature = "esplora")]
#[allow(clippy::too_many_arguments)]
async fn validate_loaded<const TRANSFER: bool>(
    consignment: &Consignment<TRANSFER>,
    indexer: &Indexer,
    evm_rpc_urls: &HashMap<u64, String>,
    safe_height: Option<NonZeroU32>,
    offchain_id: Option<RgbTxid>,
    expected_asset_id: Option<ContractId>,
    bundle_selection: Option<BundleSelection>,
    options: &ValidationOptions,
) -> Result<ConsignmentValidation, Error> {
    let (asset_schema, mut pending) = validate_start(
        consignment,
        offchain_id,
        expected_asset_id,
        bundle_selection,
        safe_height,
        options,
    )?;

    if let Some(PendingClaims {
        bridge_location,
        claims,
    }) = pending_claims(&mut pending, asset_schema)?
    {
        let BridgeLocation::Evm(EvmContract { chain_id, .. }) = &bridge_location;
        let url = evm_rpc_urls.get(chain_id).ok_or(Error::NoEvmRpcUrl {
            chain_id: *chain_id,
        })?;
        let resolver =
            MintClaimResolver::fetch(&EvmClient::new(url), &bridge_location, &claims).await?;
        let checked = CheckedClaimResolver::with(&resolver, bridge_location)?;
        let unconfirmed = resolve_claims(&mut pending, &checked, &claims, |opid| {
            resolver.is_expired(opid)
        })?;
        if let Some(opid) = unconfirmed.first() {
            return Err(Error::MintLockNotFound {
                opid: opid.to_string(),
            });
        }
    }

    let chain = prefetch_proven(
        indexer,
        options.bitcoin_network.into(),
        consignment
            .bundled_witnesses()
            .map(|bw| (bw.witness_id(), bw.spv_proof.clone())),
        offchain_id,
    )
    .await?;
    // the valid consignment gives only the position of a mined witness, so keep the headers to
    // report the block hash
    let resolver = HeaderKeepingResolver::new(&chain);
    pending
        .pending()
        .resolve_all(&OffchainResolverWasm {
            witness_id: offchain_id,
            consignment,
            fallback: &resolver,
        })
        .map_err(Wallet::validation_error)?;
    let valid = pending.finalize();

    if let Some(source) = genesis_reject_list_source_validated(asset_schema, &consignment.genesis)?
    {
        let (reject, allow) = fetch_reject_list(&source, evm_rpc_urls).await?;
        check_terminal_opouts(&valid, &reject, &allow)?;
    }

    // inspect only a valid consignment: an invalid one gives the validation error
    let inspection = bundle_selection
        .map(|bundle_selection| consignment_inspection(consignment, bundle_selection))
        .transpose()?;

    Ok(ConsignmentValidation::new(
        &valid,
        asset_schema,
        safe_height,
        offchain_id,
        &resolver.block_headers.into_inner(),
        inspection,
    ))
}

/// Validate the loaded consignment, see [`validate_consignment_with_resolver`].
#[allow(clippy::too_many_arguments)]
fn validate_loaded_with_resolver<const TRANSFER: bool>(
    consignment: &Consignment<TRANSFER>,
    resolver: &dyn ResolveWitness,
    claim_resolver: Option<&dyn ResolveClaim>,
    reject_list_resolver: Option<&dyn ResolveRejectList>,
    safe_height: Option<NonZeroU32>,
    offchain_id: Option<RgbTxid>,
    expected_asset_id: Option<ContractId>,
    bundle_selection: Option<BundleSelection>,
    options: &ValidationOptions,
) -> Result<ConsignmentValidation, Error> {
    let (asset_schema, mut pending) = validate_start(
        consignment,
        offchain_id,
        expected_asset_id,
        bundle_selection,
        safe_height,
        options,
    )?;

    if let Some(PendingClaims {
        bridge_location,
        claims,
    }) = pending_claims(&mut pending, asset_schema)?
    {
        let claim_resolver = claim_resolver.ok_or(Error::NoClaimResolver)?;
        let checked =
            CheckedClaimResolver::with(DynClaimResolver(claim_resolver), bridge_location)?;
        // a caller resolver cannot report an expired mint
        let unconfirmed = resolve_claims(&mut pending, &checked, &claims, |_| false)?;
        if let Some(opid) = unconfirmed.first() {
            return Err(Error::MintLockNotFound {
                opid: opid.to_string(),
            });
        }
    }

    // the valid consignment gives only the position of a mined witness, so keep the headers to
    // report the block hash
    let resolver = HeaderKeepingResolver::new(resolver);
    pending
        .pending()
        .resolve_all(&OffchainResolverWasm {
            witness_id: offchain_id,
            consignment,
            fallback: &resolver,
        })
        .map_err(Wallet::validation_error)?;
    let valid = pending.finalize();

    if let Some(source) = genesis_reject_list_source_validated(asset_schema, &consignment.genesis)?
    {
        let reject_list_resolver = reject_list_resolver.ok_or(Error::NoRejectListResolver)?;
        let (reject, allow) = match &source {
            RejectListSource::Url(url) => {
                parse_reject_list(&reject_list_resolver.get_url_reject_list(url)?).0
            }
            RejectListSource::Evm(contract) => {
                reject_list_from_evm(&reject_list_resolver.get_evm_reject_list(contract)?)?
            }
        };
        check_terminal_opouts(&valid, &reject, &allow)?;
    }

    // inspect only a valid consignment: an invalid one gives the validation error
    let inspection = bundle_selection
        .map(|bundle_selection| consignment_inspection(consignment, bundle_selection))
        .transpose()?;

    Ok(ConsignmentValidation::new(
        &valid,
        asset_schema,
        safe_height,
        offchain_id,
        &resolver.block_headers.into_inner(),
        inspection,
    ))
}

/// rgb-ops implements [`ResolveClaim`] for `&T` with a sized `T` only.
struct DynClaimResolver<'a>(&'a dyn ResolveClaim);

impl ResolveClaim for DynClaimResolver<'_> {
    fn evm_chain_id(&self) -> Result<u64, ClaimResolverError> {
        self.0.evm_chain_id()
    }
    fn is_confirmed(
        &self,
        location: &BridgeLocation,
        claim: &Claim,
    ) -> Result<bool, ClaimResolverError> {
        self.0.is_confirmed(location, claim)
    }
}

/// Witness resolver that keeps the distinct block headers the inner resolver gives, by height. A
/// height can be asked more than once, and a reorg can change its block.
struct HeaderKeepingResolver<'r> {
    inner: &'r dyn ResolveWitness,
    block_headers: RefCell<HashMap<NonZeroU32, Vec<BlockHeader>>>,
}

impl<'r> HeaderKeepingResolver<'r> {
    fn new(inner: &'r dyn ResolveWitness) -> Self {
        Self {
            inner,
            block_headers: RefCell::new(HashMap::new()),
        }
    }
}

impl ResolveWitness for HeaderKeepingResolver<'_> {
    fn resolve_witness(&self, witness_id: RgbTxid) -> Result<WitnessStatus, WitnessResolverError> {
        self.inner.resolve_witness(witness_id)
    }
    fn get_block_header(&self, height: NonZeroU32) -> Result<BlockHeader, WitnessResolverError> {
        let header = self.inner.get_block_header(height)?;
        let mut block_headers = self.block_headers.borrow_mut();
        let headers = block_headers.entry(height).or_default();
        if !headers.contains(&header) {
            headers.push(header);
        }
        Ok(header)
    }
    fn check_chain_net(&self, chain_net: ChainNet) -> Result<(), WitnessResolverError> {
        self.inner.check_chain_net(chain_net)
    }
}

/// Fetch the reject list at `source`. Check that an EVM endpoint is on the list's chain.
#[cfg(feature = "esplora")]
async fn fetch_reject_list(
    source: &RejectListSource,
    evm_rpc_urls: &HashMap<u64, String>,
) -> Result<RejectList, Error> {
    match source {
        RejectListSource::Url(url) => Ok(parse_reject_list(
            &crate::abort::race(RejectListClient::new(url)?.get_reject_list()).await?,
        )
        .0),
        RejectListSource::Evm(EvmContract { chain_id, address }) => {
            let url = evm_rpc_urls.get(chain_id).ok_or(Error::NoEvmRpcUrl {
                chain_id: *chain_id,
            })?;
            let client = EvmClient::new(url);
            let actual = client.chain_id().await?;
            if actual != *chain_id {
                return Err(Error::EvmChainIdMismatch {
                    expected: *chain_id,
                    actual,
                });
            }
            reject_list_from_evm(&client.reject_list_entries(address).await?)
        }
    }
}

/// An entry of a reject list kept by an `IRgbRejectList` EVM contract (`IRgbRejectList.Entry`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvmRejectListEntry {
    /// RGB operation output the entry is about, as `<operation ID>/<assignment type>/<index>`
    pub opout: String,
    /// Whether the entry rejects (`true`) or allows (`false`) the opout
    pub reject: bool,
}

/// The entries of a reject list kept by an `IRgbRejectList` EVM contract, as read from it, see
/// [`ResolveRejectList::get_evm_reject_list`](crate::no_wallet::ResolveRejectList::get_evm_reject_list).
#[derive(Debug, PartialEq, Eq)]
pub struct EvmRejectList {
    /// All the entries, in append order, as of the latest block
    pub entries: Vec<EvmRejectListEntry>,
    /// How many of the leading entries were appended in finalized blocks
    pub finalized: usize,
}

/// The reject and allow opouts of a reject list.
pub(crate) type RejectList = (HashSet<RgbOpout>, HashSet<RgbOpout>);

/// Parse a URL list: one opout per line, `!` marks an allow, the last line for an opout wins.
/// Trim lines, skip empty ones, and count invalid ones.
pub(crate) fn parse_reject_list(list: &str) -> (RejectList, usize) {
    let mut opout_map = HashMap::new();
    let mut invalid = 0;
    for line in list.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let (is_allow, opout_str) = line.strip_prefix("!").map_or((false, line), |s| (true, s));
        match RgbOpout::from_str(opout_str) {
            Ok(opout) => {
                opout_map.insert(opout, is_allow);
            }
            Err(_) => invalid += 1,
        }
    }
    let (mut reject, mut allow) = (HashSet::new(), HashSet::new());
    for (opout, allowed) in opout_map {
        if allowed {
            allow.insert(opout);
        } else {
            reject.insert(opout);
        }
    }
    ((reject, allow), invalid)
}

/// The latest finalized entry for an opout decides it.
/// A pending reject also rejects it.
/// A pending allow does not count until final, as a reorg can drop or reorder it.
pub(crate) fn reject_list_from_evm(list: &EvmRejectList) -> Result<RejectList, Error> {
    if list.finalized > list.entries.len() {
        return Err(Error::InvalidRejectList {
            details: format!(
                "{} finalized entries reported out of {}",
                list.finalized,
                list.entries.len()
            ),
        });
    }
    let entries = list
        .entries
        .iter()
        .map(|e| {
            RgbOpout::from_str(&e.opout)
                .map(|opout| (opout, e.reject))
                .map_err(|_| Error::InvalidRejectList {
                    details: format!("invalid opout {}", e.opout),
                })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let (finalized, pending) = entries.split_at(list.finalized);
    let finalized = finalized.iter().copied().collect::<HashMap<_, _>>();
    let mut reject = pending
        .iter()
        .filter(|(_, reject)| *reject)
        .map(|(opout, _)| *opout)
        .collect::<HashSet<_>>();
    let mut allow = HashSet::new();
    for (opout, rejected) in finalized {
        if rejected {
            reject.insert(opout);
        } else if !reject.contains(&opout) {
            allow.insert(opout);
        }
    }
    Ok((reject, allow))
}

/// Return where the reject list of the asset is published, if any.
/// The genesis is already validated, so an invalid global is an internal error.
pub(crate) fn genesis_reject_list_source_validated(
    asset_schema: AssetSchema,
    genesis: &Genesis,
) -> Result<Option<RejectListSource>, Error> {
    let global = |global_type: GlobalStateType| {
        genesis
            .globals
            .get(&global_type)
            .and_then(|values| values.first())
            .map(|value| value.to_inner())
    };
    let source = match asset_schema {
        AssetSchema::Bfa => global(GS_REJECT_LIST)
            .map(RejectListLocation::from_strict_serialized)
            .transpose()
            .map(|location| location.map(RejectListSource::from)),
        AssetSchema::Ifa => global(GS_REJECT_LIST_URL)
            .map(RejectListUrl::from_strict_serialized)
            .transpose()
            .map(|url| url.map(|url| RejectListSource::Url(url.to_string()))),
        AssetSchema::Nia | AssetSchema::Uda | AssetSchema::Cfa => Ok(None),
    };
    source.map_err(|e| Error::Internal {
        details: format!("invalid reject list in a validated genesis: {e}"),
    })
}

/// The opouts among `check_opouts` with a rejected opout on an unshielded path.
pub(crate) fn rejected_opouts(
    ops_dag: &OpsDag,
    reject_opouts: &HashSet<RgbOpout>,
    allow_opouts: &HashSet<RgbOpout>,
    check_opouts: &HashSet<RgbOpout>,
) -> Result<HashSet<RgbOpout>, Error> {
    let mut to_reject = HashSet::new();
    // Shared by the walks: a common history is walked once.
    let mut rejected = HashMap::new();

    // for each opout we are checking, traverse its ancestor chain
    for check_opout in check_opouts {
        // allow shields this path upward: do not traverse this branch further
        if allow_opouts.contains(check_opout) {
            continue;
        }
        // encountering a reject opout on an unshielded path: reject
        if reject_opouts.contains(check_opout) {
            to_reject.insert(*check_opout);
            continue;
        }
        let op_node = ops_dag.op_node(&check_opout.op).ok_or(Error::Internal {
            details: s!("opout not found in DAG"),
        })?;

        if history_rejected(ops_dag, reject_opouts, allow_opouts, op_node, &mut rejected) {
            to_reject.insert(*check_opout);
        }
    }
    Ok(to_reject)
}

/// Whether an opout the reject list rejects is on an unshielded path, caching each operation.
pub(crate) fn history_rejected(
    ops_dag: &OpsDag,
    reject_opouts: &HashSet<RgbOpout>,
    allow_opouts: &HashSet<RgbOpout>,
    start: NodeIndex,
    rejected: &mut HashMap<NodeIndex, bool>,
) -> bool {
    // Depth first. An operation settles after the operations it spends from.
    let mut stack = vec![start];
    while let Some(&node) = stack.last() {
        if rejected.contains_key(&node) {
            stack.pop();
            continue;
        }
        let base = stack.len();
        let mut node_rejected = false;
        for (spent_opout, parent) in ops_dag.spent_opouts(node) {
            // An allow opout shields this branch.
            if allow_opouts.contains(&spent_opout) {
                continue;
            }
            if reject_opouts.contains(&spent_opout) || rejected.get(&parent) == Some(&true) {
                node_rejected = true;
                break;
            }
            if !rejected.contains_key(&parent) {
                stack.push(parent);
            }
        }
        if node_rejected {
            stack.truncate(base);
        } else if stack.len() > base {
            // Settle the parents first, then come back.
            continue;
        }
        rejected.insert(node, node_rejected);
        stack.pop();
    }
    rejected[&start]
}

/// The claims (mint locks) of a consignment left to confirm.
pub(crate) struct PendingClaims {
    pub(crate) bridge_location: BridgeLocation,
    pub(crate) claims: Vec<Claim>,
}

/// The claims of a pending consignment. A schema without mints gives
/// [`Error::ConsignmentValidationFailed`].
pub(crate) fn pending_claims<const TRANSFER: bool>(
    pending: &mut PendingConsignment<TRANSFER>,
    asset_schema: AssetSchema,
) -> Result<Option<PendingClaims>, Error> {
    let claims: Vec<Claim> = pending.pending().unresolved_claims().cloned().collect();
    if claims.is_empty() {
        return Ok(None);
    }
    if !asset_schema.supports_mint() {
        return Err(Error::ConsignmentValidationFailed {
            details: format!("{asset_schema} schema does not support claims"),
        });
    }
    let bridge_location = BridgedFungibleAsset::bridge_location(&pending.consignment().genesis)
        .map_err(|e| Error::Internal {
            details: format!("unexpected bridge location error: {e}"),
        })?;
    Ok(Some(PendingClaims {
        bridge_location,
        claims,
    }))
}

/// Confirm the claims. Return the ones not confirmed yet. An expired mint gives
/// [`Error::MintLockExpired`].
pub(crate) fn resolve_claims<const TRANSFER: bool, R: ResolveClaim>(
    pending: &mut PendingConsignment<TRANSFER>,
    checked: &CheckedClaimResolver<R>,
    claims: &[Claim],
    is_expired: impl Fn(&OpId) -> bool,
) -> Result<Vec<OpId>, Error> {
    let mut unconfirmed = vec![];
    for claim in claims {
        match pending.resolve_claim(checked, claim) {
            Ok(()) => {}
            Err(ClaimResolverError::Unconfirmed(opid)) if is_expired(&opid) => {
                let Claim::Lock { before_block, .. } = claim;
                return Err(Error::MintLockExpired {
                    opid: opid.to_string(),
                    before_block: *before_block,
                });
            }
            Err(ClaimResolverError::Unconfirmed(opid)) => unconfirmed.push(opid),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(unconfirmed)
}

/// Check the inputs and outputs of the terminal operations against the reject list. The
/// terminal operations are the transitions that nothing in the consignment builds on. The
/// genesis is never one, even if nothing spends its outputs.
///
/// Known limit: the builder of the consignment decides which operations are terminal. Any
/// spent output of an operation makes it non-terminal, also when a concealed transition
/// spends it: its inputs count as spent, but nothing is checked in its place.
///
/// The check checks an output of a non-terminal operation only when an operation that the
/// walk reaches spends it, so it never checks the unspent ones. It walks their history only
/// when a terminal operation descends from their operation through known transitions, along
/// a path with no allowed opout. So it does not check that history when each such path has an
/// allowed opout, or when there is no such path: all the spent outputs of the operation are
/// spent by concealed transitions, or by known transitions that are non-terminal in the same
/// way. See <https://github.com/RGB-Tools/rgb-lib/issues/162>.
pub(crate) fn check_terminal_opouts<const TRANSFER: bool>(
    consignment: &ValidConsignment<TRANSFER>,
    reject_opouts: &HashSet<RgbOpout>,
    allow_opouts: &HashSet<RgbOpout>,
) -> Result<(), Error> {
    let terminal_ops = consignment.terminal_ops();
    let mut origins = HashSet::new();
    for KnownTransition { opid, transition } in consignment
        .bundles
        .iter()
        .flat_map(|wb| wb.bundle.known_transitions.iter())
        .filter(|kt| terminal_ops.contains(&kt.opid))
    {
        origins.extend(transition.inputs.iter().copied());
        for (ass_type, typed) in transition.assignments.iter() {
            for no in 0..typed.len_u16() {
                origins.insert(RgbOpout::new(*opid, *ass_type, no));
            }
        }
    }
    let ops_dag = consignment
        .validation_status()
        .ops_dag
        .as_ref()
        .ok_or_else(|| Error::Internal {
            details: s!("no operations DAG to check against the reject list"),
        })?;
    let rejected = rejected_opouts(ops_dag, reject_opouts, allow_opouts, &origins)?;
    if rejected.is_empty() {
        return Ok(());
    }
    let mut opouts: Vec<String> = rejected.iter().map(|o| o.to_string()).collect();
    opouts.sort();
    Err(Error::ConsignmentRejected { opouts })
}

#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) mod tests {
    use super::*;
    #[cfg(feature = "esplora")]
    use crate::wallet::online::fake_esplora;
    use bdk_wallet::bitcoin::{CompactTarget, block::Version, consensus::serialize};
    use std::cell::Cell;
    use std::sync::Mutex;

    const SEND_FIXTURE: &[u8] = include_bytes!("../../tests/fixtures/inspection/send.rgbc");
    const MINT_FIXTURE: &[u8] = include_bytes!("../../tests/fixtures/inspection/mint.rgbc");
    /// An IFA burn: its bundle has the split and the burn that spends it.
    const BURN_FIXTURE: &[u8] = include_bytes!("../../tests/fixtures/inspection/burn.rgbc");
    pub(crate) const REGTEST: &[u8] =
        b"0f9188f13cb7b2c71f2a335e3a4fc328bf5beb436012afca590b1a11466e2206";
    const MAINNET: &[u8] = b"000000000019d6689c085ae165831e934ff763ae46a2a6c172b3f1b60a8ce26f";
    const TIME: u32 = 1_700_000_000;

    #[derive(Clone, Copy)]
    pub(crate) enum Chain {
        Mined(u32),
        Fails,
    }

    pub(crate) type Hits = Arc<Mutex<HashMap<String, usize>>>;

    #[cfg(feature = "camel_case")]
    #[test]
    fn js_shape_validation_enums() {
        let mined = WitnessValidationStatus::Mined {
            height: 1,
            timestamp: 2,
            block_hash: Some(s!("h")),
        };
        assert_eq!(
            serde_json::to_string(&mined).unwrap(),
            r#"{"mined":{"height":1,"timestamp":2,"blockHash":"h"}}"#
        );
        let spv = ValidationWarning::InvalidSpvProof {
            bundle_id: s!("b"),
            txid: s!("t"),
        };
        assert_eq!(
            serde_json::to_string(&spv).unwrap(),
            r#"{"invalidSpvProof":{"bundleId":"b","txid":"t"}}"#
        );
    }

    /// The send fixture without SPV proofs.
    pub(crate) fn send() -> RgbTransfer {
        without_proofs(SEND_FIXTURE)
    }

    /// The BFA mint fixture without SPV proofs.
    fn mint() -> RgbTransfer {
        without_proofs(MINT_FIXTURE)
    }

    fn without_proofs(fixture: &[u8]) -> RgbTransfer {
        let mut transfer = RgbTransfer::load(fixture).unwrap();
        for wb in transfer.bundles.iter_mut() {
            wb.spv_proof = None;
        }
        transfer
    }

    #[cfg(feature = "esplora")]
    /// A fake esplora at tip 110. It serves the given witnesses and headers, and counts requests.
    pub(crate) fn esplora(
        txs: Vec<(RgbTxid, Chain)>,
        headers: Vec<(u32, Option<BlockHeader>)>,
        genesis: &'static [u8],
    ) -> (IndexerConfig, Hits) {
        let (send, mint) = (send(), mint());
        let raw: HashMap<String, Vec<u8>> = send
            .bundled_witnesses()
            .chain(mint.bundled_witnesses())
            .map(|bw| (bw.witness_id().to_string(), serialize(&bw.tx)))
            .collect();
        let hits: Hits = Arc::new(Mutex::new(HashMap::new()));
        let counter = hits.clone();
        let txs: HashMap<String, Chain> =
            txs.into_iter().map(|(id, c)| (id.to_string(), c)).collect();
        let by_hash: HashMap<String, BlockHeader> = headers
            .iter()
            .filter_map(|(_, h)| h.map(|h| (h.block_hash().to_string(), h)))
            .collect();
        let headers: HashMap<u32, Option<BlockHeader>> = headers.into_iter().collect();
        let url = fake_esplora(move |path| {
            *counter.lock().unwrap().entry(path.to_string()).or_default() += 1;
            let ok = |body: Vec<u8>| ("200 OK", body);
            let parts: Vec<&str> = path.split('/').collect();
            match parts.as_slice() {
                [.., "block-height", "0"] => ok(genesis.to_vec()),
                [.., "blocks", "tip", "height"] => ok(b"110".to_vec()),
                [.., "block-height", h] => match headers.get(&h.parse().unwrap()) {
                    Some(Some(header)) => ok(header.block_hash().to_string().into_bytes()),
                    Some(None) => ("400 Bad Request", vec![]),
                    None => ("404 Not Found", vec![]),
                },
                [.., "block", hash, "header"] => {
                    ok(hex::encode(serialize(&by_hash[*hash])).into_bytes())
                }
                [.., "tx", id, kind] => match (txs.get(*id), *kind) {
                    (Some(Chain::Fails), _) => ("400 Bad Request", vec![]),
                    (Some(Chain::Mined(_)), "raw") => ok(raw[*id].clone()),
                    (Some(Chain::Mined(h)), _) => ok(format!(
                        r#"{{"confirmed":true,"block_height":{h},"block_time":{TIME}}}"#
                    )
                    .into_bytes()),
                    _ => ("404 Not Found", vec![]),
                },
                _ => ("404 Not Found", vec![]),
            }
        });
        (IndexerConfig::Esplora { url }, hits)
    }

    pub(crate) fn hits(hits: &Hits, id: RgbTxid) -> usize {
        let hits = hits.lock().unwrap();
        hits.iter()
            .filter(|(p, _)| p.contains(&id.to_string()))
            .map(|(_, n)| n)
            .sum()
    }

    /// The witness of the terminal operations and the history witness of `send.rgbc`.
    pub(crate) fn witnesses() -> (RgbTxid, RgbTxid) {
        let transfer = send();
        let terminal_ops = transfer.terminal_ops();
        let (terminal, history): (Vec<_>, Vec<_>) = transfer.bundles.iter().partition(|wb| {
            wb.bundle
                .known_transitions
                .iter()
                .any(|kt| terminal_ops.contains(&kt.opid))
        });
        assert_eq!((terminal.len(), history.len()), (1, 1));
        (terminal[0].witness_id(), history[0].witness_id())
    }

    #[cfg(feature = "esplora")]
    fn validate(
        bytes: &[u8],
        indexer: &IndexerConfig,
        min_confirmations: Option<u8>,
        offchain_txid: Option<String>,
    ) -> Result<ConsignmentValidation, Error> {
        validate_expecting(bytes, indexer, min_confirmations, offchain_txid, None)
    }

    #[cfg(feature = "esplora")]
    fn validate_expecting(
        bytes: &[u8],
        indexer: &IndexerConfig,
        min_confirmations: Option<u8>,
        offchain_txid: Option<String>,
        expected_asset_id: Option<String>,
    ) -> Result<ConsignmentValidation, Error> {
        crate::block_on(validate_consignment(
            bytes,
            indexer,
            &HashMap::new(),
            min_confirmations,
            &ValidationOptions {
                bitcoin_network: BitcoinNetwork::Regtest,
                offchain_txid,
                expected_asset_id,
                inspect: None,
            },
        ))
    }

    #[cfg(feature = "esplora")]
    fn validate_inspecting(
        bytes: &[u8],
        indexer: &IndexerConfig,
        offchain_txid: Option<String>,
        bundle_filter: BundleFilter,
    ) -> Result<ConsignmentValidation, Error> {
        crate::block_on(validate_consignment(
            bytes,
            indexer,
            &HashMap::new(),
            None,
            &ValidationOptions {
                inspect: Some(bundle_filter),
                ..regtest(offchain_txid)
            },
        ))
    }

    fn save(consignment: impl FileContent) -> Vec<u8> {
        let mut bytes = vec![];
        consignment.save(&mut bytes).unwrap();
        bytes
    }

    /// The proof that a TX is the only one in its block.
    fn empty_path_proof(height: u32, pos: u32) -> SpvProof {
        SpvProof {
            block_height: NonZeroU32::new(height).unwrap(),
            pos,
            merkle: Confined::try_from(vec![]).unwrap(),
        }
    }

    /// The header of a block with `txid` as its only TX.
    fn only_tx_header(txid: RgbTxid) -> BlockHeader {
        BlockHeader {
            version: Version::ONE,
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: TxMerkleNode::from_byte_array(txid.to_byte_array()),
            time: TIME,
            bits: CompactTarget::from_consensus(0x207fffff),
            nonce: 0,
        }
    }

    pub(crate) fn with_proof(height: u32, txid: RgbTxid) -> (Vec<u8>, BlockHeader) {
        let mut transfer = send();
        transfer.modify_bundle(txid, |wb| wb.spv_proof = Some(empty_path_proof(height, 0)));
        (save(transfer), only_tx_header(txid))
    }

    fn mined(txid: RgbTxid, height: u32) -> ValidatedWitness {
        ValidatedWitness {
            txid: txid.to_string(),
            status: WitnessValidationStatus::Mined {
                height,
                timestamp: TIME as i64,
                block_hash: None,
            },
            from_consignment: false,
        }
    }

    fn proven(txid: RgbTxid, height: u32, header: &BlockHeader) -> ValidatedWitness {
        ValidatedWitness {
            txid: txid.to_string(),
            status: WitnessValidationStatus::Mined {
                height,
                timestamp: header.time as i64,
                block_hash: Some(header.block_hash().to_string()),
            },
            from_consignment: false,
        }
    }

    fn sorted(mut witnesses: Vec<ValidatedWitness>) -> Vec<ValidatedWitness> {
        witnesses.sort_by(|a, b| a.txid.cmp(&b.txid));
        witnesses
    }

    fn failed(result: Result<ConsignmentValidation, Error>) -> bool {
        matches!(result, Err(Error::ConsignmentValidationFailed { .. }))
    }

    fn network(result: Result<ConsignmentValidation, Error>) -> bool {
        matches!(result, Err(Error::Network { .. }))
    }

    /// A witness resolver that knows the given TXs. It gives the headers one per request, then
    /// the last one.
    struct Witnesses {
        txs: HashMap<RgbTxid, (bitcoin::Transaction, WitnessOrd)>,
        chain_net_ok: bool,
        headers: Vec<BlockHeader>,
        header_requests: Cell<usize>,
        lookups: RefCell<Vec<RgbTxid>>,
    }

    impl Witnesses {
        fn with_headers(mut self, headers: Vec<BlockHeader>) -> Self {
            self.headers = headers;
            self
        }
    }

    impl ResolveWitness for Witnesses {
        fn resolve_witness(&self, id: RgbTxid) -> Result<WitnessStatus, WitnessResolverError> {
            self.lookups.borrow_mut().push(id);
            Ok(self
                .txs
                .get(&id)
                .map_or(WitnessStatus::Unresolved, |(tx, ord)| {
                    WitnessStatus::Resolved(tx.clone(), *ord)
                }))
        }
        fn get_block_header(&self, _: NonZeroU32) -> Result<BlockHeader, WitnessResolverError> {
            let r = self.header_requests.replace(self.header_requests.get() + 1);
            self.headers
                .get(r.min(self.headers.len().saturating_sub(1)))
                .copied()
                .ok_or(WitnessResolverError::NotSupported)
        }
        fn check_chain_net(&self, _: ChainNet) -> Result<(), WitnessResolverError> {
            if self.chain_net_ok {
                Ok(())
            } else {
                Err(WitnessResolverError::WrongChainNet)
            }
        }
    }

    /// The witnesses of `transfer` in `mined`, mined at the given heights.
    fn chain(transfer: &RgbTransfer, mined: &[(RgbTxid, u32)], chain_net_ok: bool) -> Witnesses {
        let txs = transfer
            .bundled_witnesses()
            .filter_map(|bw| {
                let (_, h) = mined.iter().find(|(id, _)| *id == bw.witness_id())?;
                let pos = WitnessPos::bitcoin(NonZeroU32::new(*h).unwrap(), TIME as i64).unwrap();
                Some((bw.witness_id(), (bw.tx.clone(), WitnessOrd::Mined(pos))))
            })
            .collect();
        Witnesses {
            txs,
            chain_net_ok,
            headers: vec![],
            header_requests: Cell::new(0),
            lookups: RefCell::new(vec![]),
        }
    }

    fn regtest(offchain_txid: Option<String>) -> ValidationOptions {
        ValidationOptions {
            bitcoin_network: BitcoinNetwork::Regtest,
            offchain_txid,
            expected_asset_id: None,
            inspect: None,
        }
    }

    #[cfg(feature = "esplora")]
    #[test]
    fn validate_consignment_fail() {
        let send_bytes = save(send());
        let (terminal, history) = witnesses();
        let all_mined = vec![(terminal, Chain::Mined(110)), (history, Chain::Mined(100))];
        let (indexer, requests) = esplora(all_mined.clone(), vec![], REGTEST);

        // another asset fails before the offchain TXID check and any witness request
        let expected = mint().contract_id().to_string();
        let mismatch = Err(Error::AssetIdMismatch {
            expected: expected.clone(),
            actual: send().contract_id().to_string(),
        });
        // the error gives the canonical ID
        let bare = expected.trim_start_matches("rgb:").replace('-', "");
        assert_ne!(bare, expected);
        assert_eq!(
            validate_expecting(&send_bytes, &indexer, None, None, Some(bare)),
            mismatch
        );
        let contract = save(send().into_contract());
        assert_eq!(
            validate_expecting(
                &contract,
                &indexer,
                None,
                Some(terminal.to_string()),
                Some(expected)
            ),
            mismatch
        );
        assert_eq!(
            (hits(&requests, terminal), hits(&requests, history)),
            (0, 0)
        );

        assert_eq!(
            validate(b"not a consignment", &indexer, None, None),
            Err(Error::InvalidConsignment)
        );
        // the magic of the validated copy that rgb-lib keeps
        let mut validated = send_bytes.clone();
        assert_eq!(&validated[4..7], b"TFR");
        validated[4..7].copy_from_slice(b"VTF");
        serde_json::to_writer(&mut validated, &ValidationStatus::default()).unwrap();
        assert_eq!(
            validate(&validated, &indexer, None, None),
            Err(Error::InvalidConsignment)
        );
        let schema = save(NonInflatableAsset::schema_definition());
        assert_eq!(
            validate(&schema, &indexer, None, None),
            Err(Error::InvalidConsignment)
        );
        // the expected asset ID is parsed after the offchain TXID and before the consignment
        assert_eq!(
            validate_expecting(
                &send_bytes,
                &indexer,
                None,
                Some(s!("invalid")),
                Some(s!("invalid"))
            ),
            Err(Error::InvalidTxid)
        );
        assert_eq!(
            validate_expecting(
                b"not a consignment",
                &indexer,
                None,
                None,
                Some(s!("invalid"))
            ),
            Err(Error::InvalidContractId {
                contract_id: s!("invalid")
            })
        );
        let zeros = "0".repeat(64);
        assert_eq!(
            validate(&send_bytes, &indexer, None, Some(zeros.clone())),
            Err(Error::OffchainTxidNotFound { txid: zeros })
        );
        assert_eq!(
            validate(&contract, &indexer, None, Some(terminal.to_string())),
            Err(Error::OffchainTxidNotFound {
                txid: terminal.to_string()
            })
        );

        // a contract that carries the bundles
        let transfer = send();
        let mut contract = transfer.clone().into_contract();
        contract.bundles = transfer.bundles.clone();
        assert!(failed(validate(&save(contract), &indexer, None, None)));
        // a tampered transition
        let mut transfer = send();
        let bundle = &mut transfer.bundles[0].bundle;
        let mut kts = bundle.known_transitions.to_vec();
        kts[0].transition.nonce ^= 1;
        bundle.known_transitions = Confined::try_from(kts).unwrap();
        let tampered = save(transfer);
        assert!(failed(validate(&tampered, &indexer, None, None)));
        assert!(failed(validate_inspecting(
            &tampered,
            &indexer,
            None,
            BundleFilter::All
        )));

        let (mainnet, _) = esplora(all_mined, vec![], MAINNET);
        assert!(matches!(
            validate(&send_bytes, &mainnet, None, None),
            Err(Error::InvalidIndexer { .. })
        ));
    }

    #[cfg(feature = "esplora")]
    #[test]
    fn validate_consignment_witnesses() {
        let (terminal, history) = witnesses();
        let send = send();
        let send_bytes = save(send.clone());
        let both = vec![(terminal, Chain::Mined(110)), (history, Chain::Mined(100))];
        let (indexer, _) = esplora(both, vec![], REGTEST);

        // both mined
        let valid = validate(&send_bytes, &indexer, None, None).unwrap();
        assert_eq!(
            valid,
            ConsignmentValidation {
                consignment_id: send.consignment_id().to_string(),
                is_transfer: true,
                asset_id: send.contract_id().to_string(),
                asset_schema: AssetSchema::Nia,
                safe_height: None,
                witnesses: sorted(vec![mined(terminal, 110), mined(history, 100)]),
                warnings: vec![],
                inspection: None,
            }
        );
        let inspect = |filter: BundleFilter| inspect_consignment(&send_bytes, filter).unwrap();
        // a witness to inspect that is invalid or absent is refused before any witness is resolved
        let (unbroadcast, requests) = esplora(vec![(history, Chain::Mined(100))], vec![], REGTEST);
        assert_eq!(
            validate_inspecting(
                &send_bytes,
                &unbroadcast,
                None,
                BundleFilter::Witness(s!("invalid"))
            ),
            Err(Error::InvalidTxid)
        );
        let zeros = "0".repeat(64);
        assert_eq!(
            validate_inspecting(
                &send_bytes,
                &unbroadcast,
                None,
                BundleFilter::Witness(zeros.clone())
            ),
            Err(Error::RgbInspection {
                details: format!("witness {zeros} not found in the consignment")
            })
        );
        assert_eq!(
            (hits(&requests, terminal), hits(&requests, history)),
            (0, 0)
        );
        // an invalid consignment gives the validation error
        assert!(failed(validate_inspecting(
            &send_bytes,
            &unbroadcast,
            None,
            BundleFilter::Terminals
        )));
        // a witness above the safe height, for the expected asset
        let asset_id = send.contract_id().to_string();
        let valid =
            validate_expecting(&send_bytes, &indexer, Some(6), None, Some(asset_id.clone()))
                .unwrap();
        assert_eq!(valid.asset_id, asset_id);
        assert_eq!(valid.safe_height, Some(105));
        assert_eq!(
            valid.warnings,
            vec![ValidationWarning::UnsafeHistory {
                txids: vec![terminal.to_string()]
            }]
        );
        let valid = validate(&send_bytes, &indexer, Some(1), None).unwrap();
        assert_eq!((valid.safe_height, valid.warnings), (Some(110), vec![]));
        assert!(
            validate(&send_bytes, &indexer, Some(0), None)
                .unwrap()
                .warnings
                .is_empty()
        );
        // a contract has no witness
        let contract = save(send.clone().into_contract());
        let valid =
            validate_expecting(&contract, &indexer, Some(1), None, Some(asset_id.clone())).unwrap();
        assert!(!valid.is_transfer && valid.witnesses.is_empty() && valid.warnings.is_empty());
        assert_eq!(valid.asset_id, asset_id);
        // a contract inspection gives the asset only
        let contract_inspection = validate_inspecting(&contract, &indexer, None, BundleFilter::All)
            .unwrap()
            .inspection
            .unwrap();
        assert!(!contract_inspection.is_transfer && contract_inspection.witnesses.is_empty());
        assert_eq!(
            contract_inspection.genesis,
            inspect(BundleFilter::All).genesis
        );

        // a history witness absent from the chain
        let (indexer, _) = esplora(vec![(terminal, Chain::Mined(110))], vec![], REGTEST);
        assert!(failed(validate(&send_bytes, &indexer, None, None)));
        // an unbroadcast terminal witness
        let (indexer, _) = esplora(vec![(history, Chain::Mined(100))], vec![], REGTEST);
        assert!(failed(validate(&send_bytes, &indexer, None, None)));

        // an unbroadcast transfer accepted through the offchain TXID, never asked to the indexer
        let txs = vec![(terminal, Chain::Fails), (history, Chain::Mined(100))];
        let (indexer, requests) = esplora(txs, vec![], REGTEST);
        let offchain = Some(terminal.to_string());
        let valid = validate(&send_bytes, &indexer, None, offchain.clone()).unwrap();
        let tentative = ValidatedWitness {
            txid: terminal.to_string(),
            status: WitnessValidationStatus::Tentative,
            from_consignment: true,
        };
        assert_eq!(
            valid.witnesses,
            sorted(vec![tentative, mined(history, 100)])
        );
        for min_confirmations in [0, 1] {
            let valid = validate(
                &send_bytes,
                &indexer,
                Some(min_confirmations),
                offchain.clone(),
            );
            assert_eq!(
                valid.unwrap().warnings,
                vec![ValidationWarning::UnsafeHistory {
                    txids: vec![terminal.to_string()]
                }]
            );
        }
        // the unbroadcast transfer is inspected from the consignment
        for filter in [
            BundleFilter::All,
            BundleFilter::Terminals,
            BundleFilter::Witness(terminal.to_string()),
            BundleFilter::Witness(history.to_string()),
        ] {
            let valid =
                validate_inspecting(&send_bytes, &indexer, offchain.clone(), filter.clone())
                    .unwrap();
            assert_eq!(valid.inspection, Some(inspect(filter)));
        }
        assert_eq!(hits(&requests, terminal), 0);
        // the history is still checked
        let (indexer, _) = esplora(vec![(terminal, Chain::Fails)], vec![], REGTEST);
        assert!(failed(validate(&send_bytes, &indexer, None, offchain)));

        // a failed lookup and a mined height of 0 are indexer failures
        let txs = vec![(terminal, Chain::Mined(110)), (history, Chain::Fails)];
        let (indexer, _) = esplora(txs, vec![], REGTEST);
        assert!(network(validate(&send_bytes, &indexer, None, None)));
        let txs = vec![(terminal, Chain::Mined(110)), (history, Chain::Mined(0))];
        let (indexer, _) = esplora(txs, vec![], REGTEST);
        assert!(network(validate(&send_bytes, &indexer, None, None)));
    }

    #[cfg(feature = "esplora")]
    #[test]
    fn validate_consignment_spv() {
        let (terminal, history) = witnesses();
        let both = vec![(terminal, Chain::Mined(110)), (history, Chain::Mined(100))];

        // a valid proof spares the TX lookup
        let (bytes, header) = with_proof(7, history);
        let (indexer, requests) = esplora(both.clone(), vec![(7, Some(header))], REGTEST);
        let valid = validate(&bytes, &indexer, None, None).unwrap();
        assert_eq!(
            valid.witnesses,
            sorted(vec![mined(terminal, 110), proven(history, 7, &header)])
        );
        assert!(valid.warnings.is_empty());
        assert_eq!(hits(&requests, history), 0);

        // an invalid proof gives a warning
        let mut wrong = header;
        wrong.merkle_root = TxMerkleNode::all_zeros();
        let (indexer, _) = esplora(both.clone(), vec![(7, Some(wrong))], REGTEST);
        let valid = validate(&bytes, &indexer, None, None).unwrap();
        let bundle_id = RgbTransfer::load(&bytes[..])
            .unwrap()
            .bundles
            .iter()
            .find(|wb| wb.witness_id() == history)
            .unwrap()
            .bundle
            .bundle_id();
        assert_eq!(
            valid.warnings,
            vec![ValidationWarning::InvalidSpvProof {
                bundle_id: bundle_id.to_string(),
                txid: history.to_string()
            }]
        );

        // a failed header lookup is an indexer failure
        let (indexer, requests) = esplora(both, vec![(7, None)], REGTEST);
        assert!(network(validate(&bytes, &indexer, None, None)));
        assert_eq!(hits(&requests, history), 0);

        // the proof of the offchain witness is checked, its TX is not fetched
        let (bytes, mut header) = with_proof(8, terminal);
        header.merkle_root = TxMerkleNode::all_zeros();
        let txs = vec![(terminal, Chain::Fails), (history, Chain::Mined(100))];
        let (indexer, requests) = esplora(txs, vec![(8, Some(header))], REGTEST);
        let valid = validate(&bytes, &indexer, None, Some(terminal.to_string())).unwrap();
        assert!(
            valid
                .witnesses
                .iter()
                .any(|w| w.txid == terminal.to_string()
                    && w.from_consignment
                    && w.status == WitnessValidationStatus::Tentative)
        );
        assert!(matches!(
            valid.warnings.as_slice(),
            [ValidationWarning::InvalidSpvProof { txid, .. }] if *txid == terminal.to_string()
        ));
        assert_eq!(hits(&requests, terminal), 0);
        assert_eq!(requests.lock().unwrap().get("/block-height/8"), Some(&1));
    }

    #[cfg(feature = "esplora")]
    #[test]
    fn validate_consignment_mint() {
        #[cfg(feature = "esplora")]
        use crate::api::evm::tests::{
            funds_in_call, mock_eth_call_hits, mock_finalized_block, mock_rpc,
        };

        let mint = mint();
        let bytes = save(mint.clone());
        let txs = mint
            .bundled_witnesses()
            .map(|bw| (bw.witness_id(), Chain::Mined(100)))
            .collect();
        let (indexer, _) = esplora(txs, vec![], REGTEST);
        let config = ValidationConfig {
            chain_net: ChainNet::BitcoinRegtest,
            build_ops_dag: false,
            safe_height: None,
        };
        let mut pending = mint
            .clone()
            .validate_deterministic(&AssetSchema::Bfa.schema_rules(), &config)
            .unwrap();
        let claims = pending_claims(&mut pending, AssetSchema::Bfa)
            .unwrap()
            .unwrap()
            .claims;
        let [
            Claim::Lock {
                opid,
                witness_id,
                amount,
                ..
            },
        ] = claims[..]
        else {
            panic!("one claim expected: {claims:?}");
        };
        let call = funds_in_call(&LockId::with(opid, witness_id), amount);
        let run = |urls: HashMap<u64, String>| {
            crate::block_on(validate_consignment(
                &bytes,
                &indexer,
                &urls,
                None,
                &ValidationOptions {
                    bitcoin_network: BitcoinNetwork::Regtest,
                    offchain_txid: None,
                    expected_asset_id: None,
                    inspect: None,
                },
            ))
        };
        // the node on `chain`, finalized at `finalized`, with the lock recorded in block `record`
        let check = |chain: &str, finalized: u64, record: u64| {
            let mut server = mockito::Server::new();
            let _chain_id = mock_rpc(
                &mut server,
                r#"{"method":"eth_chainId"}"#,
                &format!(r#""result":"{chain}""#),
            );
            let _finalized = mock_finalized_block(&mut server, finalized);
            let _record = mock_eth_call_hits(
                &mut server,
                &format!("0x{finalized:x}"),
                &call,
                &format!("0x{record:064x}"),
                usize::from(chain == "0x7a69"),
            );
            // a lock that is not final does not count
            let latest =
                mock_eth_call_hits(&mut server, "latest", &call, &format!("0x{:064x}", 1), 0);
            let result = run(HashMap::from([(31337, server.url())]));
            latest.assert();
            result
        };

        assert_eq!(
            run(HashMap::new()),
            Err(Error::NoEvmRpcUrl { chain_id: 31337 })
        );
        assert_eq!(
            check("0x1", 0x20, 1),
            Err(Error::EvmChainIdMismatch {
                expected: 31337,
                actual: 1
            })
        );
        assert_eq!(
            check("0x7a69", 1, 0),
            Err(Error::MintLockNotFound {
                opid: opid.to_string()
            })
        );
        assert!(matches!(
            check("0x7a69", 0xffffffff, 0),
            Err(Error::MintLockExpired { .. })
        ));
        let valid = check("0x7a69", 0x20, 1).unwrap();
        assert_eq!(valid.asset_schema, AssetSchema::Bfa);
        assert_eq!(valid.asset_id, mint.contract_id().to_string());
        assert_eq!(valid.witnesses, vec![mined(witness_id, 100)]);

        // caller-supplied resolvers
        struct Claims {
            chain_id: u64,
            confirmed: bool,
        }
        impl ResolveClaim for Claims {
            fn evm_chain_id(&self) -> Result<u64, ClaimResolverError> {
                Ok(self.chain_id)
            }
            fn is_confirmed(
                &self,
                _: &BridgeLocation,
                _: &Claim,
            ) -> Result<bool, ClaimResolverError> {
                Ok(self.confirmed)
            }
        }
        let witnesses = chain(&mint, &[(witness_id, 100)], true);
        let run = |claims: Option<&dyn ResolveClaim>| {
            validate_consignment_with_resolver(
                &bytes,
                &witnesses,
                claims,
                None,
                None,
                &regtest(None),
            )
        };
        assert_eq!(run(None), Err(Error::NoClaimResolver));
        let valid = run(Some(&Claims {
            chain_id: 31337,
            confirmed: true,
        }))
        .unwrap();
        assert_eq!(valid.asset_schema, AssetSchema::Bfa);
        assert_eq!(valid.witnesses, vec![mined(witness_id, 100)]);
        assert_eq!(
            run(Some(&Claims {
                chain_id: 31337,
                confirmed: false,
            })),
            Err(Error::MintLockNotFound {
                opid: opid.to_string()
            })
        );
        assert_eq!(
            run(Some(&Claims {
                chain_id: 31338,
                confirmed: true,
            })),
            Err(Error::EvmChainIdMismatch {
                expected: 31337,
                actual: 31338
            })
        );
    }

    #[test]
    fn validate_consignment_with_resolver_witnesses() {
        let send = send();
        let bytes = save(send.clone());
        let (terminal, history) = witnesses();
        let run = |witnesses: &Witnesses, safe_height: Option<u32>, options: &ValidationOptions| {
            validate_consignment_with_resolver(
                &bytes,
                witnesses,
                None,
                None,
                safe_height.and_then(NonZeroU32::new),
                options,
            )
        };

        assert!(failed(run(&chain(&send, &[], true), None, &regtest(None))));

        // the offchain witness is taken from the consignment, with no warning
        let offchain = regtest(Some(terminal.to_string()));
        let valid = run(&chain(&send, &[(history, 100)], true), None, &offchain).unwrap();
        let tentative = ValidatedWitness {
            txid: terminal.to_string(),
            status: WitnessValidationStatus::Tentative,
            from_consignment: true,
        };
        assert_eq!(
            valid,
            ConsignmentValidation {
                consignment_id: send.consignment_id().to_string(),
                is_transfer: true,
                asset_id: send.contract_id().to_string(),
                asset_schema: AssetSchema::Nia,
                safe_height: None,
                witnesses: sorted(vec![tentative, mined(history, 100)]),
                warnings: vec![],
                inspection: None,
            }
        );

        let both = chain(&send, &[(terminal, 110), (history, 100)], true);
        let valid = run(&both, Some(110), &regtest(None)).unwrap();
        assert_eq!(valid.safe_height, Some(110));
        assert_eq!(
            valid.witnesses,
            sorted(vec![mined(terminal, 110), mined(history, 100)])
        );
        assert!(valid.warnings.is_empty());
        assert_eq!(
            run(&both, Some(109), &regtest(None)).unwrap().warnings,
            vec![ValidationWarning::UnsafeHistory {
                txids: vec![terminal.to_string()]
            }]
        );
        // the resolver variant inspects the validated consignment when requested
        let mut options = regtest(None);
        options.inspect = Some(BundleFilter::Terminals);
        assert_eq!(
            run(&both, None, &options).unwrap().inspection,
            Some(inspect_consignment(&bytes, BundleFilter::Terminals).unwrap())
        );

        let expected = mint().contract_id().to_string();
        let mut options = regtest(None);
        options.expected_asset_id = Some(expected.clone());
        assert_eq!(
            run(&both, None, &options),
            Err(Error::AssetIdMismatch {
                expected,
                actual: send.contract_id().to_string()
            })
        );
        let mut options = offchain.clone();
        options.bitcoin_network = BitcoinNetwork::Testnet;
        assert!(failed(run(&both, None, &options)));
        let wrong_net = chain(&send, &[(terminal, 110), (history, 100)], false);
        assert!(network(run(&wrong_net, None, &regtest(None))));
        assert_eq!(
            validate_consignment_with_resolver(
                b"not a consignment",
                &both,
                None,
                None,
                None,
                &regtest(None)
            ),
            Err(Error::InvalidConsignment)
        );
    }

    #[test]
    fn validate_consignment_with_resolver_block_hash() {
        let (terminal, history) = witnesses();
        let (bytes, header) = with_proof(100, history);
        let transfer = RgbTransfer::load(&bytes[..]).unwrap();
        let run = |witnesses: &Witnesses| {
            validate_consignment_with_resolver(&bytes, witnesses, None, None, None, &regtest(None))
                .unwrap()
        };
        let invalid_spv_proof = |valid: &ConsignmentValidation| {
            matches!(
                valid.warnings.as_slice(),
                [ValidationWarning::InvalidSpvProof { txid, .. }] if *txid == history.to_string()
            )
        };
        let status = |valid: &ConsignmentValidation| {
            valid
                .witnesses
                .iter()
                .find(|w| w.txid == history.to_string())
                .unwrap()
                .clone()
        };

        // a valid proof gives the hash of its block, a witness with no proof gives none
        let valid = run(&chain(&transfer, &[(terminal, 110)], true).with_headers(vec![header]));
        assert_eq!(
            valid.witnesses,
            sorted(vec![mined(terminal, 110), proven(history, 100, &header)])
        );
        assert!(valid.warnings.is_empty());

        // an invalid proof gives no hash, also when the lookup finds the witness at its time
        let known = || chain(&transfer, &[(terminal, 110), (history, 100)], true);
        let mut other = header;
        other.merkle_root = TxMerkleNode::all_zeros();
        other.time = TIME + 1;
        let valid = run(&known().with_headers(vec![other]));
        assert_eq!(status(&valid), mined(history, 100));
        assert!(invalid_spv_proof(&valid));
        other.time = TIME;
        let valid = run(&known().with_headers(vec![other]));
        assert_eq!(status(&valid), mined(history, 100));
        assert!(invalid_spv_proof(&valid));

        // a resolver with no headers gives no hash
        let valid = run(&known());
        assert_eq!(status(&valid), mined(history, 100));
        assert!(valid.warnings.is_empty());
    }

    #[test]
    fn validate_consignment_with_resolver_competing_headers() {
        let (terminal, history) = witnesses();
        let mut transfer = send();
        for txid in [history, terminal] {
            transfer.modify_bundle(txid, |wb| wb.spv_proof = Some(empty_path_proof(100, 0)));
        }
        let bytes = save(transfer.clone());
        // the terminal proof never verifies, so the validation looks the terminal up
        let header = only_tx_header(history);
        let status_with = |headers: Vec<BlockHeader>| {
            let witnesses = chain(&transfer, &[(terminal, 100)], true).with_headers(headers);
            let valid = validate_consignment_with_resolver(
                &bytes,
                &witnesses,
                None,
                None,
                None,
                &regtest(None),
            )
            .unwrap();
            assert_eq!(witnesses.header_requests.get(), 2);
            assert!(matches!(
                valid.warnings.as_slice(),
                [ValidationWarning::InvalidSpvProof { txid, .. }] if *txid == terminal.to_string()
            ));
            let status = |txid: RgbTxid| {
                valid
                    .witnesses
                    .iter()
                    .find(|w| w.txid == txid.to_string())
                    .unwrap()
                    .status
                    .clone()
            };
            assert_eq!(status(terminal), mined(terminal, 100).status);
            status(history)
        };
        let proven_status = |header: &BlockHeader| proven(history, 100, header).status;

        assert_eq!(status_with(vec![header, header]), proven_status(&header));
        // the timestamp tells which header verified the proof
        let mut later = header;
        later.time += 1;
        let status = status_with(vec![header, later]);
        assert!([proven_status(&header), proven_status(&later)].contains(&status));
        // two headers with the same timestamp give no hash
        let mut competing = header;
        competing.nonce += 1;
        assert_eq!(
            status_with(vec![header, competing]),
            WitnessValidationStatus::Mined {
                height: 100,
                timestamp: header.time as i64,
                block_hash: None,
            }
        );

        // both witnesses in one block: a header that fails a proof gives no hash to any witness
        let mut transfer = send();
        transfer.modify_bundle(history, |wb| {
            wb.spv_proof = Some(SpvProof {
                merkle: Confined::try_from(vec![TxMerkleNode::from_byte_array(
                    terminal.to_byte_array(),
                )])
                .unwrap(),
                ..empty_path_proof(100, 0)
            })
        });
        transfer.modify_bundle(terminal, |wb| {
            wb.spv_proof = Some(SpvProof {
                merkle: Confined::try_from(vec![TxMerkleNode::from_byte_array(
                    history.to_byte_array(),
                )])
                .unwrap(),
                ..empty_path_proof(100, 1)
            })
        });
        let mut block = header;
        block.merkle_root = TxMerkleNode::from_raw_hash(
            bitcoin::merkle_tree::calculate_root([history, terminal].into_iter())
                .unwrap()
                .to_raw_hash(),
        );
        let mut other = block;
        other.merkle_root = TxMerkleNode::all_zeros();
        let witnesses = chain(&transfer, &[(terminal, 100), (history, 100)], true)
            .with_headers(vec![block, other]);
        let valid = validate_consignment_with_resolver(
            &save(transfer),
            &witnesses,
            None,
            None,
            None,
            &regtest(None),
        )
        .unwrap();
        assert_eq!(witnesses.header_requests.get(), 2);
        // the validation looks up only the witness whose proof fails
        let [failed] = witnesses.lookups.borrow()[..] else {
            panic!("expected one lookup");
        };
        assert!(matches!(
            valid.warnings.as_slice(),
            [ValidationWarning::InvalidSpvProof { txid, .. }] if *txid == failed.to_string()
        ));
        let passed = if failed == history { terminal } else { history };
        assert_eq!(
            sorted(valid.witnesses),
            sorted(vec![mined(failed, 100), proven(passed, 100, &block)])
        );
    }

    #[test]
    fn validate_consignment_with_resolver_witness_listed_twice() {
        let burn = RgbTransfer::load(BURN_FIXTURE).unwrap();
        let [original] = &burn.bundles[..] else {
            panic!("expected the bundle of the burn only");
        };
        let witness_id = original.witness_id();
        // the split comes first, as the burn spends it
        let mut opids: Vec<(bool, OpId)> = original
            .bundle
            .known_transitions
            .iter()
            .map(|kt| (kt.transition.transition_type == TS_BURN, kt.opid))
            .collect();
        opids.sort();
        assert!(matches!(&opids[..], [(false, _), (true, _)]));
        let valid = Some(empty_path_proof(100, 0));
        // the block of an empty path has no TX at position 1
        let invalid = Some(empty_path_proof(100, 1));
        let header = only_tx_header(witness_id);

        // the witness in two bundles, each with one of the transitions and the given proof
        let listed_twice = |proofs: [Option<SpvProof>; 2]| {
            let bundles: Vec<_> = opids
                .iter()
                .zip(proofs)
                .map(|((_, opid), proof)| {
                    let mut wb = original.clone();
                    wb.bundle = wb.bundle.to_concealed_except(*opid).unwrap();
                    wb.spv_proof = proof;
                    wb
                })
                .collect();
            let mut transfer = burn.clone();
            transfer.bundles = Confined::try_from(bundles).unwrap();
            transfer
        };
        let validate_with = |proofs: [Option<SpvProof>; 2], witnesses: &Witnesses| {
            let valid = validate_consignment_with_resolver(
                &save(listed_twice(proofs)),
                witnesses,
                None,
                None,
                None,
                &regtest(None),
            )
            .unwrap();
            let [witness] = &valid.witnesses[..] else {
                panic!("expected the witness of the burn only");
            };
            assert_eq!(witness.txid, witness_id.to_string());
            (witness.status.clone(), valid.warnings)
        };
        let unknown = chain(&burn, &[], true).with_headers(vec![header]);
        let known = || chain(&burn, &[(witness_id, 100)], true).with_headers(vec![header]);
        let looked_up = mined(witness_id, 100).status;

        // the proof of the first bundle gives the hash, whatever the second bundle has
        for second in [valid.clone(), invalid.clone(), None] {
            let (status, warnings) = validate_with([valid.clone(), second], &unknown);
            assert_eq!(status, proven(witness_id, 100, &header).status);
            assert!(warnings.is_empty());
        }
        // with no valid proof in the first bundle, the lookup gives no hash
        let (status, warnings) = validate_with([None, valid.clone()], &known());
        assert_eq!(status, looked_up);
        assert!(warnings.is_empty());
        let (status, warnings) = validate_with([invalid, valid.clone()], &known());
        assert_eq!(status, looked_up);
        assert!(matches!(
            warnings.as_slice(),
            [ValidationWarning::InvalidSpvProof { txid, .. }] if *txid == witness_id.to_string()
        ));

        // a known header that verifies a proof gives no hash when the validation did not verify it
        let block_headers = HashMap::from([(NonZeroU32::new(100).unwrap(), vec![header])]);
        let with_known_header = |proofs: [Option<SpvProof>; 2], witnesses: &Witnesses| {
            let transfer = listed_twice(proofs);
            let (schema, mut pending) =
                validate_start(&transfer, None, None, None, None, &regtest(None)).unwrap();
            pending
                .pending()
                .resolve_all(&OffchainResolverWasm {
                    witness_id: None,
                    consignment: &transfer,
                    fallback: witnesses,
                })
                .unwrap();
            let valid = pending.finalize();
            ConsignmentValidation::new(&valid, schema, None, None, &block_headers, None)
        };
        // the second proof
        let validation = with_known_header([None, valid.clone()], &known());
        assert_eq!(validation.witnesses, vec![mined(witness_id, 100)]);
        assert!(validation.warnings.is_empty());
        // a proof that the resolved header failed
        let mut wrong = header;
        wrong.merkle_root = TxMerkleNode::all_zeros();
        let witnesses = chain(&burn, &[(witness_id, 100)], true).with_headers(vec![wrong]);
        let validation = with_known_header([valid, None], &witnesses);
        assert_eq!(validation.witnesses, vec![mined(witness_id, 100)]);
        assert!(matches!(
            validation.warnings.as_slice(),
            [ValidationWarning::InvalidSpvProof { txid, .. }] if *txid == witness_id.to_string()
        ));
    }

    #[test]
    fn validate_consignment_with_resolver_reject_list() {
        struct Lists {
            url_list: Result<String, Error>,
            evm_list: (Vec<EvmRejectListEntry>, usize),
            read: RefCell<Vec<RejectListSource>>,
        }
        impl ResolveRejectList for Lists {
            fn get_url_reject_list(&self, url: &str) -> Result<String, Error> {
                self.read
                    .borrow_mut()
                    .push(RejectListSource::Url(url.to_string()));
                self.url_list.clone()
            }
            fn get_evm_reject_list(&self, contract: &EvmContract) -> Result<EvmRejectList, Error> {
                self.read
                    .borrow_mut()
                    .push(RejectListSource::Evm(*contract));
                Ok(EvmRejectList {
                    entries: self.evm_list.0.clone(),
                    finalized: self.evm_list.1,
                })
            }
        }
        let lists = |url_list: Result<String, Error>, finalized: usize| Lists {
            url_list,
            evm_list: (vec![], finalized),
            read: RefCell::new(vec![]),
        };
        // the fixtures are validated contracts, save them as plain ones
        let contract = |validated: &[u8]| {
            save(crate::no_wallet::inspection::valid_consignment::<false>(validated).unwrap())
        };
        let run = |bytes: &[u8], lists: Option<&dyn ResolveRejectList>| {
            validate_consignment_with_resolver(
                bytes,
                &DumbResolver,
                None,
                lists,
                None,
                &regtest(None),
            )
        };

        let ifa = &contract(include_bytes!(
            "../../tests/fixtures/inspection/issuance_ifa.rgbc"
        ));
        assert_eq!(run(ifa, None), Err(Error::NoRejectListResolver));
        let url = lists(Ok(s!("")), 0);
        assert!(run(ifa, Some(&url)).is_ok());
        let read = url.read.borrow().clone();
        let source = s!("http://example.com/reject-list");
        assert_eq!(read, vec![RejectListSource::Url(source.clone())]);
        assert_eq!(
            RgbRejectListInfo::from(read[0].clone()),
            RgbRejectListInfo::Url(source)
        );
        let down = Error::Network {
            details: s!("down"),
        };
        assert_eq!(run(ifa, Some(&lists(Err(down.clone()), 0))), Err(down));

        let bfa = &contract(include_bytes!(
            "../../tests/fixtures/inspection/issuance_bfa.rgbc"
        ));
        let evm = lists(Ok(s!("")), 0);
        assert!(run(bfa, Some(&evm)).is_ok());
        let read = evm.read.borrow().clone();
        assert!(matches!(
            read.as_slice(),
            [source] if matches!(
                RgbRejectListInfo::from(source.clone()),
                RgbRejectListInfo::Evm(RgbEvmContractInfo { chain_id: 31337, .. })
            )
        ));
        assert_eq!(
            run(bfa, Some(&lists(Ok(s!("")), 1))),
            Err(Error::InvalidRejectList {
                details: s!("1 finalized entries reported out of 0")
            })
        );
    }

    #[test]
    fn validate_uda_cfa() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/inspection/");
        let read = |name: &str| std::fs::read(format!("{dir}{name}")).unwrap();
        for (name, schema) in [("uda", AssetSchema::Uda), ("cfa", AssetSchema::Cfa)] {
            let bytes = read(&format!("transfer_{name}.rgbc"));
            let expected: serde_json::Value =
                serde_json::from_slice(&read(&format!("transfer_{name}.all.json"))).unwrap();
            let txid = expected["witnesses"][0]["txid"]
                .as_str()
                .unwrap()
                .to_string();
            let transfer = RgbTransfer::load(&bytes[..]).unwrap();
            let valid = validate_consignment_with_resolver(
                &bytes,
                &chain(&transfer, &[], true),
                None,
                None,
                None,
                &regtest(Some(txid.clone())),
            )
            .unwrap();
            assert_eq!(valid.asset_schema, schema);
            assert!(valid.is_transfer);
            assert_eq!(valid.witnesses.len(), 1);
            assert_eq!(valid.witnesses[0].txid, txid);

            let bytes = read(&format!("issuance_{name}.rgbc"));
            let valid = validate_consignment_with_resolver(
                &bytes,
                &DumbResolver,
                None,
                None,
                None,
                &regtest(None),
            )
            .unwrap();
            assert_eq!(valid.asset_schema, schema);
            assert!(!valid.is_transfer);
        }
        // the validated contract that rgb-lib saves at UDA issuance
        assert_eq!(
            validate_consignment_with_resolver(
                &read("uda_issue.vco"),
                &DumbResolver,
                None,
                None,
                None,
                &regtest(None),
            ),
            Err(Error::InvalidConsignment)
        );
    }
}
