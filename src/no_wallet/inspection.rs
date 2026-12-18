//! Inspection.
//!
//! This module defines the consignment and fascia inspections, which don't require a wallet,
//! and the objects they return.

use super::*;

/// An operation output, which RGB identifies as `<operation ID>/<assignment type>/<index>`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "camel_case", serde(rename_all = "camelCase"))]
pub struct Opout {
    /// ID of the operation the output belongs to
    pub opid: String,
    /// Type of the assignment the output belongs to
    pub assignment_type: TypeOfAssignment,
    /// Index of the output among the ones of its assignment type
    pub index: u16,
}

impl TryFrom<RgbOpout> for Opout {
    /// The assignment type of the operation output, when it's not one of the supported schemas'
    type Error = AssignmentType;

    fn try_from(opout: RgbOpout) -> Result<Self, Self::Error> {
        Ok(Self {
            opid: opout.op.to_string(),
            assignment_type: TypeOfAssignment::from_assignment_type(opout.ty).ok_or(opout.ty)?,
            index: opout.no,
        })
    }
}

/// Information about an RGB input being spent.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "camel_case", serde(rename_all = "camelCase"))]
pub struct RgbInputInfo {
    /// The operation output the input spends, which the bundle of the spending transition commits
    /// to in its input map
    pub opout: Opout,
    /// The index of the transaction input spending the allocation (`None` when the allocation
    /// can't be resolved, as inspecting a fascia without a wallet)
    pub vin: Option<u32>,
    /// The assignment in input, the state it carries included (`None` when the spent allocation
    /// isn't resolved, as inspecting a fascia without a wallet: the opout gives the type of the
    /// assignment, not the state the input spends)
    pub assignment: Option<Assignment>,
}

/// Information about an RGB output destination.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "camel_case", serde(rename_all = "camelCase"))]
pub struct RgbOutputInfo {
    /// The output TXID (if the seal is revealed)
    pub txid: Option<String>,
    /// The output vout (if the seal is revealed)
    pub vout: Option<u32>,
    /// The blinding of the output seal (if the seal is revealed), telling apart allocations on the
    /// same vout
    pub blinding: Option<u64>,
    /// The assignment in output
    pub assignment: Assignment,
    /// Whether this output is allocated to a concealed seal
    pub is_concealed: bool,
    /// The recipient ID of the blinded receive the output is allocated to (if the seal is
    /// concealed)
    pub recipient_id: Option<String>,
    /// Whether this output belongs to the wallet (`None` when inspecting without a wallet).
    /// An output on a spent outpoint is not the wallet's, also if the inspected PSBT spends it.
    /// The wallet learns of spends from its own broadcasts and from outputs that a sync first
    /// records. A spend made elsewhere of a known outpoint still reports it as the wallet's.
    pub is_ours: Option<bool>,
    /// Whether this output belongs to a terminal operation of the consignment, a transition
    /// nothing in the consignment builds on, so to what the consignment proves rather than to its
    /// history (`None` when not inspecting a consignment). The genesis is never one, so its
    /// outputs are not reported as terminal even if nothing in the consignment spends them.
    ///
    /// Which operations are terminal is up to who builds the consignment: an operation isn't
    /// terminal anymore once a bundle of the consignment spends any of its outputs, even when the
    /// spending transition is concealed. The wallet-less validation only checks the terminal
    /// operations and their history against the asset's reject list, so an unspent output that
    /// isn't reported as terminal hasn't been checked against it itself, and its history may not
    /// have been either. This limit is tracked in
    /// <https://github.com/RGB-Tools/rgb-lib/issues/162>
    pub is_terminal: Option<bool>,
}

/// A global state entry committed in an RGB transition.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub enum TransitionGlobal {
    /// Amount of newly issued supply, committed in inflate transitions
    IssuedSupply(u64),
    /// Amount of burned asset, committed in burn transitions
    BurnedAsset(u64),
    /// Amount of burned inflation rights, committed in burn transitions
    BurnedInflation(u64),
    /// Hex-encoded 32-byte burn reason, committed in burn transitions
    BurnReason(String),
    /// ID of the contract the asset is linked to, committed in link transitions
    LinkedToContract(String),
}

/// A metadata entry committed in an RGB transition, read by its validation but not part of the
/// contract state.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub enum TransitionMetadata {
    /// Amount of inflation rights allowed in output, committed in IFA inflate transitions
    AllowedInflation(u64),
    /// External chain block before which the lock backing the mint has to be included, committed
    /// in BFA mint transitions
    BeforeBlock(u64),
}

/// Information about an RGB transition.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "camel_case", serde(rename_all = "camelCase"))]
pub struct RgbTransitionInfo {
    /// The transition type
    pub r#type: TypeOfTransition,
    /// ID of the operation
    pub opid: String,
    /// Details of the transition inputs
    pub inputs: Vec<RgbInputInfo>,
    /// Details of the transition outputs
    pub outputs: Vec<RgbOutputInfo>,
    /// Global state entries committed in the transition
    pub globals: Vec<TransitionGlobal>,
    /// Metadata entries committed in the transition
    pub metadata: Vec<TransitionMetadata>,
}

/// Information about an RGB operation.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "camel_case", serde(rename_all = "camelCase"))]
pub struct RgbOperationInfo {
    /// ID of the asset being operated on
    pub asset_id: String,
    /// Number of asset transitions committed by the witness transaction, which can be more than
    /// the inspected ones when inspecting a consignment
    pub committed_transition_count: u32,
    /// Number of asset inputs spent by the transitions committed by the witness transaction
    pub committed_input_count: u32,
    /// Details of the inspected asset transitions committed by the witness transaction
    pub transitions: Vec<RgbTransitionInfo>,
    /// The schema the inspection checked the transitions against, `None` if it didn't check them
    /// against any: the inspection of a fascia without a wallet only checks the assets it's given
    /// the schema of, and the one of a consignment checks none, as that's what validating the
    /// consignment does (so it's `None` also in the inspection of a validated consignment)
    pub checked_schema: Option<AssetSchema>,
}

impl RgbOperationInfo {
    /// Return whether the witness transaction commits asset transitions that are not part of the
    /// inspected ones, meaning the operation contains concealed transitions. Only an operation of
    /// a consignment can, as a fascia with concealed transitions is refused.
    pub fn has_concealed_transitions(&self) -> bool {
        self.committed_transition_count as usize != self.transitions.len()
    }
}

/// Result of inspecting the RGB operations committed by a witness transaction.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "camel_case", serde(rename_all = "camelCase"))]
pub struct RgbInspection {
    /// ID of the witness transaction
    pub txid: String,
    /// The close method used for the operation
    pub close_method: CloseMethod,
    /// The RGB commitment in hex encoded format
    pub commitment_hex: String,
    /// Details of each operation
    pub operations: Vec<RgbOperationInfo>,
}

impl RgbInspection {
    /// Return whether any of the inspected operations contains concealed transitions.
    pub fn has_concealed_transitions(&self) -> bool {
        self.operations
            .iter()
            .any(RgbOperationInfo::has_concealed_transitions)
    }

    /// Return whether any of the inspected operations wasn't checked against the schema of its
    /// asset (see [`RgbOperationInfo::checked_schema`]).
    ///
    /// This is meant for the inspection of a fascia. The inspection of a consignment checks none
    /// of its operations, so this is always `true` for its witnesses, also for the ones of a
    /// validated consignment, whose transitions the validation checked: it tells nothing about a
    /// consignment and must not be used to refuse one.
    pub fn has_unchecked_operations(&self) -> bool {
        self.operations
            .iter()
            .any(|operation| operation.checked_schema.is_none())
    }
}

/// Information about a media file attached to an RGB asset.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "camel_case", serde(rename_all = "camelCase"))]
pub struct RgbMediaInfo {
    /// Hex-encoded digest of the media file
    pub digest: String,
    /// MIME type of the media file
    pub mime: String,
}

impl From<&Attachment> for RgbMediaInfo {
    fn from(attachment: &Attachment) -> Self {
        Self {
            digest: hex::encode(attachment.digest),
            mime: attachment.ty.to_string(),
        }
    }
}

/// A smart contract deployed on an EVM-compatible chain, as referenced by RGB contract state.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "camel_case", serde(rename_all = "camelCase"))]
pub struct RgbEvmContractInfo {
    /// EIP-155 chain ID of the chain the contract is deployed on
    pub chain_id: u64,
    /// Address of the contract, hex-encoded with the `0x` prefix
    pub address: String,
}

impl From<&EvmContract> for RgbEvmContractInfo {
    fn from(contract: &EvmContract) -> Self {
        Self {
            chain_id: contract.chain_id,
            address: contract.address.to_string(),
        }
    }
}

/// Where the bridge contract backing an asset is deployed, committed in its genesis.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub enum RgbBridgeLocationInfo {
    /// A bridge contract deployed on an EVM-compatible chain, whose chain ID a claim resolver has
    /// to check against the chain it's connected to
    Evm(RgbEvmContractInfo),
}

impl From<BridgeLocation> for RgbBridgeLocationInfo {
    fn from(location: BridgeLocation) -> Self {
        match location {
            BridgeLocation::Evm(contract) => Self::Evm((&contract).into()),
        }
    }
}

/// Where the reject list of an asset is published, committed in its genesis.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub enum RgbRejectListInfo {
    /// A list of rejected opouts served at a URL
    Url(String),
    /// A list of rejected opouts kept by an `IRgbRejectList` contract deployed on an
    /// EVM-compatible chain
    Evm(RgbEvmContractInfo),
}

impl From<RejectListSource> for RgbRejectListInfo {
    fn from(source: RejectListSource) -> Self {
        match source {
            RejectListSource::Url(url) => Self::Url(url),
            RejectListSource::Evm(contract) => Self::Evm((&contract).into()),
        }
    }
}

impl From<RejectListLocation> for RgbRejectListInfo {
    fn from(location: RejectListLocation) -> Self {
        match location {
            RejectListLocation::Url(url) => Self::Url(url.to_string()),
            RejectListLocation::Evm(contract) => Self::Evm((&contract).into()),
        }
    }
}

/// Information about the genesis of an RGB asset.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "camel_case", serde(rename_all = "camelCase"))]
pub struct RgbGenesisInfo {
    /// Chain and network the asset is issued on, as in RGB invoices (e.g. `bc` for Bitcoin mainnet,
    /// `bcrt` for Bitcoin regtest)
    pub chain_net: String,
    /// Issuance timestamp
    pub timestamp: i64,
    /// Issuer identity
    pub issuer: String,
    /// Asset name
    pub name: String,
    /// Asset ticker
    pub ticker: Option<String>,
    /// Asset details
    pub details: Option<String>,
    /// Asset precision
    pub precision: u8,
    /// Supply issued by the genesis itself, committed by the schemas that allow an initial
    /// issuance (`None` for the BFA schema, whose supply all comes from mints). Later issuances
    /// commit their own amount, so this is the initial supply, not the current one (see
    /// [`TransitionGlobal::IssuedSupply`])
    pub issued_supply: Option<u64>,
    /// Maximum supply the asset can be inflated to, committed by the IFA schema (`None` for the
    /// other schemas: a BFA asset has no such cap, its supply being bounded by the tokens locked
    /// on the bridge contract)
    pub max_supply: Option<u64>,
    /// ID of the contract the asset is linked from, if any (only committed by the BFA and IFA
    /// schemas; see [`TransitionGlobal::LinkedToContract`] for the other end of the link)
    pub linked_from_contract: Option<String>,
    /// Where the bridge contract backing the asset is deployed, which the BFA schema requires
    /// (`None` for the other schemas)
    pub bridge_location: Option<RgbBridgeLocationInfo>,
    /// Where the reject list of the asset is published, if it declares one (only committed by the
    /// BFA and IFA schemas, the latter supporting a URL only)
    pub reject_list: Option<RgbRejectListInfo>,
    /// Media files of the asset: the contract terms media
    pub media: Vec<RgbMediaInfo>,
    /// Details of the issuance outputs
    pub outputs: Vec<RgbOutputInfo>,
}

/// Result of inspecting an RGB consignment.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "camel_case", serde(rename_all = "camelCase"))]
pub struct ConsignmentInspection {
    /// ID of the consignment
    pub consignment_id: String,
    /// Version of the consignment
    pub version: u8,
    /// Whether this is a transfer consignment (`false` for a contract consignment)
    pub is_transfer: bool,
    /// ID of the asset
    pub asset_id: String,
    /// Schema of the asset
    pub asset_schema: AssetSchema,
    /// Details of the asset genesis
    pub genesis: RgbGenesisInfo,
    /// Details of the inspected witness transactions (the ones of the terminal operations or all of
    /// them), in consignment order (none for a contract consignment)
    pub witnesses: Vec<RgbInspection>,
}

/// The bundles of a consignment to inspect.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub enum BundleFilter {
    /// All the consignment bundles
    All,
    /// The bundles holding a terminal operation of the consignment, a transition nothing in the
    /// consignment builds on (e.g. the last transfer or a burn).
    ///
    /// Which operations are terminal is up to who builds the consignment (see
    /// [`RgbOutputInfo::is_terminal`]), so a bundle that isn't selected may still hold unspent
    /// allocations, including the ones paying a recipient
    Terminals,
    /// The bundle committed by the witness transaction with the given TXID
    Witness(String),
}

/// The bundles of a consignment that a [`BundleFilter`] selects.
#[derive(Debug, Clone, Copy)]
pub(crate) enum BundleSelection {
    /// All the consignment bundles
    All,
    /// The bundles that hold a terminal operation of the consignment
    Terminals,
    /// The bundle that the witness transaction with the given ID commits
    Witness(Txid),
}

impl TryFrom<&BundleFilter> for BundleSelection {
    type Error = Error;

    fn try_from(bundle_filter: &BundleFilter) -> Result<Self, Self::Error> {
        Ok(match bundle_filter {
            BundleFilter::All => Self::All,
            BundleFilter::Terminals => Self::Terminals,
            BundleFilter::Witness(txid) => {
                Self::Witness(Txid::from_str(txid).map_err(|_| Error::InvalidTxid)?)
            }
        })
    }
}

impl BundleSelection {
    /// Return whether the selection has the bundle of the given witness, which holds a
    /// terminal operation or not.
    fn selects(&self, witness_id: Txid, has_terminals: bool) -> bool {
        match self {
            Self::All => true,
            Self::Terminals => has_terminals,
            Self::Witness(selected_id) => *selected_id == witness_id,
        }
    }

    /// Refuse a selection of one witness that the consignment does not have.
    pub(crate) fn check_witness<const TRANSFER: bool>(
        &self,
        consignment: &Consignment<TRANSFER>,
    ) -> Result<(), Error> {
        if let Self::Witness(witness_id) = self
            && !consignment
                .bundled_witnesses()
                .any(|bw| bw.witness_id() == *witness_id)
        {
            return Err(Error::RgbInspection {
                details: format!("witness {witness_id} not found in the consignment"),
            });
        }
        Ok(())
    }
}

/// Inspect an RGB consignment (transfer or contract) given as bytes.
///
/// Shows the asset and the transitions committed by the witness transactions of the bundles the
/// filter selects. Inputs come from the consignment history.
///
/// The witness transactions must commit to the inspected transitions. This does not validate the
/// consignment, and it does not mean the witness transactions are broadcast.
/// Validation can also return this inspection for the consignment it validates, see [`ValidationOptions::inspect`].
pub fn inspect_consignment(
    consignment_bytes: &[u8],
    bundle_filter: BundleFilter,
) -> Result<ConsignmentInspection, Error> {
    let selection = BundleSelection::try_from(&bundle_filter)?;

    match UniversalFile::load(consignment_bytes) {
        Ok(UniversalFile::Transfer(consignment)) => consignment_inspection(&consignment, selection),
        Ok(UniversalFile::Contract(consignment)) => consignment_inspection(&consignment, selection),
        Ok(UniversalFile::SchemaDefinition(_)) => Err(Error::InvalidConsignment),
        // validated consignments have their own file type, but they're checked as any other: the
        // file doesn't prove it has been validated
        Err(LoadError::InvalidMagic) => {
            if let Some(consignment) = valid_consignment::<true>(consignment_bytes) {
                consignment_inspection(&consignment, selection)
            } else if let Some(consignment) = valid_consignment::<false>(consignment_bytes) {
                consignment_inspection(&consignment, selection)
            } else {
                Err(Error::InvalidConsignment)
            }
        }
        Err(_) => Err(Error::InvalidConsignment),
    }
}

/// Read a validated consignment file (`ValidConsignment::load_file` of rgb-ops) from bytes.
pub(crate) fn valid_consignment<const TRANSFER: bool>(
    mut data: &[u8],
) -> Option<Consignment<TRANSFER>> {
    let mut magic = [0u8; 7];
    data.read_exact(&mut magic).ok()?;
    let expected: &[u8; 3] = if TRANSFER { b"VTF" } else { b"VCO" };
    if &magic[..4] != b"RGB\0" || &magic[4..] != expected {
        return None;
    }
    let consignment =
        Consignment::<TRANSFER>::strict_decode(&mut StrictReader::with(StreamReader::new::<
            FILE_MAX_LEN,
        >(&mut data)))
        .ok()?;
    serde_json::from_slice::<ValidationStatus>(data).ok()?;
    Some(consignment)
}

/// Build the inspection of a consignment for the bundles of the given selection. Refuse a
/// selection of a witness that the consignment does not have, and check that the witness
/// transactions commit to the inspected transitions.
pub(crate) fn consignment_inspection<const TRANSFER: bool>(
    consignment: &Consignment<TRANSFER>,
    selection: BundleSelection,
) -> Result<ConsignmentInspection, Error> {
    selection.check_witness(consignment)?;
    let contract_id = consignment.contract_id();
    let asset_schema = AssetSchema::from_schema_id(consignment.schema_id())?;
    let genesis = genesis_info(contract_id, asset_schema, &consignment.genesis)?;

    // index the operations whose assignments transitions can spend
    // an operation with a wrong ID, or in two bundles, is refused
    let genesis_id = consignment.genesis.id();
    let mut transitions: HashMap<OpId, (&Transition, Txid)> = HashMap::new();
    for witness_bundle in consignment.bundles.iter() {
        let witness_id = witness_bundle.witness_id();
        for KnownTransition { opid, transition } in witness_bundle.bundle.known_transitions.iter() {
            if transition.id() != *opid {
                continue;
            }
            if let Some((_, other_witness_id)) = transitions.insert(*opid, (transition, witness_id))
                && other_witness_id != witness_id
            {
                return Err(Error::RgbInspection {
                    details: format!(
                        "transition {opid} in the bundles of witnesses {other_witness_id} and \
                         {witness_id}"
                    ),
                });
            }
        }
    }
    // get the spent outpoint and assignment of a transition input
    let resolve_input = |opout: RgbOpout| -> Option<(OutPoint, Assignment)> {
        if opout.op == genesis_id {
            let typed_assigns = consignment.genesis.assignments.get(&opout.ty)?;
            let seal = typed_assigns.revealed_seal_at(opout.no).ok()??;
            let assignment = Assignment::from_typed_assigns(opout.ty, typed_assigns, opout.no)?;
            Some((seal.to_outpoint(), assignment))
        } else {
            let (transition, witness_id) = transitions.get(&opout.op)?;
            let typed_assigns = transition.assignments.get(&opout.ty)?;
            let seal = typed_assigns.revealed_seal_at(opout.no).ok()??;
            let assignment = Assignment::from_typed_assigns(opout.ty, typed_assigns, opout.no)?;
            Some((seal.resolve(*witness_id).to_outpoint(), assignment))
        }
    };

    // inspect the selected bundles
    let terminal_ops = consignment.terminal_ops();
    let mut witnesses = vec![];
    for witness_bundle in consignment.bundles.iter() {
        let bundle_id = witness_bundle.bundle.bundle_id();
        let txid = witness_bundle.witness_id();
        let has_terminals = witness_bundle
            .bundle
            .known_transitions
            .iter()
            .any(|kt| terminal_ops.contains(&kt.opid));
        if !selection.selects(txid, has_terminals) {
            continue;
        }
        let tx = &witness_bundle.tx;

        // get the commitment, verifying the witness transaction commits to it if requested
        let anchor = &witness_bundle.anchor;
        let commitment =
            anchor
                .convolve(contract_id, bundle_id)
                .map_err(|e| Error::RgbInspection {
                    details: format!("bundle {bundle_id} not committed by witness {txid}: {e}"),
                })?;
        verify_witness_commitment(&anchor.dbc_proof, &commitment, tx)?;

        let operation = bundle_info(
            contract_id,
            Some(asset_schema),
            consignment.genesis.chain_net,
            &witness_bundle.bundle,
            tx,
            false,
            true,
            resolve_input,
            |_| None,
            |opid| Some(terminal_ops.contains(opid)),
        )?;

        witnesses.push(RgbInspection {
            txid: txid.to_string(),
            close_method: anchor.dbc_proof.method(),
            commitment_hex: hex::encode(commitment.to_byte_array()),
            operations: vec![operation],
        });
    }

    Ok(ConsignmentInspection {
        consignment_id: consignment.consignment_id().to_string(),
        version: consignment.version as u8,
        is_transfer: consignment.transfer,
        asset_id: contract_id.to_string(),
        asset_schema,
        genesis,
        witnesses,
    })
}

/// Inspect a PSBT and the fascia of its RGB operation, given as bytes, without a wallet.
///
/// The entropy defaults to the one the fascia carries. This does not validate the operations.
/// A fascia longer than `max_fascia_size` bytes gives [`Error::FileTooLarge`], and a fascia with
/// more than `max_bundles` bundles gives [`Error::RgbInspection`].
///
/// A fascia has to disclose every transition its bundles commit to: an input that a bundle binds
/// to a transition the fascia doesn't list, or to a listed one that doesn't spend it, gives
/// [`Error::RgbInspection`].
///
/// The fascia doesn't carry the schemas of its assets, so its transitions are only checked
/// against the ones given in `asset_schemas`, by asset ID in any form (e.g. with or without the
/// `rgb:` prefix). An ID that isn't an asset ID gives [`Error::InvalidContractId`], and an asset
/// given two different schemas gives [`Error::RgbInspection`]. Only the structure of the
/// transitions is checked, never their validation scripts, which need the spent allocations. The
/// transitions of an asset left out of the map are not checked, which each operation reports
/// (`checked_schema`, see [`RgbInspection::has_unchecked_operations`]). Nothing binds an asset to
/// the schema it is given, so it has to come from what the signer knows about the asset.
pub fn inspect_fascia(
    psbt: String,
    fascia: &[u8],
    entropy: Option<u64>,
    max_fascia_size: u64,
    max_bundles: u32,
    bitcoin_network: BitcoinNetwork,
    asset_schemas: Option<HashMap<String, AssetSchema>>,
) -> Result<RgbInspection, Error> {
    let psbt = Psbt::from_str(&psbt)?;
    let asset_schemas = parse_asset_schemas(asset_schemas.unwrap_or_default())?;
    let fascia = parse_fascia(fascia, max_fascia_size)?;

    fascia_inspection(
        &psbt,
        &fascia,
        entropy,
        max_bundles,
        |contract_id, bundle, witness_tx| {
            // an asset left out of the map is not checked, which the operation reports
            let asset_schema = asset_schemas.get(&contract_id).copied();
            let mut operation = bundle_info(
                contract_id,
                asset_schema,
                bitcoin_network.into(),
                bundle,
                witness_tx,
                true,
                false,
                |_| None,
                |_| None,
                |_| None,
            )?;
            if let Some(asset_schema) = asset_schema {
                check_bundle_structure(
                    contract_id,
                    &asset_schema.schema_rules(),
                    bundle,
                    witness_tx.compute_txid(),
                )?;
                operation.checked_schema = Some(asset_schema);
            }
            Ok(operation)
        },
    )
}

/// Parse the asset IDs the schemas of the assets of a fascia are given by.
///
/// An asset ID has more than one form, so the schemas are looked up by parsed ID: comparing the
/// IDs as given would leave unchecked an asset whose ID is not in the form the fascia reports it
/// in. For the same reason an ID that cannot be parsed is refused, and so is an asset given two
/// different schemas. The IDs are parsed in order, so that the same map always gives the same
/// error.
fn parse_asset_schemas(
    asset_schemas: HashMap<String, AssetSchema>,
) -> Result<HashMap<ContractId, AssetSchema>, Error> {
    let mut parsed = HashMap::with_capacity(asset_schemas.len());
    for (asset_id, asset_schema) in BTreeMap::from_iter(asset_schemas) {
        let contract_id =
            ContractId::from_str(&asset_id).map_err(|_| Error::InvalidContractId {
                contract_id: asset_id.clone(),
            })?;
        if let Some(other_schema) = parsed.insert(contract_id, asset_schema)
            && other_schema != asset_schema
        {
            return Err(Error::RgbInspection {
                details: format!(
                    "asset {contract_id} is given both the {other_schema} and the {asset_schema} \
                     schemas"
                ),
            });
        }
    }
    Ok(parsed)
}

/// Read a strict encoded fascia.
pub(crate) fn parse_fascia(fascia: &[u8], max_fascia_size: u64) -> Result<Fascia, Error> {
    if fascia.len() as u64 > max_fascia_size {
        return Err(Error::FileTooLarge {
            max_size: max_fascia_size,
        });
    }
    let bytes = Confined::try_from(fascia.to_vec()).map_err(|_| Error::InvalidFascia)?;
    Fascia::from_strict_serialized::<FILE_MAX_LEN>(bytes).map_err(|_| Error::InvalidFascia)
}

/// Inspect each bundle of a fascia with the given function, after checking that the PSBT commits
/// to these bundles only.
pub(crate) fn fascia_inspection(
    psbt: &Psbt,
    fascia: &Fascia,
    entropy: Option<u64>,
    max_bundles: u32,
    mut bundle_operation: impl FnMut(
        ContractId,
        &TransitionBundle,
        &BdkTransaction,
    ) -> Result<RgbOperationInfo, Error>,
) -> Result<RgbInspection, Error> {
    // verify the fascia's witness ID matches the PSBT's transaction ID
    let fascia_witness_id = fascia.witness_id();
    let witness_id = psbt.unsigned_tx.compute_txid();
    if fascia_witness_id != witness_id {
        return Err(Error::RgbInspection {
            details: format!(
                "fascia witness ID {fascia_witness_id} does not match PSBT TXID {witness_id}"
            ),
        });
    }

    // refuse too many bundles before the bundle loop and the MPC rebuild
    let bundle_count = fascia.bundles().len();
    if bundle_count > max_bundles as usize {
        return Err(Error::RgbInspection {
            details: format!(
                "fascia bundle count {bundle_count} exceeds the maximum of {max_bundles}"
            ),
        });
    }

    // inspect the fascia bundles and collect the operations and the commitment messages
    let mut messages = BTreeMap::new();
    let mut operations = Vec::new();
    for (contract_id, bundle) in fascia.bundles() {
        operations.push(bundle_operation(*contract_id, bundle, &psbt.unsigned_tx)?);
        messages.insert(
            ProtocolId::from(*contract_id),
            Message::from(bundle.bundle_id()),
        );
    }

    // the merkle block carries the entropy unless it is concealed
    let entropy = match (entropy, fascia.seal_witness().mpc_merkle_block.entropy()) {
        (Some(given), Some(carried)) if given != carried => {
            return Err(Error::RgbInspection {
                details: format!(
                    "the MPC commitment of the fascia was built with entropy {carried}, not the \
                     given {given}"
                ),
            });
        }
        (Some(entropy), _) | (None, Some(entropy)) => entropy,
        (None, None) => {
            return Err(Error::RgbInspection {
                details: "the MPC commitment of the fascia doesn't carry the entropy it was built \
                          with, which then has to be given"
                    .to_string(),
            });
        }
    };

    // the PSBT must commit to these bundles only
    let mut source = MultiSource::with_static_entropy(entropy);
    source.messages = MediumOrdMap::from_checked(messages);
    // a valid fascia always fits in a tree
    let merkle_tree = MerkleTree::try_commit(&source).map_err(|e| Error::RgbInspection {
        details: format!("cannot rebuild the MPC commitment of the fascia bundles: {e}"),
    })?;
    let commitment = merkle_tree.commit_id();
    let dbc_proof = &fascia.seal_witness().dbc_proof;
    verify_witness_commitment(dbc_proof, &commitment, &psbt.unsigned_tx)?;

    Ok(RgbInspection {
        txid: witness_id.to_string(),
        close_method: dbc_proof.method(),
        commitment_hex: hex::encode(commitment.to_byte_array()),
        operations,
    })
}

/// Verify the witness transaction commits to the given MPC commitment with the given DBC proof.
fn verify_witness_commitment(
    dbc_proof: &DbcProof,
    commitment: &Commitment,
    witness_tx: &BdkTransaction,
) -> Result<(), Error> {
    dbc_proof
        .verify(commitment, witness_tx)
        .map_err(|e| Error::RgbInspection {
            details: format!(
                "witness {} doesn't commit to {commitment}: {e}",
                witness_tx.compute_txid()
            ),
        })
}

/// Build the inspection details of the genesis of an asset with the given schema.
fn genesis_info(
    contract_id: ContractId,
    asset_schema: AssetSchema,
    genesis: &Genesis,
) -> Result<RgbGenesisInfo, Error> {
    // decode the first value of a global state type
    fn global<T: StrictDeserialize>(
        contract_id: ContractId,
        genesis: &Genesis,
        global_type: GlobalStateType,
    ) -> Result<Option<T>, Error> {
        genesis
            .globals
            .get(&global_type)
            .and_then(|values| values.first())
            .map(|value| {
                T::from_strict_serialized(value.to_inner()).map_err(|e| Error::RgbInspection {
                    details: format!(
                        "genesis of contract {contract_id}: invalid {global_type} global: {e}"
                    ),
                })
            })
            .transpose()
    }
    let missing = |global_type: GlobalStateType| Error::RgbInspection {
        details: format!("genesis of contract {contract_id}: missing {global_type} global"),
    };

    let (name, ticker, details, precision) = match asset_schema {
        AssetSchema::Nia | AssetSchema::Uda => {
            let spec: AssetSpec =
                global(contract_id, genesis, GS_NOMINAL)?.ok_or(missing(GS_NOMINAL))?;
            let ticker = spec.ticker.to_string();
            (spec.name, Some(ticker), spec.details, spec.precision)
        }
        AssetSchema::Ifa | AssetSchema::Bfa | AssetSchema::Cfa => {
            // CFA has no ticker
            let ticker: Option<UnicodeTicker> = if matches!(asset_schema, AssetSchema::Cfa) {
                None
            } else {
                global(contract_id, genesis, GS_TICKER)?
            };
            let ticker = ticker.map(|t| t.to_string());
            let name: Name = global(contract_id, genesis, GS_NAME)?.ok_or(missing(GS_NAME))?;
            let details: Option<Details> = global(contract_id, genesis, GS_DETAILS)?;
            let precision: Precision =
                global(contract_id, genesis, GS_PRECISION)?.ok_or(missing(GS_PRECISION))?;
            (name, ticker, details, precision)
        }
    };

    // the supply, link, bridge and reject list globals of the schemas defining them. The issued
    // supply and the max supply are mandatory where they're defined, the others are optional
    let issued_supply: Option<Amount> = match asset_schema {
        AssetSchema::Nia | AssetSchema::Cfa | AssetSchema::Ifa => {
            Some(global(contract_id, genesis, GS_ISSUED_SUPPLY)?.ok_or(missing(GS_ISSUED_SUPPLY))?)
        }
        AssetSchema::Uda | AssetSchema::Bfa => None,
    };
    let max_supply: Option<Amount> = match asset_schema {
        AssetSchema::Ifa => {
            Some(global(contract_id, genesis, GS_MAX_SUPPLY)?.ok_or(missing(GS_MAX_SUPPLY))?)
        }
        AssetSchema::Nia | AssetSchema::Uda | AssetSchema::Cfa | AssetSchema::Bfa => None,
    };
    let linked_from_contract: Option<ContractId> = match asset_schema {
        AssetSchema::Ifa | AssetSchema::Bfa => {
            global(contract_id, genesis, GS_LINKED_FROM_CONTRACT)?
        }
        AssetSchema::Nia | AssetSchema::Uda | AssetSchema::Cfa => None,
    };
    let bridge_location = match asset_schema {
        AssetSchema::Bfa => Some(
            BridgedFungibleAsset::bridge_location(genesis)
                .map_err(|e| Error::RgbInspection {
                    details: format!(
                        "genesis of contract {contract_id}: invalid {GS_BRIDGE_LOCATION} global: \
                         {e}"
                    ),
                })?
                .into(),
        ),
        AssetSchema::Nia | AssetSchema::Uda | AssetSchema::Cfa | AssetSchema::Ifa => None,
    };
    let invalid_reject_list = |e: DeserializeError| Error::RgbInspection {
        details: format!("genesis of contract {contract_id}: invalid reject list global: {e}"),
    };
    let reject_list_global = |global_type: GlobalStateType| {
        genesis
            .globals
            .get(&global_type)
            .and_then(|values| values.first())
            .map(|value| value.to_inner())
    };
    let reject_list = match asset_schema {
        AssetSchema::Bfa => reject_list_global(GS_REJECT_LIST)
            .map(RejectListLocation::from_strict_serialized)
            .transpose()
            .map_err(invalid_reject_list)?
            .map(RgbRejectListInfo::from),
        AssetSchema::Ifa => reject_list_global(GS_REJECT_LIST_URL)
            .map(RejectListUrl::from_strict_serialized)
            .transpose()
            .map_err(invalid_reject_list)?
            .map(|url| RgbRejectListInfo::Url(url.to_string())),
        AssetSchema::Nia | AssetSchema::Uda | AssetSchema::Cfa => None,
    };

    // the media of the asset, read from the same fields the wallet extracts its attachments from
    let terms: ContractTerms = global(contract_id, genesis, GS_TERMS)?.ok_or(missing(GS_TERMS))?;
    let mut media: Vec<RgbMediaInfo> = terms.media.iter().map(RgbMediaInfo::from).collect();
    if matches!(asset_schema, AssetSchema::Uda) {
        let token_data: TokenData =
            global(contract_id, genesis, GS_TOKENS)?.ok_or(missing(GS_TOKENS))?;
        media.extend(token_data.media.iter().map(RgbMediaInfo::from));
        media.extend(token_data.attachments.values().map(RgbMediaInfo::from));
    }

    Ok(RgbGenesisInfo {
        chain_net: genesis.chain_net.prefix().to_string(),
        timestamp: genesis.timestamp,
        issuer: genesis.issuer.to_string(),
        name: name.to_string(),
        ticker,
        details: details.map(|d| d.to_string()),
        precision: precision.into(),
        issued_supply: issued_supply.map(u64::from),
        max_supply: max_supply.map(u64::from),
        linked_from_contract: linked_from_contract.map(|id| id.to_string()),
        bridge_location,
        reject_list,
        media,
        outputs: outputs_info(
            &format!("genesis of contract {contract_id}"),
            Some(asset_schema),
            &genesis.assignments,
            genesis.chain_net,
            None,
            |_| None,
            Some(false),
        )?,
    })
}

/// Build the inspection details of the operation of a bundle.
///
/// The bundle ID commits only to the input map. Transitions with a different ID, of another
/// contract, or listed twice are rejected. Every input must resolve, by the given function or by
/// another transition of the bundle. Without `resolve_inputs`, an input that does not spend the
/// bundle reports only its opout.
///
/// With `all_disclosed`, the bundle has to list every transition it commits to, as the one of a
/// fascia does: an input map entry that is not an input of the listed transition it is bound to
/// is refused, as what spends it is not shown (a burn, for example, may spend an output its split
/// assigns to an outpoint the witness spends). The bundle of a consignment lists only the
/// transitions its recipient needs.
///
/// The transitions are not checked against the schema, which only tells how to read them. The
/// operation has no `checked_schema`: callers that check the transitions set it.
pub(crate) fn bundle_info(
    contract_id: ContractId,
    asset_schema: Option<AssetSchema>,
    chain_net: ChainNet,
    bundle: &TransitionBundle,
    witness_tx: &BdkTransaction,
    all_disclosed: bool,
    resolve_inputs: bool,
    mut resolve_input: impl FnMut(RgbOpout) -> Option<(OutPoint, Assignment)>,
    mut is_ours: impl FnMut(&BuilderSeal<GraphSeal>) -> Option<bool>,
    mut is_terminal: impl FnMut(&OpId) -> Option<bool>,
) -> Result<RgbOperationInfo, Error> {
    // looked up for each input, as one may be assigned by another transition of the bundle
    let mut bundle_transitions: HashMap<OpId, &Transition> = HashMap::new();
    for KnownTransition { opid, transition } in bundle.known_transitions.iter() {
        // the transitions are a list, so the same one can be listed twice: as the input map binds
        // each input to a single transition, it would be reported (and its state counted) twice
        if bundle_transitions.insert(*opid, transition).is_some() {
            return Err(Error::RgbInspection {
                details: format!(
                    "bundle for contract {contract_id}: transition {opid} is listed twice"
                ),
            });
        }
    }
    // the listed transitions spend their own inputs only, so an entry none of them backs is spent
    // by a transition that is not listed, or by none
    if all_disclosed
        && let Some((opout, opid)) = bundle.input_map.iter().find(|(opout, opid)| {
            bundle_transitions
                .get(*opid)
                .is_none_or(|transition| !transition.inputs().contains(*opout))
        })
    {
        return Err(Error::RgbInspection {
            details: format!(
                "bundle for contract {contract_id}: input {opout}, committed to transition \
                 {opid}, is not spent by a disclosed transition"
            ),
        });
    }
    let mut transitions = vec![];
    for KnownTransition { opid, transition } in bundle.known_transitions.iter() {
        // nothing commits to the contract a bundle is filed under, so a transition of another
        // contract would be reported as one of this contract, while validating the operation,
        // which checks the contract of each transition, would reject it
        if transition.contract_id != contract_id {
            return Err(Error::RgbInspection {
                details: format!(
                    "bundle for contract {contract_id}: transition {opid} is of contract {}",
                    transition.contract_id
                ),
            });
        }
        let inputs = transition.inputs();
        let committed = transition.id() == *opid
            && !inputs.is_empty()
            && inputs
                .iter()
                .all(|opout| bundle.input_map.get(opout) == Some(opid));
        if !committed {
            return Err(Error::RgbInspection {
                details: format!(
                    "bundle for contract {contract_id}: transition {opid} is not committed"
                ),
            });
        }
        let mut inputs_info = vec![];
        for opout in inputs {
            // an input spending a transition of the bundle resolves within the bundle
            let in_bundle = bundle_transitions.contains_key(&opout.op);
            let resolved =
                bundle_output(&bundle_transitions, opout).or_else(|| resolve_input(opout));
            let (vin, assignment) = match resolved {
                Some((outpoint, assignment)) => {
                    let vin = witness_tx
                        .input
                        .iter()
                        .position(|i| i.previous_output == outpoint)
                        .ok_or_else(|| Error::RgbInspection {
                            details: format!(
                                "bundle for contract {contract_id}: input {opout} not spent by \
                                 witness {}",
                                witness_tx.compute_txid()
                            ),
                        })?;
                    (Some(vin as u32), Some(assignment))
                }
                None if in_bundle => {
                    return Err(Error::RgbInspection {
                        details: format!(
                            "bundle for contract {contract_id}: input {opout} isn't assigned by \
                             the bundle to an outpoint the witness spends"
                        ),
                    });
                }
                None if resolve_inputs => {
                    return Err(Error::RgbInspection {
                        details: format!(
                            "bundle for contract {contract_id}: unknown input {opout}"
                        ),
                    });
                }
                None => (None, None),
            };
            inputs_info.push(RgbInputInfo {
                opout: opout.try_into().map_err(|ty| Error::RgbInspection {
                    details: format!(
                        "bundle for contract {contract_id}: unknown assignment type: {ty}"
                    ),
                })?,
                vin,
                assignment,
            });
        }
        transitions.push(transition_info(
            contract_id,
            asset_schema,
            transition,
            chain_net,
            witness_tx.compute_txid(),
            inputs_info,
            &mut is_ours,
            is_terminal(opid),
        )?);
    }
    Ok(RgbOperationInfo {
        asset_id: contract_id.to_string(),
        committed_transition_count: bundle.input_map_opids().len() as u32,
        committed_input_count: bundle.input_map.len() as u32,
        transitions,
        checked_schema: None,
    })
}

/// The outpoint and assignment of `opout`, if it's assigned by one of the transitions of a bundle
/// (given by OpId, e.g. the split a burn spends) to an outpoint the witness transaction spends.
fn bundle_output(
    bundle_transitions: &HashMap<OpId, &Transition>,
    opout: RgbOpout,
) -> Option<(OutPoint, Assignment)> {
    let transition = bundle_transitions.get(&opout.op)?;
    let assigns = transition.assignments.get(&opout.ty)?;
    let seal = assigns.revealed_seal_at(opout.no).ok().flatten()?;
    let TxPtr::Txid(txid) = seal.txid else {
        return None;
    };
    let assignment = Assignment::from_typed_assigns(opout.ty, assigns, opout.no)?;
    Some((OutPoint::new(txid, seal.vout.into_u32()), assignment))
}

/// Check the structure of the transitions of a bundle against the given schema rules, which have
/// to be the ones of the schema of their asset: their transition type and the types, the number of
/// occurrences and the encoding of their metadata, global state, inputs and assignments.
///
/// Nothing but the transitions is needed, so this also works without a wallet. The rules the
/// schema enforces through its validation scripts are not checked here: the returned proofs, in
/// the order of the bundle, allow [`check_bundle_scripts`] to run them.
pub(crate) fn check_bundle_structure<'a>(
    contract_id: ContractId,
    schema_rules: &'a SchemaRules,
    bundle: &'a TransitionBundle,
    witness_txid: Txid,
) -> Result<Vec<StructurallyValid<'a>>, Error> {
    let bundle_id = bundle.bundle_id();
    bundle
        .known_transitions
        .iter()
        .map(|KnownTransition { opid, transition }| {
            schema_rules
                .validate_structure(OrdOpRef::Transition(transition, witness_txid, bundle_id))
                .map_err(|e| schema_rules_error(contract_id, *opid, schema_rules, e))
        })
        .collect()
}

/// Run the validation scripts of the given schema rules, which have to be the ones of the schema
/// of their asset, on the transitions of a bundle, given the function resolving an input to the
/// state it spends (an input spending another transition of the bundle is resolved by the bundle
/// itself).
///
/// The scripts run on the proofs [`check_bundle_structure`] returned for the same bundle and
/// rules. The scripts of the supported schemas read only the transition and the state it spends,
/// never the state of the contract, so they run against an empty one. The claims they push (the
/// lock of a BFA mint) are not confirmed, as that takes the chain the bridge of the asset lives
/// on.
pub(crate) fn check_bundle_scripts(
    contract_id: ContractId,
    schema_rules: &SchemaRules,
    bundle: &TransitionBundle,
    structures: &[StructurallyValid<'_>],
    mut spent_state: impl FnMut(RgbOpout) -> Option<RevealedState>,
) -> Result<(), Error> {
    let bundle_transitions: HashMap<OpId, &Transition> = bundle
        .known_transitions
        .iter()
        .map(|KnownTransition { opid, transition }| (*opid, transition))
        .collect();
    let contract_state = Rc::new(RefCell::new(FilteredContractState::init((
        schema_rules.schema(),
        contract_id,
    ))));
    for (KnownTransition { opid, transition }, structure) in
        bundle.known_transitions.iter().zip(structures)
    {
        // the state the transition spends, by assignment type and in the order of its inputs,
        // which is how the validation gives it to scripts
        let mut prev_state = BTreeMap::<AssignmentType, Vec<RevealedState>>::new();
        for opout in transition.inputs() {
            let state = bundle_transitions
                .get(&opout.op)
                .and_then(|transition| transition.assignments.get(&opout.ty))
                .and_then(|assigns| state_at(assigns, opout.no))
                .or_else(|| spent_state(opout))
                .ok_or_else(|| Error::RgbInspection {
                    details: format!("bundle for contract {contract_id}: unknown input {opout}"),
                })?;
            prev_state.entry(opout.ty).or_default().push(state);
        }
        structure
            .validate_script(contract_state.clone(), &prev_state)
            .map_err(|e| schema_rules_error(contract_id, *opid, schema_rules, e))?;
    }
    Ok(())
}

/// The state of the assignment at the given index of the given typed assignments.
fn state_at(typed_assigns: &TypedAssigns<GraphSeal>, no: u16) -> Option<RevealedState> {
    let no = no as usize;
    match typed_assigns {
        TypedAssigns::Declarative(assigns) => assigns.get(no).map(|a| a.state.state_data()),
        TypedAssigns::Fungible(assigns) => assigns.get(no).map(|a| a.state.state_data()),
        TypedAssigns::Structured(assigns) => assigns.get(no).map(|a| a.state.state_data()),
    }
}

/// The error of a transition of a bundle that does not follow the given schema rules.
fn schema_rules_error(
    contract_id: ContractId,
    opid: OpId,
    schema_rules: &SchemaRules,
    error: ValidationError,
) -> Error {
    let failure = match error {
        ValidationError::InvalidConsignment(failure) => failure.to_string(),
        error => error.to_string(),
    };
    Error::RgbInspection {
        details: format!(
            "bundle for contract {contract_id}: transition {opid} doesn't follow the {} schema: \
             {failure}",
            schema_rules.schema().name
        ),
    }
}

/// Build the inspection details of a transition.
fn transition_info(
    contract_id: ContractId,
    asset_schema: Option<AssetSchema>,
    transition: &Transition,
    chain_net: ChainNet,
    witness_txid: Txid,
    inputs: Vec<RgbInputInfo>,
    mut is_ours: impl FnMut(&BuilderSeal<GraphSeal>) -> Option<bool>,
    is_terminal: Option<bool>,
) -> Result<RgbTransitionInfo, Error> {
    let r#type = TypeOfTransition::try_from(transition.transition_type).map_err(|_| {
        Error::RgbInspection {
            details: format!(
                "bundle for contract {contract_id}: unknown transition type: {}",
                transition.transition_type
            ),
        }
    })?;

    let outputs = outputs_info(
        &format!("bundle for contract {contract_id}"),
        asset_schema,
        &transition.assignments,
        chain_net,
        Some(witness_txid),
        &mut is_ours,
        is_terminal,
    )?;

    // collect transition globals
    let mut globals = vec![];
    for (global_type, values) in transition.globals.iter() {
        for value in values.iter() {
            let decode_amount = |name: &str| {
                Amount::from_strict_serialized(value.to_inner())
                    .map(u64::from)
                    .map_err(|e| Error::RgbInspection {
                        details: format!(
                            "bundle for contract {contract_id}: invalid {name} global: {e}"
                        ),
                    })
            };
            let global = match *global_type {
                GS_ISSUED_SUPPLY => {
                    TransitionGlobal::IssuedSupply(decode_amount(RGB_GLOBAL_ISSUED_SUPPLY)?)
                }
                GS_BURNED_ASSET => {
                    TransitionGlobal::BurnedAsset(decode_amount(RGB_GLOBAL_BURNED_ASSET)?)
                }
                GS_BURNED_INFLATION => {
                    TransitionGlobal::BurnedInflation(decode_amount(RGB_GLOBAL_BURNED_INFLATION)?)
                }
                GS_BURN_REASON => TransitionGlobal::BurnReason(
                    BurnReason::from_strict_serialized(value.to_inner())
                        .map_err(|e| Error::RgbInspection {
                            details: format!(
                                "bundle for contract {contract_id}: invalid {RGB_GLOBAL_BURN_REASON} global: {e}"
                            ),
                        })?
                        .to_string(),
                ),
                GS_LINKED_TO_CONTRACT => TransitionGlobal::LinkedToContract(
                    ContractId::from_strict_serialized(value.to_inner())
                        .map_err(|e| Error::RgbInspection {
                            details: format!(
                                "bundle for contract {contract_id}: invalid {RGB_GLOBAL_LINKED_TO_CONTRACT} global: {e}"
                            ),
                        })?
                        .to_string(),
                ),
                _ => {
                    return Err(Error::RgbInspection {
                        details: format!(
                            "bundle for contract {contract_id}: unknown global state type: {global_type}"
                        ),
                    });
                }
            };
            globals.push(global);
        }
    }

    // collect transition metadata
    let mut metadata = vec![];
    for (meta_type, value) in transition.metadata.iter() {
        let invalid = |name: &str, e: DeserializeError| Error::RgbInspection {
            details: format!("bundle for contract {contract_id}: invalid {name} metadata: {e}"),
        };
        let meta = match *meta_type {
            MS_ALLOWED_INFLATION => TransitionMetadata::AllowedInflation(
                Amount::from_strict_serialized(value.to_inner())
                    .map_err(|e| invalid(RGB_METADATA_ALLOWED_INFLATION, e))?
                    .into(),
            ),
            MS_BEFORE_BLOCK => TransitionMetadata::BeforeBlock(
                BlockNumber::from_strict_serialized(value.to_inner())
                    .map_err(|e| invalid(RGB_METADATA_BEFORE_BLOCK, e))?
                    .into_inner(),
            ),
            _ => {
                return Err(Error::RgbInspection {
                    details: format!(
                        "bundle for contract {contract_id}: unknown metadata type: {meta_type}"
                    ),
                });
            }
        };
        metadata.push(meta);
    }

    Ok(RgbTransitionInfo {
        r#type,
        opid: transition.id().to_string(),
        inputs,
        outputs,
        globals,
        metadata,
    })
}

/// Build the inspection details of the outputs of an operation.
///
/// Reject assignment types that rgb-lib cannot represent. Without a schema, which a fascia
/// inspected without a wallet may not be given, check only the type.
fn outputs_info<Id: SealTxid>(
    context: &str,
    asset_schema: Option<AssetSchema>,
    assignments: &Assignments<BlindSeal<Id>>,
    chain_net: ChainNet,
    witness_txid: Option<Txid>,
    mut is_ours: impl FnMut(&BuilderSeal<BlindSeal<Id>>) -> Option<bool>,
    is_terminal: Option<bool>,
) -> Result<Vec<RgbOutputInfo>, Error>
where
    BlindSeal<Id>: ExposedSeal,
{
    let mut outputs = vec![];
    for (ass_type, typed_assigns) in assignments.iter() {
        for no in 0..typed_assigns.len_u16() {
            let Some(assignment) = Assignment::from_typed_assigns(*ass_type, typed_assigns, no)
                .filter(|a| asset_schema.is_none_or(|schema| schema.supports_assignment(a)))
            else {
                let in_schema = asset_schema
                    .is_some_and(|schema| schema.schema().owned_types.contains_key(ass_type));
                let kind = if in_schema {
                    "currently unsupported"
                } else {
                    "unknown"
                };
                return Err(Error::RgbInspection {
                    details: format!("{context}: {kind} assignment type: {ass_type}"),
                });
            };
            let seal = typed_assigns.seal_at(no).expect("index in range");
            let (txid, vout, blinding, recipient_id) = match seal {
                BuilderSeal::Revealed(seal) => (
                    seal.txid().or(witness_txid).map(|t| t.to_string()),
                    Some(seal.vout().into_u32()),
                    Some(seal.blinding),
                    None,
                ),
                BuilderSeal::Concealed(seal) => {
                    let beneficiary = Beneficiary::BlindedSeal(*seal);
                    (
                        None,
                        None,
                        None,
                        Some(XChainNet::with(chain_net, beneficiary).to_string()),
                    )
                }
            };
            outputs.push(RgbOutputInfo {
                txid,
                vout,
                blinding,
                assignment,
                is_concealed: recipient_id.is_some(),
                recipient_id,
                is_ours: is_ours(seal),
                is_terminal,
            });
        }
    }
    Ok(outputs)
}

#[cfg(test)]
pub(crate) mod tests {
    //! Expected values for IFA, BFA, mint, link, burn and inflate come from rgb-lib d8ec1b3b.
    //! The other consignments use 6236d7e9, and inspect_fascia uses 4d87b372.
    //! The checked_schema fields come from rgb-lib 5af0661f.

    use super::*;
    use bdk_wallet::bitcoin::absolute::LockTime;
    use rgbstd::rgbcore::commit_verify::mpc::MerkleBlock;

    macro_rules! fixture {
        ($name:literal) => {
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/inspection/",
                $name
            ))
        };
    }

    const SEND: &[u8] = fixture!("send.rgbc");

    fn json(bytes: &[u8]) -> serde_json::Value {
        serde_json::from_slice(bytes).unwrap()
    }

    fn inspect_json(bytes: &[u8], filter: BundleFilter) -> serde_json::Value {
        serde_json::to_value(inspect_consignment(bytes, filter).unwrap()).unwrap()
    }

    fn matches_rgb_lib(bytes: &[u8], filter: BundleFilter, expected: &[u8]) {
        assert_eq!(inspect_json(bytes, filter), json(expected));
    }

    fn witness_txid(expected: &[u8]) -> String {
        json(expected)["witnesses"][0]["txid"]
            .as_str()
            .unwrap()
            .to_string()
    }

    // Write the send consignment in the validated transfer file format.
    fn validated_send(status: &[u8]) -> Vec<u8> {
        let mut bytes = SEND.to_vec();
        bytes[4..7].copy_from_slice(b"VTF");
        bytes.extend_from_slice(status);
        bytes
    }

    fn forged(witness_txid: &str, modifier: impl Fn(&mut WitnessBundle)) -> Vec<u8> {
        let mut consignment = RgbTransfer::load(SEND).unwrap();
        let witness_id = RgbTxid::from_str(witness_txid).unwrap();
        assert!(consignment.modify_bundle(witness_id, modifier));
        let mut bytes = vec![];
        consignment.save(&mut bytes).unwrap();
        bytes
    }

    pub(crate) fn bump_nonce(witness_bundle: &mut WitnessBundle) {
        let bundle = witness_bundle.bundle_mut();
        let mut known_transitions = bundle.known_transitions.to_unconfined();
        known_transitions[0].transition.nonce =
            known_transitions[0].transition.nonce.wrapping_add(1);
        bundle.known_transitions = Confined::from_iter_checked(known_transitions);
    }

    fn assert_inspection_error<T: fmt::Debug>(result: Result<T, Error>, text: &str) {
        assert!(
            matches!(&result, Err(Error::RgbInspection { details }) if details.contains(text)),
            "{result:?}"
        );
    }

    fn psbt(bytes: &[u8]) -> String {
        std::str::from_utf8(bytes).unwrap().trim().to_string()
    }

    fn entropy(fascia: &[u8]) -> u64 {
        parse_fascia(fascia, u64::MAX)
            .unwrap()
            .seal_witness()
            .mpc_merkle_block
            .entropy()
            .unwrap()
    }

    fn fascia_json(
        psbt: &str,
        fascia: &[u8],
        entropy: Option<u64>,
        network: BitcoinNetwork,
    ) -> serde_json::Value {
        serde_json::to_value(
            inspect_fascia(
                psbt.to_string(),
                fascia,
                entropy,
                u64::MAX,
                u32::MAX,
                network,
                None,
            )
            .unwrap(),
        )
        .unwrap()
    }

    /// Edit the JSON of a fascia and encode it again.
    pub(crate) fn tampered_fascia(
        fascia: &[u8],
        edit: impl FnOnce(&mut serde_json::Value),
    ) -> Vec<u8> {
        let mut json = serde_json::to_value(parse_fascia(fascia, u64::MAX).unwrap()).unwrap();
        edit(&mut json);
        serde_json::from_value::<Fascia>(json)
            .unwrap()
            .to_strict_serialized::<FILE_MAX_LEN>()
            .unwrap()
            .release()
    }

    /// Raise the nonce of the first known transition of the first bundle.
    pub(crate) fn fascia_with_bumped_nonce(fascia: &[u8]) -> Vec<u8> {
        tampered_fascia(fascia, |json| {
            let transition = json["bundles"]
                .as_object_mut()
                .unwrap()
                .values_mut()
                .next()
                .unwrap()["knownTransitions"][0]["transition"]
                .as_object_mut()
                .unwrap();
            let nonce = transition["nonce"].as_u64().unwrap();
            transition.insert(s!("nonce"), nonce.wrapping_add(1).into());
        })
    }

    /// Insert a P2TR output at `index` in the PSBT and in the fascia witness transaction.
    fn with_p2tr_output_at(psbt: &str, fascia: &[u8], index: usize) -> (String, Vec<u8>) {
        let mut psbt = Psbt::from_str(psbt).unwrap();
        let script = ScriptBuf::from_bytes([&[0x51, 0x20][..], &[0x01; 32]].concat());
        assert!(script.is_p2tr());
        psbt.unsigned_tx.output.insert(
            index,
            TxOut {
                value: BdkAmount::from_sat(1000),
                script_pubkey: script,
            },
        );
        psbt.outputs.insert(index, Default::default());
        let mut parsed = parse_fascia(fascia, u64::MAX).unwrap();
        parsed.update_witness_tx(psbt.unsigned_tx.clone());
        let bytes = parsed
            .to_strict_serialized::<FILE_MAX_LEN>()
            .unwrap()
            .release();
        (psbt.to_string(), bytes)
    }

    /// Conceal the seals of the transition that another transition of the same bundle spends.
    /// The bundle ID does not change.
    pub(crate) fn conceal_split(fascia: &[u8]) -> Vec<u8> {
        let parsed = parse_fascia(fascia, u64::MAX).unwrap();
        let bundle = parsed.bundles().values().next().unwrap();
        let spent_opids: Vec<OpId> = bundle
            .known_transitions
            .iter()
            .flat_map(|kt| kt.transition.inputs().iter().map(|i| i.op))
            .collect();
        let split = bundle
            .known_transitions
            .iter()
            .find(|kt| spent_opids.contains(&kt.opid))
            .unwrap();
        tampered_fascia(fascia, |json| {
            let split_json = json["bundles"]
                .as_object_mut()
                .unwrap()
                .values_mut()
                .next()
                .unwrap()["knownTransitions"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|kt| kt["opid"] == serde_json::to_value(split.opid).unwrap())
                .unwrap();
            for (ass_type, assignment_json) in split_json["transition"]["assignments"]
                .as_object_mut()
                .unwrap()
                .iter_mut()
            {
                let ass_type = AssignmentType::with(ass_type.parse().unwrap());
                let assignment = split.transition.assignments.get(&ass_type).unwrap();
                *assignment_json = serde_json::to_value(assignment.conceal()).unwrap();
            }
        })
    }

    /// Recommit the PSBT to `bundles`. Return it with the updated fascia bytes.
    pub(crate) fn commit_to_bundles(
        psbt: &str,
        fascia: &Fascia,
        entropy: u64,
        bundles: BTreeMap<ContractId, TransitionBundle>,
    ) -> (String, Vec<u8>) {
        let mut source = MultiSource::with_static_entropy(entropy);
        source.messages = MediumOrdMap::from_checked(
            bundles
                .iter()
                .map(|(contract_id, bundle)| {
                    (
                        ProtocolId::from(*contract_id),
                        Message::from(bundle.bundle_id()),
                    )
                })
                .collect(),
        );
        let tree = MerkleTree::try_commit(&source).unwrap();
        let mut psbt = Psbt::from_str(psbt).unwrap();
        let opret_output = psbt
            .unsigned_tx
            .output
            .iter_mut()
            .find(|o| o.script_pubkey.is_op_return())
            .unwrap();
        opret_output.script_pubkey = ScriptBuf::new_op_return(tree.commit_id().to_byte_array());
        let mut seal_witness = fascia.seal_witness().clone();
        seal_witness.tx = psbt.unsigned_tx.clone();
        seal_witness.mpc_merkle_block = MerkleBlock::from(&tree);
        let fascia = Fascia::new(seal_witness, Confined::from_checked(bundles));
        let bytes = fascia
            .to_strict_serialized::<FILE_MAX_LEN>()
            .unwrap()
            .release();
        (psbt.to_string(), bytes)
    }

    /// Commit the only contract of a fascia to the given bundle again. Return the PSBT with the new
    /// commitment and the fascia with the new witness transaction and MPC proof.
    pub(crate) fn recommitted(
        psbt: &str,
        fascia: &[u8],
        bundle: TransitionBundle,
    ) -> (String, Vec<u8>) {
        let parsed = parse_fascia(fascia, u64::MAX).unwrap();
        assert_eq!(parsed.bundles().len(), 1);
        let contract_id = *parsed.bundles().keys().next().unwrap();
        commit_to_bundles(
            psbt,
            &parsed,
            entropy(fascia),
            BTreeMap::from([(contract_id, bundle)]),
        )
    }

    /// The only bundle of a fascia.
    fn only_bundle(fascia: &[u8]) -> TransitionBundle {
        let parsed = parse_fascia(fascia, u64::MAX).unwrap();
        assert_eq!(parsed.bundles().len(), 1);
        parsed.bundles().values().next().unwrap().clone()
    }

    /// Change the only transfer of a fascia to assign one more than it spends.
    pub(crate) fn unbalanced_transfer(psbt: &str, fascia: &[u8]) -> (String, Vec<u8>) {
        let bundle = only_bundle(fascia);
        assert_eq!(bundle.known_transitions.len(), 1);
        let mut transition = bundle.known_transitions[0].transition.clone();
        let Some(TypedAssigns::Fungible(assigns)) = transition.assignments.get(&OS_ASSET) else {
            panic!("a NIA transfer assigns fungible state");
        };
        let mut assigns: Vec<_> = assigns.iter().cloned().collect();
        assigns[0].state = RevealedValue::from(assigns[0].state.as_u64() + 1);
        let assigns = TypedAssigns::Fungible(AssignVec::with(
            NonEmptyVec::try_from_iter(assigns).unwrap(),
        ));
        transition.assignments.insert(OS_ASSET, assigns).unwrap();
        let opid = transition.id();
        let input_map: BTreeMap<_, _> = bundle
            .input_map
            .keys()
            .map(|opout| (*opout, opid))
            .collect();
        let bundle = TransitionBundle {
            input_map: Confined::from_checked(input_map),
            known_transitions: NonEmptyVec::with(KnownTransition::new(opid, transition)),
        };
        recommitted(psbt, fascia, bundle)
    }

    /// In a burn fascia, bind an input of the split to the burn, which does not spend it. Return
    /// the PSBT and the fascia committing to it, and the error the inspection gives.
    fn misdirected_split_input(psbt: &str, fascia: &[u8]) -> ((String, Vec<u8>), String) {
        let bundle = only_bundle(fascia);
        let split = bundle
            .known_transitions
            .iter()
            .find(|kt| kt.transition.transition_type == TS_TRANSFER)
            .unwrap();
        let burn = bundle
            .known_transitions
            .iter()
            .find(|kt| kt.transition.transition_type != TS_TRANSFER)
            .unwrap();
        let input = *split.transition.inputs().iter().next().unwrap();
        let mut input_map = bundle.input_map.to_unconfined();
        input_map.insert(input, burn.opid);
        let text = format!(
            "input {input}, committed to transition {}, is not spent by a disclosed transition",
            burn.opid
        );
        let bundle = TransitionBundle {
            input_map: Confined::from_checked(input_map),
            known_transitions: bundle.known_transitions.clone(),
        };
        (recommitted(psbt, fascia, bundle), text)
    }

    #[test]
    fn inspect_consignment_invalid_bytes() {
        // not a consignment
        for bytes in [&b""[..], b"not a consignment"] {
            let result = inspect_consignment(bytes, BundleFilter::All);
            assert!(
                matches!(&result, Err(Error::InvalidConsignment)),
                "{result:?}"
            );
        }

        // invalid witness TXID
        let result = inspect_consignment(
            b"not a consignment",
            BundleFilter::Witness("invalid".to_string()),
        );
        assert!(matches!(&result, Err(Error::InvalidTxid)), "{result:?}");

        // a schema definition
        let mut bytes = vec![];
        NonInflatableAsset::schema_definition()
            .save(&mut bytes)
            .unwrap();
        let result = inspect_consignment(&bytes, BundleFilter::All);
        assert!(
            matches!(&result, Err(Error::InvalidConsignment)),
            "{result:?}"
        );
    }

    #[test]
    fn issuance_matches_rgb_lib() {
        let nia = fixture!("issuance_nia.rgbc");
        let ifa = fixture!("issuance_ifa.rgbc");
        let linked = fixture!("issuance_ifa_linked.rgbc");
        let bfa = fixture!("issuance_bfa.rgbc");
        matches_rgb_lib(nia, BundleFilter::All, fixture!("issuance_nia.all.json"));
        matches_rgb_lib(ifa, BundleFilter::All, fixture!("issuance_ifa.all.json"));
        matches_rgb_lib(
            linked,
            BundleFilter::All,
            fixture!("issuance_ifa_linked.all.json"),
        );
        matches_rgb_lib(bfa, BundleFilter::All, fixture!("issuance_bfa.all.json"));
        matches_rgb_lib(
            fixture!("issuance_ifa_no_ticker.rgbc"),
            BundleFilter::All,
            fixture!("issuance_ifa_no_ticker.all.json"),
        );
        matches_rgb_lib(
            fixture!("issuance_bfa_no_ticker.rgbc"),
            BundleFilter::All,
            fixture!("issuance_bfa_no_ticker.all.json"),
        );
        let uda = fixture!("issuance_uda.rgbc");
        matches_rgb_lib(uda, BundleFilter::All, fixture!("issuance_uda.all.json"));
        let cfa = fixture!("issuance_cfa.rgbc");
        matches_rgb_lib(cfa, BundleFilter::All, fixture!("issuance_cfa.all.json"));
    }

    #[test]
    fn send_matches_rgb_lib() {
        let t1 = witness_txid(fixture!("send.witness.json"));
        matches_rgb_lib(
            SEND,
            BundleFilter::Terminals,
            fixture!("send.terminals.json"),
        );
        matches_rgb_lib(SEND, BundleFilter::All, fixture!("send.all.json"));
        let uda = fixture!("transfer_uda.rgbc");
        matches_rgb_lib(uda, BundleFilter::All, fixture!("transfer_uda.all.json"));
        let cfa = fixture!("transfer_cfa.rgbc");
        matches_rgb_lib(cfa, BundleFilter::All, fixture!("transfer_cfa.all.json"));
        matches_rgb_lib(
            SEND,
            BundleFilter::Witness(t1),
            fixture!("send.witness.json"),
        );

        // the validated transfer file gives the same inspection
        let valid = validated_send(&serde_json::to_vec(&ValidationStatus::default()).unwrap());
        assert_eq!(
            inspect_json(&valid, BundleFilter::Terminals),
            json(fixture!("send.terminals.json"))
        );
        let result = inspect_consignment(&validated_send(b"{"), BundleFilter::Terminals);
        assert!(
            matches!(&result, Err(Error::InvalidConsignment)),
            "{result:?}"
        );

        // the contract consignment carries the genesis only
        let mut contract = vec![];
        RgbTransfer::load(SEND)
            .unwrap()
            .into_contract()
            .save(&mut contract)
            .unwrap();
        let contract = inspect_consignment(&contract, BundleFilter::Terminals).unwrap();
        assert!(!contract.is_transfer);
        assert!(contract.witnesses.is_empty());
        assert_eq!(
            serde_json::to_value(&contract.genesis).unwrap(),
            json(fixture!("send.terminals.json"))["genesis"]
        );
    }

    #[test]
    fn mint_matches_rgb_lib() {
        let mint = fixture!("mint.rgbc");
        matches_rgb_lib(mint, BundleFilter::Terminals, fixture!("mint.all.json"));
    }

    #[test]
    fn link_burn_inflate_match_rgb_lib() {
        matches_rgb_lib(
            fixture!("link.rgbc"),
            BundleFilter::Terminals,
            fixture!("link.terminals.json"),
        );
        matches_rgb_lib(
            fixture!("burn.rgbc"),
            BundleFilter::Terminals,
            fixture!("burn.terminals.json"),
        );
        // a send of inflated supply carries the inflation
        matches_rgb_lib(
            fixture!("inflate.rgbc"),
            BundleFilter::All,
            fixture!("inflate.all.json"),
        );
    }

    #[test]
    fn fascia_matches_rgb_lib() {
        let cases: [(&[u8], &[u8], &[u8]); 6] = [
            (
                fixture!("fascia_send.psbt"),
                fixture!("fascia_send.fascia"),
                fixture!("fascia_send.json"),
            ),
            (
                fixture!("fascia_burn.psbt"),
                fixture!("fascia_burn.fascia"),
                fixture!("fascia_burn.json"),
            ),
            (
                fixture!("fascia_inflation.psbt"),
                fixture!("fascia_inflation.fascia"),
                fixture!("fascia_inflation.json"),
            ),
            (
                fixture!("fascia_link.psbt"),
                fixture!("fascia_link.fascia"),
                fixture!("fascia_link.json"),
            ),
            (
                fixture!("fascia_uda.psbt"),
                fixture!("fascia_uda.fascia"),
                fixture!("fascia_uda.json"),
            ),
            (
                fixture!("fascia_cfa.psbt"),
                fixture!("fascia_cfa.fascia"),
                fixture!("fascia_cfa.json"),
            ),
        ];
        for (psbt_bytes, fascia, expected) in cases {
            let psbt = psbt(psbt_bytes);
            let e = entropy(fascia);
            assert_eq!(
                fascia_json(&psbt, fascia, Some(e), BitcoinNetwork::Regtest),
                json(expected)
            );
            assert_eq!(
                fascia_json(&psbt, fascia, None, BitcoinNetwork::Regtest),
                json(expected)
            );
        }

        let fascia = fixture!("fascia_send.fascia");
        assert_eq!(
            fascia_json(
                &psbt(fixture!("fascia_send.psbt")),
                fascia,
                Some(entropy(fascia)),
                BitcoinNetwork::Testnet
            ),
            json(
                std::str::from_utf8(fixture!("fascia_send.json"))
                    .unwrap()
                    .replace("bcrt:utxob:", "tb3:utxob:")
                    .as_bytes()
            )
        );
    }

    #[test]
    fn inspect_fascia_invalid_input() {
        let psbt = psbt(fixture!("fascia_send.psbt"));
        let fascia = fixture!("fascia_send.fascia");
        let inspect = |psbt: &str, fascia: &[u8]| {
            inspect_fascia(
                psbt.to_string(),
                fascia,
                None,
                u64::MAX,
                u32::MAX,
                BitcoinNetwork::Regtest,
                None,
            )
        };

        let result = inspect("not a PSBT", fascia);
        assert!(
            matches!(result, Err(Error::InvalidPsbt { .. })),
            "{result:?}"
        );

        let mut trailing = fascia.to_vec();
        trailing.push(0);
        for bytes in [&b""[..], b"not a fascia", &trailing] {
            let result = inspect(&psbt, bytes);
            assert!(matches!(result, Err(Error::InvalidFascia)), "{result:?}");
        }

        // a fascia longer than the max size is refused
        let size = fascia.len() as u64;
        let limited = |max_fascia_size: u64, max_bundles: u32| {
            inspect_fascia(
                psbt.clone(),
                fascia,
                None,
                max_fascia_size,
                max_bundles,
                BitcoinNetwork::Regtest,
                None,
            )
        };
        let result = limited(size - 1, u32::MAX);
        assert!(
            matches!(result, Err(Error::FileTooLarge { max_size }) if max_size == size - 1),
            "{result:?}"
        );
        limited(size, u32::MAX).unwrap();

        // the size check runs before the decode
        let result = inspect_fascia(
            psbt.clone(),
            b"not a fascia",
            None,
            0,
            u32::MAX,
            BitcoinNetwork::Regtest,
            None,
        );
        assert!(
            matches!(result, Err(Error::FileTooLarge { max_size: 0 })),
            "{result:?}"
        );

        // a fascia with more bundles than the max is refused
        let result = limited(u64::MAX, 0);
        assert!(
            matches!(&result, Err(Error::RgbInspection { details })
                if details == "fascia bundle count 1 exceeds the maximum of 0"),
            "{result:?}"
        );
        limited(u64::MAX, 1).unwrap();
    }

    #[test]
    fn forged_fascia_refused() {
        let burn = fixture!("fascia_burn.fascia");
        let burn_psbt = psbt(fixture!("fascia_burn.psbt"));
        let psbt = psbt(fixture!("fascia_send.psbt"));
        let fascia = fixture!("fascia_send.fascia");
        let e = entropy(fascia);
        let inspect = |fascia: &[u8], entropy: Option<u64>| {
            inspect_fascia(
                psbt.clone(),
                fascia,
                entropy,
                u64::MAX,
                u32::MAX,
                BitcoinNetwork::Regtest,
                None,
            )
        };

        // an entropy that is not the one the fascia carries
        let result = inspect(fascia, Some(e.wrapping_add(1)));
        assert_inspection_error(result, &format!("built with entropy {e}, not the given"));

        // a transition not committed by its bundle
        let tampered = fascia_with_bumped_nonce(fascia);
        assert_inspection_error(inspect(&tampered, Some(e)), "is not committed");

        // a bundle filed under another contract
        let asset_id = json(fixture!("fascia_send.json"))["operations"][0]["asset_id"]
            .as_str()
            .unwrap()
            .to_string();
        let tampered = tampered_fascia(fascia, |json| {
            let bundle = json["bundles"]
                .as_object()
                .unwrap()
                .values()
                .next()
                .unwrap()
                .clone();
            json["bundles"] = serde_json::Value::Object(serde_json::Map::from_iter([(
                ContractId::from([1u8; 32]).to_string(),
                bundle,
            )]));
        });
        assert_inspection_error(
            inspect(&tampered, Some(e)),
            &format!("is of contract {asset_id}"),
        );

        // a bundle that lists the same transition twice
        let tampered = tampered_fascia(fascia, |json| {
            let known_transitions = json["bundles"]
                .as_object_mut()
                .unwrap()
                .values_mut()
                .next()
                .unwrap()["knownTransitions"]
                .as_array_mut()
                .unwrap();
            known_transitions.push(known_transitions[0].clone());
        });
        assert_inspection_error(inspect(&tampered, Some(e)), "is listed twice");

        // a commitment that does not carry its entropy
        let tampered = tampered_fascia(fascia, |json| {
            json["sealWitness"]["mpcMerkleBlock"]["entropy"] = serde_json::Value::Null;
        });
        assert_inspection_error(inspect(&tampered, None), "doesn't carry the entropy");
        assert_eq!(
            serde_json::to_value(inspect(&tampered, Some(e)).unwrap()).unwrap(),
            json(fixture!("fascia_send.json"))
        );
        assert_inspection_error(
            inspect(&tampered, Some(e.wrapping_add(1))),
            "doesn't commit to",
        );

        // a PSBT of another transaction
        let mut other_psbt = Psbt::from_str(&psbt).unwrap();
        let lock_time = other_psbt.unsigned_tx.lock_time.to_consensus_u32();
        other_psbt.unsigned_tx.lock_time = LockTime::from_consensus(lock_time.wrapping_add(1));
        let result = inspect_fascia(
            other_psbt.to_string(),
            fascia,
            Some(e),
            u64::MAX,
            0,
            BitcoinNetwork::Regtest,
            None,
        );
        assert_inspection_error(result, "does not match PSBT TXID");

        // an opret commitment counts only in the first OP_RETURN or P2TR output
        let outputs = Psbt::from_str(&psbt).unwrap().unsigned_tx.output;
        let opret_vout = outputs
            .iter()
            .position(|o| o.script_pubkey.is_op_return())
            .unwrap();
        let (p, f) = with_p2tr_output_at(&psbt, fascia, outputs.len());
        inspect_fascia(
            p,
            &f,
            Some(e),
            u64::MAX,
            u32::MAX,
            BitcoinNetwork::Regtest,
            None,
        )
        .unwrap();
        let (p, f) = with_p2tr_output_at(&psbt, fascia, opret_vout);
        let result = inspect_fascia(
            p,
            &f,
            Some(e),
            u64::MAX,
            u32::MAX,
            BitcoinNetwork::Regtest,
            None,
        );
        assert_inspection_error(result, "can only host a tapret1st commitment");

        // the bundle count check runs before the bundle inspection
        let result = fascia_inspection(
            &Psbt::from_str(&psbt).unwrap(),
            &parse_fascia(fascia, u64::MAX).unwrap(),
            Some(e),
            0,
            |_, _, _| panic!("bundle inspected"),
        );
        assert!(
            matches!(&result, Err(Error::RgbInspection { details })
                if details == "fascia bundle count 1 exceeds the maximum of 0"),
            "{result:?}"
        );

        // an input that spends a concealed seal of the bundle
        let result = inspect_fascia(
            burn_psbt,
            &conceal_split(burn),
            Some(entropy(burn)),
            u64::MAX,
            u32::MAX,
            BitcoinNetwork::Regtest,
            None,
        );
        assert_inspection_error(result, "isn't assigned by the bundle");
    }

    #[test]
    fn forged_consignment_refused() {
        let t1 = witness_txid(fixture!("send.witness.json"));
        let t2 = witness_txid(fixture!("send.terminals.json"));

        // a history transition with another ID does not resolve the inputs that spend it
        let bytes = forged(&t1, bump_nonce);
        let result = inspect_consignment(&bytes, BundleFilter::Terminals);
        assert_inspection_error(result, "unknown input");

        // an absent witness is refused before the genesis is read
        let mut consignment = RgbTransfer::load(SEND).unwrap();
        assert!(
            consignment
                .genesis
                .globals
                .remove(&GS_TERMS)
                .unwrap()
                .is_some()
        );
        let mut no_terms = vec![];
        consignment.save(&mut no_terms).unwrap();
        assert_inspection_error(inspect_consignment(&no_terms, BundleFilter::All), "missing");
        for bytes in [SEND, &no_terms] {
            let result = inspect_consignment(bytes, BundleFilter::Witness("00".repeat(32)));
            assert_inspection_error(result, "not found");
        }

        // a bundle not committed by its witness
        let bytes = forged(&t2, |witness_bundle| {
            for output in witness_bundle.tx.output.iter_mut() {
                output.script_pubkey = ScriptBuf::new();
            }
        });
        let result = inspect_consignment(&bytes, BundleFilter::Terminals);
        assert_inspection_error(result, "doesn't commit to");

        // a transition not committed by its bundle
        let bytes = forged(&t2, bump_nonce);
        let result = inspect_consignment(&bytes, BundleFilter::Terminals);
        assert_inspection_error(result, "is not committed");
    }

    #[test]
    fn has_concealed_transitions() {
        let operation = |committed_transition_count| RgbOperationInfo {
            asset_id: s!("asset"),
            committed_transition_count,
            committed_input_count: 1,
            transitions: vec![RgbTransitionInfo {
                r#type: TypeOfTransition::Transfer,
                opid: s!("opid"),
                inputs: vec![],
                outputs: vec![],
                globals: vec![],
                metadata: vec![],
            }],
            checked_schema: None,
        };
        assert!(operation(2).has_concealed_transitions());
        assert!(!operation(1).has_concealed_transitions());
        let inspection = |operations| RgbInspection {
            txid: s!("txid"),
            close_method: CloseMethod::OpretFirst,
            commitment_hex: s!("00"),
            operations,
        };
        assert!(inspection(vec![operation(1), operation(2)]).has_concealed_transitions());
        assert!(!inspection(vec![operation(1)]).has_concealed_transitions());
    }

    fn asset_id(expected: &[u8]) -> String {
        json(expected)["operations"][0]["asset_id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn inspect_schemas(
        psbt: &str,
        fascia: &[u8],
        asset_schemas: Option<HashMap<String, AssetSchema>>,
    ) -> Result<RgbInspection, Error> {
        inspect_fascia(
            psbt.to_string(),
            fascia,
            Some(entropy(fascia)),
            u64::MAX,
            u32::MAX,
            BitcoinNetwork::Regtest,
            asset_schemas,
        )
    }

    #[test]
    fn fascia_undisclosed_transition_refused() {
        let burn = fixture!("fascia_burn.fascia");
        let burn_psbt = psbt(fixture!("fascia_burn.psbt"));
        let bundle = only_bundle(burn);
        assert_eq!(bundle.known_transitions.len(), 2);
        for dropped in bundle.known_transitions.iter() {
            let tampered = tampered_fascia(burn, |json| {
                json["bundles"]
                    .as_object_mut()
                    .unwrap()
                    .values_mut()
                    .next()
                    .unwrap()["knownTransitions"]
                    .as_array_mut()
                    .unwrap()
                    .retain(|kt| kt["opid"] != serde_json::to_value(dropped.opid).unwrap());
            });
            let text = format!(
                "input {}, committed to transition {}, is not spent by a disclosed transition",
                dropped.transition.inputs().iter().next().unwrap(),
                dropped.opid
            );
            let result = inspect_fascia(
                burn_psbt.clone(),
                &tampered,
                Some(entropy(burn)),
                u64::MAX,
                u32::MAX,
                BitcoinNetwork::Regtest,
                None,
            );
            assert_inspection_error(result, &text);
        }
    }

    #[test]
    fn fascia_misdirected_input_refused() {
        let burn = fixture!("fascia_burn.fascia");
        let burn_psbt = psbt(fixture!("fascia_burn.psbt"));
        let ((psbt, fascia), text) = misdirected_split_input(&burn_psbt, burn);
        assert_inspection_error(inspect_schemas(&psbt, &fascia, None), &text);
        // the disclosure check runs before the structure check
        let schemas = HashMap::from([(asset_id(fixture!("fascia_burn.json")), AssetSchema::Nia)]);
        assert_inspection_error(inspect_schemas(&psbt, &fascia, Some(schemas)), &text);
    }

    #[test]
    fn parse_asset_schemas_ids() {
        let contract_id = ContractId::from([1; 32]);
        let other_contract_id = ContractId::from([2; 32]);
        let asset_id = contract_id.to_string();
        let asset_id_no_prefix = asset_id.strip_prefix("rgb:").unwrap().to_string();

        // an asset ID names its asset in any of its forms
        for id in [&asset_id, &asset_id_no_prefix] {
            let parsed = parse_asset_schemas(HashMap::from([
                (id.clone(), AssetSchema::Nia),
                (other_contract_id.to_string(), AssetSchema::Ifa),
            ]))
            .unwrap();
            assert_eq!(
                parsed,
                HashMap::from([
                    (contract_id, AssetSchema::Nia),
                    (other_contract_id, AssetSchema::Ifa),
                ])
            );
        }

        // the same asset can be given twice, with the same schema
        let parsed = parse_asset_schemas(HashMap::from([
            (asset_id.clone(), AssetSchema::Nia),
            (asset_id_no_prefix.clone(), AssetSchema::Nia),
        ]))
        .unwrap();
        assert_eq!(parsed, HashMap::from([(contract_id, AssetSchema::Nia)]));
        // with two schemas it is refused, naming them in the order of the IDs
        assert!(asset_id_no_prefix < asset_id);
        for (schema, schema_no_prefix) in [
            (AssetSchema::Nia, AssetSchema::Ifa),
            (AssetSchema::Ifa, AssetSchema::Nia),
        ] {
            let result = parse_asset_schemas(HashMap::from([
                (asset_id.clone(), schema),
                (asset_id_no_prefix.clone(), schema_no_prefix),
            ]));
            assert_inspection_error(
                result,
                &format!(
                    "asset {asset_id} is given both the {schema_no_prefix} and the {schema} \
                     schemas"
                ),
            );
        }

        // an ID that is not an asset ID is refused, the first one in the order of the IDs
        let result = parse_asset_schemas(HashMap::from([
            (asset_id, AssetSchema::Nia),
            (s!("not an asset ID"), AssetSchema::Nia),
            (s!("neither is this"), AssetSchema::Nia),
        ]));
        assert!(
            matches!(&result, Err(Error::InvalidContractId { contract_id }) if contract_id == "neither is this"),
            "{result:?}"
        );
    }

    #[test]
    fn fascia_asset_schemas() {
        let inspect = |name: &str, schemas: Option<HashMap<String, AssetSchema>>| {
            let (psbt_bytes, fascia): (&[u8], &[u8]) = match name {
                "send" => (fixture!("fascia_send.psbt"), fixture!("fascia_send.fascia")),
                "burn" => (fixture!("fascia_burn.psbt"), fixture!("fascia_burn.fascia")),
                "inflation" => (
                    fixture!("fascia_inflation.psbt"),
                    fixture!("fascia_inflation.fascia"),
                ),
                "link" => (fixture!("fascia_link.psbt"), fixture!("fascia_link.fascia")),
                _ => unreachable!(),
            };
            inspect_schemas(&psbt(psbt_bytes), fascia, schemas)
        };
        let checked = |unchecked: &RgbInspection, schema| {
            let mut checked = unchecked.clone();
            checked.operations[0].checked_schema = Some(schema);
            checked
        };

        // an asset the map gives no schema of is not checked, and the inspection reports it
        let send = asset_id(fixture!("fascia_send.json"));
        let unchecked = inspect("send", None).unwrap();
        assert_eq!(unchecked.operations[0].checked_schema, None);
        assert!(unchecked.has_unchecked_operations());
        let nia = checked(&unchecked, AssetSchema::Nia);
        assert!(!nia.has_unchecked_operations());
        let other = ContractId::from([1; 32]).to_string();
        let schemas = HashMap::from([
            (send.clone(), AssetSchema::Nia),
            (other.clone(), AssetSchema::Ifa),
        ]);
        assert_eq!(inspect("send", Some(schemas)).unwrap(), nia);
        // an asset ID names its asset in any of its forms
        let send_no_prefix = send.strip_prefix("rgb:").unwrap().to_string();
        let schemas = HashMap::from([(send_no_prefix, AssetSchema::Nia)]);
        assert_eq!(inspect("send", Some(schemas)).unwrap(), nia);
        // an ID that is not an asset ID is refused, not ignored
        let schemas = HashMap::from([
            (send, AssetSchema::Nia),
            (s!("not an asset ID"), AssetSchema::Ifa),
        ]);
        let result = inspect("send", Some(schemas));
        assert!(
            matches!(&result, Err(Error::InvalidContractId { contract_id }) if contract_id == "not an asset ID"),
            "{result:?}"
        );
        assert_eq!(inspect("send", Some(HashMap::new())).unwrap(), unchecked);
        let schemas = HashMap::from([(other, AssetSchema::Nia)]);
        assert_eq!(inspect("send", Some(schemas)).unwrap(), unchecked);

        // the structure of the transitions is checked against the schema
        let burn = asset_id(fixture!("fascia_burn.json"));
        let unchecked = inspect("burn", None).unwrap();
        let schemas = HashMap::from([(burn.clone(), AssetSchema::Ifa)]);
        assert_eq!(
            inspect("burn", Some(schemas)).unwrap(),
            checked(&unchecked, AssetSchema::Ifa)
        );
        let schemas = HashMap::from([(burn, AssetSchema::Nia)]);
        assert_inspection_error(
            inspect("burn", Some(schemas)),
            "doesn't follow the NonInflatableAsset schema",
        );
        let ids = [
            ("inflation", asset_id(fixture!("fascia_inflation.json"))),
            ("link", asset_id(fixture!("fascia_link.json"))),
        ];
        for (name, id) in ids {
            let unchecked = inspect(name, None).unwrap();
            let schemas = HashMap::from([(id.clone(), AssetSchema::Ifa)]);
            assert_eq!(
                inspect(name, Some(schemas)).unwrap(),
                checked(&unchecked, AssetSchema::Ifa)
            );
            if name == "inflation" {
                let schemas = HashMap::from([(id.clone(), AssetSchema::Nia)]);
                assert_inspection_error(
                    inspect(name, Some(schemas)),
                    &format!("bundle for contract {id}: unknown assignment type: "),
                );
            }
        }
    }

    #[test]
    fn fascia_unbalanced_transfer_structure_only() {
        let send = fixture!("fascia_send.fascia");
        let send_psbt = psbt(fixture!("fascia_send.psbt"));
        let (psbt, fascia) = unbalanced_transfer(&send_psbt, send);
        let schemas = HashMap::from([(asset_id(fixture!("fascia_send.json")), AssetSchema::Nia)]);
        let inspection = inspect_schemas(&psbt, &fascia, Some(schemas)).unwrap();
        assert_eq!(
            inspection.operations[0].checked_schema,
            Some(AssetSchema::Nia)
        );
        let sum = |inspection: &RgbInspection| -> u64 {
            inspection.operations[0]
                .transitions
                .iter()
                .flat_map(|t| &t.outputs)
                .map(|o| match o.assignment {
                    Assignment::Fungible(amount) => amount,
                    _ => 0,
                })
                .sum()
        };
        let original = inspect_schemas(&send_psbt, send, None).unwrap();
        assert_eq!(sum(&inspection), sum(&original) + 1);
    }

    #[test]
    fn opout_assignment_types() {
        let opid = OpId::from([1; 32]);
        let opout = |ty| Opout::try_from(RgbOpout::new(opid, ty, 3));

        assert_eq!(
            opout(OS_ASSET).unwrap(),
            Opout {
                opid: opid.to_string(),
                assignment_type: TypeOfAssignment::Asset,
                index: 3,
            }
        );
        assert_eq!(
            opout(OS_INFLATION).unwrap().assignment_type,
            TypeOfAssignment::InflationRight
        );
        assert_eq!(
            opout(OS_LINK).unwrap().assignment_type,
            TypeOfAssignment::LinkRight
        );
        assert_eq!(
            opout(OS_MINT).unwrap().assignment_type,
            TypeOfAssignment::MintRight
        );

        // an assignment type no supported schema defines
        let unknown = AssignmentType::with(u16::MAX);
        assert_eq!(opout(unknown), Err(unknown));
    }

    #[test]
    fn outputs_info_unsupported_assignment_type() {
        // build assignments with a single declarative output of the given type
        let assignments = |ty: AssignmentType| {
            let assign = Assign::with(
                BuilderSeal::Revealed(GraphSeal::new_random_vout(0)),
                VoidState::default(),
            );
            let mut assignments = Assignments::<GraphSeal>::default();
            assignments
                .insert(
                    ty,
                    TypedAssigns::Declarative(AssignVec::with(NonEmptyVec::with(assign))),
                )
                .unwrap();
            assignments
        };
        let outputs = |asset_schema: Option<AssetSchema>, ty: AssignmentType| {
            outputs_info(
                "ctx",
                asset_schema,
                &assignments(ty),
                ChainNet::BitcoinRegtest,
                None,
                |_| None,
                None,
            )
        };

        // supported types
        let result = outputs(Some(AssetSchema::Ifa), OS_LINK).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].assignment, Assignment::LinkRight);
        let result = outputs(Some(AssetSchema::Bfa), OS_MINT).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].assignment, Assignment::MintRight);

        // type unknown to the schema
        let result = outputs(Some(AssetSchema::Nia), OS_LINK);
        assert!(
            matches!(
                &result,
                Err(Error::RgbInspection { details })
                    if *details == format!("ctx: unknown assignment type: {OS_LINK}")
            ),
            "{result:?}"
        );

        // without a schema, only the type is checked
        let result = outputs(None, OS_LINK).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].assignment, Assignment::LinkRight);
        let result = outputs(None, AssignmentType::with(u16::MAX));
        assert!(
            matches!(
                &result,
                Err(Error::RgbInspection { details })
                    if details == "ctx: unknown assignment type: 65535"
            ),
            "{result:?}"
        );
    }
}
