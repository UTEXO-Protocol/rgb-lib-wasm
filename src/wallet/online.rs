//! RGB wallet
//!
//! This module defines the online methods of the [`Wallet`] structure and all its related data.

use super::*;

const SCHEMAS_SUPPORTING_INFLATION: [database::enums::AssetSchema; 1] = [AssetSchema::Ifa];
const SCHEMAS_SUPPORTING_BURN: [database::enums::AssetSchema; 2] =
    [AssetSchema::Ifa, AssetSchema::Bfa];

pub(crate) const UTXO_SIZE: u32 = 1000;
pub(crate) const UTXO_NUM: u8 = 5;

pub(crate) const MIN_FEE_RATE: u64 = 1;

/// How long FastSync watches the scripts of a dropped TX, in case the indexer reports it again.
/// This is the default mempool expiry of Bitcoin Core.
pub(crate) const DROPPED_TX_WATCH_SECS: u64 = 14 * 24 * 60 * 60;

pub(crate) const MIN_BLOCK_ESTIMATION: u16 = 1;
pub(crate) const MAX_BLOCK_ESTIMATION: u16 = 1008;

#[cfg(test)]
thread_local! {
    pub(crate) static MOCK_SPAM_RECIPIENT_ASSIGNMENTS: std::cell::RefCell<Option<(u16, u64)>> =
        const { std::cell::RefCell::new(None) };
    pub(crate) static MOCK_SPAM_HIDDEN_SPENDS: std::cell::RefCell<Option<()>> =
        const { std::cell::RefCell::new(None) };
    // test mock: accept a consignment that pays an invoice more than one allocation
    pub(crate) static MOCK_ACCEPT_MULTIPLE_ALLOCATIONS: std::cell::RefCell<bool> =
        const { std::cell::RefCell::new(false) };
    pub(crate) static MOCK_MINT_KEPT_AMOUNT: std::cell::RefCell<Option<u64>> =
        const { std::cell::RefCell::new(None) };
    // test counter: received consignments validated
    pub(crate) static RECEIVED_CONSIGNMENT_VALIDATIONS: std::cell::RefCell<usize> =
        const { std::cell::RefCell::new(0) };
    // test mock: keep a processed receive in WaitingCounterparty with no ACK
    pub(crate) static MOCK_ACK_PENDING: std::cell::RefCell<bool> =
        const { std::cell::RefCell::new(false) };
    // test mock: fail the next broadcast with an error that is not a fee error
    pub(crate) static MOCK_BROADCAST_FAIL: std::cell::RefCell<bool> =
        const { std::cell::RefCell::new(false) };
}

// test mock: move part of the recipient amount to `num` extra assignments of `amount` to the
// same concealed seal
#[cfg(test)]
pub(crate) fn mock_spam_recipient_assignments(mut transition: Transition) -> Transition {
    let Some((num, amount)) = MOCK_SPAM_RECIPIENT_ASSIGNMENTS.take() else {
        return transition;
    };
    let Some(TypedAssigns::Fungible(assignments)) = transition.assignments.get_mut(&OS_ASSET)
    else {
        panic!("transition has no fungible assignments");
    };
    let (idx, seal, recipient_amount) = assignments
        .iter()
        .enumerate()
        .find_map(|(i, a)| match a.seal {
            BuilderSeal::Concealed(seal) => Some((i, seal, a.state.as_u64())),
            BuilderSeal::Revealed(_) => None,
        })
        .unwrap();
    let spam_total = (num as u64)
        .checked_mul(amount)
        .expect("spam total overflows u64");
    assert!(recipient_amount > spam_total);
    assignments.get_mut(idx).unwrap().state = RevealedValue::new(recipient_amount - spam_total);
    for _ in 0..num {
        assignments
            .push(Assign {
                seal: BuilderSeal::Concealed(seal),
                state: RevealedValue::new(amount),
            })
            .unwrap();
    }
    transition
}

// test mock: mark each concealed assignment but the first as spent in the input map, by a
// transition the consignment does not carry
#[cfg(test)]
pub(crate) fn mock_spam_hidden_spends(psbt: &mut Psbt, transition: &Transition) {
    if MOCK_SPAM_HIDDEN_SPENDS.take().is_none() {
        return;
    }
    let Some(TypedAssigns::Fungible(assignments)) = transition.assignments.get(&OS_ASSET) else {
        panic!("transition has no fungible assignments");
    };
    let opid = transition.id();
    for (no, _) in assignments
        .iter()
        .enumerate()
        .filter(|(_, a)| matches!(a.seal, BuilderSeal::Concealed(_)))
        .skip(1)
    {
        psbt.set_rgb_contract_consumer(
            transition.contract_id,
            Opout::new(opid, OS_ASSET, no as u16),
            OpId::from([0xaa; 32]),
        )
        .unwrap();
    }
}

struct BeginOperationData {
    psbt: String,
    fascia: Vec<u8>,
    entropy: u64,
    batch_transfer_idx: Option<i32>,
}

enum PrepareTransferPsbtResult {
    Retry,
    Success(BeginOperationData),
}

impl AssignmentsCollection {
    fn add_fungible(&mut self, amt: u64) {
        self.fungible += amt;
    }

    fn add_non_fungible(&mut self) {
        self.non_fungible = true;
    }

    fn add_inflation(&mut self, amt: u64) {
        self.inflation += amt;
    }

    fn add_opout_state(&mut self, opout: &Opout, state: &AllocatedState) {
        match state {
            AllocatedState::Amount(amt) if opout.ty == OS_ASSET => {
                self.add_fungible(amt.as_u64());
            }
            AllocatedState::Amount(amt) if opout.ty == OS_INFLATION => {
                self.add_inflation(amt.as_u64());
            }
            AllocatedState::Data(_) => {
                self.add_non_fungible();
            }
            AllocatedState::Void if opout.ty == OS_LINK => {
                self.link = true;
            }
            AllocatedState::Void if opout.ty == OS_MINT => {
                self.mint += 1;
            }
            _ => {}
        }
    }

    fn opout_contributes(&self, opout: &Opout, state: &AllocatedState, needed: &Self) -> bool {
        match (state, opout.ty) {
            (AllocatedState::Amount(_), OS_ASSET) => {
                needed.fungible.saturating_sub(self.fungible) > 0
            }
            (AllocatedState::Amount(_), OS_INFLATION) => {
                needed.inflation.saturating_sub(self.inflation) > 0
            }
            (AllocatedState::Data(_), _) => needed.non_fungible && !self.non_fungible,
            (AllocatedState::Void, OS_LINK) => needed.link && !self.link,
            (AllocatedState::Void, OS_MINT) => needed.mint > self.mint,
            _ => false,
        }
    }

    fn change(&self, needed: &Self) -> Self {
        Self {
            fungible: self.fungible - needed.fungible,
            non_fungible: false,
            inflation: self.inflation - needed.inflation,
            link: false,
            mint: self.mint - needed.mint,
        }
    }

    fn enough(&self, needed: &Self) -> bool {
        if self.fungible < needed.fungible {
            return false;
        }
        if self.non_fungible != needed.non_fungible {
            return false;
        }
        if self.inflation < needed.inflation {
            return false;
        }
        if needed.link && !self.link {
            return false;
        }
        if self.mint < needed.mint {
            return false;
        }
        true
    }
}

/// The UTXOs selected as inputs of an operation, with the number and the total amount of the
/// allocations of each asset they hold. Spending them moves all of these allocations into the
/// bundle of the asset. A transition cannot spend more than `u64::MAX` of an asset.
#[derive(Clone, Debug, Default)]
struct SelectedInputs {
    outpoints: HashSet<Outpoint>,
    // asset ID -> (number of allocations, total amount)
    allocations: HashMap<String, (usize, u128)>,
}

impl SelectedInputs {
    /// Select the UTXO if the allocations it holds fit, and return whether it is selected. The
    /// allocations of each asset, added to the selected ones, must stay within `max_allocations`
    /// and an amount of `u64::MAX`. A UTXO that is already selected counts once.
    fn select(&mut self, unspent: &LocalUnspent, max_allocations: usize) -> bool {
        let outpoint = unspent.utxo.outpoint();
        if self.outpoints.contains(&outpoint) {
            return true;
        }
        // asset ID -> (number of allocations, total amount) that the UTXO holds or will receive
        let mut held: HashMap<&str, (usize, u128)> = HashMap::new();
        for allocation in unspent
            .rgb_allocations
            .iter()
            .filter(|a| a.incoming && !a.txo_spent && !a.status.failed() && a.asset_id.is_some())
        {
            let (num, amount) = held
                .entry(allocation.asset_id.as_deref().unwrap())
                .or_default();
            *num += 1;
            *amount += u128::from(allocation.assignment.main_amount());
        }
        let fits = held.iter().all(|(asset_id, (num, amount))| {
            let (selected_num, selected_amount) =
                self.allocations.get(*asset_id).copied().unwrap_or_default();
            selected_num + num <= max_allocations
                && selected_amount + amount <= u128::from(u64::MAX)
        });
        if !fits {
            return false;
        }
        for (asset_id, (num, amount)) in held {
            let (selected_num, selected_amount) =
                self.allocations.entry(asset_id.to_string()).or_default();
            *selected_num += num;
            *selected_amount += amount;
        }
        self.outpoints.insert(outpoint);
        true
    }
}

/// The allocation slots taken on a UTXO that receives a consignment, besides the ones of the
/// transfer it pays.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TakenSlots {
    /// allocations of the received asset, held or due
    asset: usize,
    /// amount of the received asset, held or due
    asset_amount: u128,
    /// allocations of any asset, held or due, including the received asset
    all: usize,
    /// other unpaid invoices, each due to receive an allocation of any asset
    invoices: usize,
    /// mint rights of the asset, held or due, and other unpaid invoices that request one
    mint_rights: usize,
}

/// The allocations of an asset a destination of the RGB change holds or is due to receive.
#[derive(Clone, Debug, Default)]
struct ChangeSlotAsset {
    /// Number of allocations, rights included.
    num: usize,
    /// Total amount held. It cannot go over `u64::MAX`. A `u128` so the sum cannot overflow.
    amount: u128,
    /// It holds a mint right, or an unpaid invoice on it requests one.
    mint_right: bool,
}

/// A destination of the RGB change of an operation, with the slots left on it.
#[derive(Clone, Debug)]
struct ChangeSlot {
    destination: ChangeDestination,
    /// Outpoint of a pre-existing UTXO, parsed once.
    outpoint: Option<OutPoint>,
    /// Allocations it can still receive.
    free: usize,
    /// Allocations of each asset it holds or is due to receive.
    assets: HashMap<String, ChangeSlotAsset>,
}

/// Place change allocations on the BTC change output first, then on existing UTXOs. Respect invoice
/// reservations, the allocation limits and the per-asset amount cap.
#[derive(Clone, Debug, Default)]
pub(crate) struct ChangeSlots {
    slots: Vec<ChangeSlot>,
    max_asset_allocations: usize,
    /// Assets whose unpaid mint-right invoices are already counted.
    mint_right_invoices: HashSet<String>,
}

impl ChangeSlots {
    /// Build the destinations: the BTC change output if `btc_change`, then `utxos` in order.
    /// Each holds at most `max_allocations` allocations and `max_asset_allocations` of each asset.
    pub(crate) fn new(
        btc_change: bool,
        utxos: &[LocalUnspent],
        max_allocations: usize,
        max_asset_allocations: usize,
    ) -> Self {
        let mut slots = vec![];
        if btc_change {
            slots.push(ChangeSlot {
                destination: ChangeDestination::BtcChange,
                outpoint: None,
                free: max_allocations,
                assets: HashMap::new(),
            });
        }
        for utxo in utxos {
            let held: Vec<&LocalRgbAllocation> = utxo
                .rgb_allocations
                .iter()
                .filter(|a| a.incoming && !a.txo_spent && !a.status.failed())
                .collect();
            let taken = held.len() + utxo.pending_blinded as usize;
            let free = max_allocations.saturating_sub(taken);
            if free == 0 {
                continue;
            }
            let mut assets: HashMap<String, ChangeSlotAsset> = HashMap::new();
            // allocations of a receive whose asset isn't known yet only count towards the total
            for allocation in held.iter().filter(|a| a.asset_id.is_some()) {
                let asset = assets
                    .entry(allocation.asset_id.clone().unwrap())
                    .or_default();
                asset.num += 1;
                asset.amount += u128::from(allocation.assignment.main_amount());
                asset.mint_right |= allocation.assignment == Assignment::MintRight;
            }
            slots.push(ChangeSlot {
                destination: ChangeDestination::Utxo(utxo.utxo.outpoint()),
                outpoint: Some(utxo.utxo.clone().into()),
                free,
                assets,
            });
        }
        Self {
            slots,
            max_asset_allocations,
            mint_right_invoices: HashSet::new(),
        }
    }

    /// Count the unpaid mint-right invoices of asset `asset_id` on `utxos`. These UTXOs cannot
    /// receive another mint right.
    pub(crate) fn add_mint_right_invoices(&mut self, asset_id: &str, utxos: &HashSet<Outpoint>) {
        for slot in &mut self.slots {
            if let ChangeDestination::Utxo(outpoint) = &slot.destination
                && utxos.contains(outpoint)
            {
                slot.assets
                    .entry(asset_id.to_string())
                    .or_default()
                    .mint_right = true;
            }
        }
    }

    /// Take the first destination with room for an allocation of `amount`, and whether it is a
    /// mint right, or return `None`. Return its existing outpoint, or `None` for the BTC change
    /// output.
    pub(crate) fn take(
        &mut self,
        asset_id: &str,
        amount: u128,
        mint_right: bool,
    ) -> Option<(ChangeDestination, Option<OutPoint>)> {
        let max_asset_allocations = self.max_asset_allocations;
        let slot = self.slots.iter_mut().find(|s| {
            let asset = s.assets.get(asset_id).cloned().unwrap_or_default();
            s.free > 0
                && asset.num < max_asset_allocations
                && asset.amount + amount <= u128::from(u64::MAX)
                && !(mint_right && asset.mint_right)
        })?;
        slot.free -= 1;
        let asset = slot.assets.entry(asset_id.to_string()).or_default();
        asset.num += 1;
        asset.amount += amount;
        asset.mint_right |= mint_right;
        Some((slot.destination.clone(), slot.outpoint))
    }
}

/// The result of a send operation
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "camel_case", serde(rename_all = "camelCase"))]
pub struct OperationResult {
    /// ID of the transaction
    pub txid: String,
    /// Batch transfer idx
    pub batch_transfer_idx: i32,
    /// Entropy used for the merkle tree construction operation
    pub entropy: u64,
}

/// The result of a burn begin operation.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "camel_case", serde(rename_all = "camelCase"))]
pub struct BurnBeginResult {
    /// PSBT to inspect and sign
    pub psbt: String,
    /// Batch transfer idx, None when `dry_run: true`
    pub batch_transfer_idx: Option<i32>,
    /// Operation details
    pub details: BurnDetails,
}

/// Details for burn operations.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "camel_case", serde(rename_all = "camelCase"))]
pub struct BurnDetails {
    /// Strict-encoded fascia, for inspection
    #[serde(serialize_with = "serialize_bytes")]
    pub fascia: Vec<u8>,
    /// Minimum confirmations for the operation
    pub min_confirmations: u8,
    /// Entropy used for the merkle tree construction operation
    pub entropy: u64,
    /// Hex-encoded 32-byte reason committed in the burn transition, if any
    pub burn_reason: Option<String>,
}

/// The result of a link begin operation.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "camel_case", serde(rename_all = "camelCase"))]
pub struct LinkBeginResult {
    /// PSBT to inspect and sign
    pub psbt: String,
    /// Batch transfer idx, None when `dry_run: true`
    pub batch_transfer_idx: Option<i32>,
    /// Operation details
    pub details: LinkDetails,
}

/// Details for link operations.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "camel_case", serde(rename_all = "camelCase"))]
pub struct LinkDetails {
    /// Strict-encoded fascia, for inspection
    #[serde(serialize_with = "serialize_bytes")]
    pub fascia: Vec<u8>,
    /// Minimum confirmations for the operation
    pub min_confirmations: u8,
    /// Entropy used for the merkle tree construction operation
    pub entropy: u64,
}

/// The result of an inflate begin operation.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "camel_case", serde(rename_all = "camelCase"))]
pub struct InflateBeginResult {
    /// PSBT to inspect and sign
    pub psbt: String,
    /// Batch transfer idx, None when `dry_run` is true
    pub batch_transfer_idx: Option<i32>,
    /// Operation details
    pub details: InflateDetails,
}

/// Details for inflate operations.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "camel_case", serde(rename_all = "camelCase"))]
pub struct InflateDetails {
    /// Strict-encoded fascia, for inspection
    #[serde(serialize_with = "serialize_bytes")]
    pub fascia: Vec<u8>,
    /// Minimum confirmations for the operation
    pub min_confirmations: u8,
    /// Entropy used for the merkle tree construction operation
    pub entropy: u64,
}

/// The result of a mint begin operation.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "camel_case", serde(rename_all = "camelCase"))]
pub struct MintBeginResult {
    /// PSBT to inspect and sign
    pub psbt: String,
    /// Batch transfer idx
    pub batch_transfer_idx: i32,
    /// Operation details
    pub details: MintDetails,
}

/// Details for mint operations.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "camel_case", serde(rename_all = "camelCase"))]
pub struct MintDetails {
    /// Strict-encoded fascia, for inspection
    #[serde(serialize_with = "serialize_bytes")]
    pub fascia: Vec<u8>,
    /// Minimum confirmations for the operation
    pub min_confirmations: u8,
    /// Entropy used for the merkle tree construction operation
    pub entropy: u64,
    /// ID of the mint operation
    pub opid: String,
}

/// The result of a send begin operation.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "camel_case", serde(rename_all = "camelCase"))]
pub struct SendBeginResult {
    /// PSBT to inspect and sign
    pub psbt: String,
    /// Batch transfer idx, None when `dry_run: true`
    pub batch_transfer_idx: Option<i32>,
    /// Operation details
    pub details: SendDetails,
}

/// Details for send operations.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "camel_case", serde(rename_all = "camelCase"))]
pub struct SendDetails {
    /// Strict-encoded fascia, for inspection
    #[serde(serialize_with = "serialize_bytes")]
    pub fascia: Vec<u8>,
    /// Minimum confirmations for the operation
    pub min_confirmations: u8,
    /// Entropy used for the merkle tree construction operation
    pub entropy: u64,
    /// Whether this is a donation transfer
    pub is_donation: bool,
}

/// The reject and allow opouts of each reject list fetched by an operation.
type RejectLists = HashMap<RejectListSource, RejectList>;

/// The outcome of [`Wallet::_resolve_claims`].
enum ClaimsResolution {
    /// The consignment has no claims to resolve
    NoClaims,
    /// No usable EVM RPC endpoint for the chain of the bridge: retry later
    Retry(Error),
    /// The claims were resolved, except the `unconfirmed` ones
    Resolved {
        evm_client: EvmClient,
        chain_id: u64,
        address: EvmAddress,
        unconfirmed: Vec<OpId>,
    },
}

impl TransferArtifacts {
    /// Whether the main transition of every asset transfer of these artifacts is accepted.
    fn is_operation(&self, is_main_transition: impl Fn(&TypeOfTransition) -> bool) -> bool {
        !self.asset_infos.is_empty()
            && self
                .asset_infos
                .values()
                .all(|t| is_main_transition(&t.main_transition))
    }
}

/// Request the ACKs of the operation of `transfer_ids` from the sender proxy (`ack.get`), signing
/// the request with the operation (sender) key.
async fn get_ack_signed(
    proxy_client: &ProxyClient,
    transfer_ids: &[String],
    sender_sk: &SigningKey,
) -> Result<JsonRpcResponse<GetAckResponse>, Error> {
    let timestamp = now().unix_timestamp().to_string();
    let digest = sha256_digest(get_ack_message(transfer_ids, &timestamp).as_bytes());
    let signature = hex::encode(sign_ed25519(sender_sk, &digest));
    proxy_client
        .get_ack(transfer_ids, &signature, &timestamp)
        .await
}

pub(crate) fn tx_inputs(tx: &BdkTransaction) -> Vec<Outpoint> {
    tx.input.iter().map(|i| i.previous_output.into()).collect()
}

fn decode_signed_tx(tx_bytes: &[u8]) -> Result<BdkTransaction, Error> {
    bdk_wallet::bitcoin::consensus::encode::deserialize(tx_bytes).map_err(|e| Error::Internal {
        details: format!("invalid signed TX: {e}"),
    })
}

/// The mint transition of the contract in the fascia.
fn mint_opid(fascia: &Fascia, contract_id: ContractId) -> Option<OpId> {
    fascia
        .bundles()
        .get(&contract_id)?
        .known_transitions
        .iter()
        .find(|kt| kt.transition.transition_type == TS_MINT)
        .map(|kt| kt.opid)
}

/// The mint of `paying_bundle` that creates an allocation of `receiving_ops`, if any.
pub(crate) fn paying_mint_opid(
    asset_schema: AssetSchema,
    paying_bundle: &WitnessBundle,
    receiving_ops: impl IntoIterator<Item = OpId>,
) -> Option<OpId> {
    if !asset_schema.supports_mint() {
        return None;
    }
    let receiving_ops: HashSet<OpId> = receiving_ops.into_iter().collect();
    paying_bundle
        .bundle
        .known_transitions
        .iter()
        .find(|kt| kt.transition.transition_type == TS_MINT && receiving_ops.contains(&kt.opid))
        .map(|kt| kt.opid)
}

/// Prefetch the SPV proof headers. Prefetch the status of each witness without a valid proof,
/// except `skip`. Keep each failed lookup for the validator to report.
pub(crate) async fn prefetch_proven(
    indexer: &Indexer,
    chain_net: ChainNet,
    candidates: impl IntoIterator<Item = (RgbTxid, Option<SpvProof>)>,
    skip: Option<RgbTxid>,
) -> Result<PreFetchResolver, Error> {
    let layer1 = chain_net.layer1();
    let mut cache = HashMap::new();
    let mut headers = HashMap::new();
    let mut tx_errors = HashMap::new();
    let mut header_errors = HashMap::new();
    for (id, proof) in candidates {
        if let Some(proof) = proof {
            let height = proof.block_height;
            if !headers.contains_key(&height) && !header_errors.contains_key(&height) {
                match indexer.get_block_header(height).await {
                    Ok(header) => {
                        headers.insert(height, header);
                    }
                    Err(Error::Aborted) => return Err(Error::Aborted),
                    Err(e) => {
                        header_errors.insert(
                            height,
                            WitnessResolverError::ResolverIssue(None, e.to_string()),
                        );
                    }
                }
            }
            // the validator reports a failed header lookup and does not fetch the TX
            if header_errors.contains_key(&height) {
                continue;
            }
            if matches!(
                proof.verified_pos(id, &headers[&height], layer1),
                Ok(Some(_))
            ) {
                continue;
            }
        }
        if Some(id) == skip {
            continue;
        }
        match witness_status(indexer, id).await? {
            Ok(status) => {
                cache.insert(id, status);
            }
            Err(e) => {
                tx_errors.insert(id, e);
            }
        }
    }
    Ok(PreFetchResolver::new(cache, chain_net)
        .with_headers(headers)
        .with_lookup_errors(tx_errors, header_errors))
}

/// The status of a witness, as rgb-ops' esplora resolver reports it.
async fn witness_status(
    indexer: &Indexer,
    id: RgbTxid,
) -> Result<Result<WitnessStatus, WitnessResolverError>, Error> {
    let (tx, height, time) = match indexer.get_tx_with_status(&id).await {
        Ok(Some(found)) => found,
        Ok(None) => return Ok(Ok(WitnessStatus::Unresolved)),
        Err(Error::Aborted) => return Err(Error::Aborted),
        Err(e) => {
            return Ok(Err(WitnessResolverError::ResolverIssue(
                Some(id),
                e.to_string(),
            )));
        }
    };
    let ord = match height.zip(time) {
        None => WitnessOrd::Tentative,
        Some((h, t)) => match NonZeroU32::new(h).and_then(|h| WitnessPos::bitcoin(h, t as i64)) {
            Some(pos) => WitnessOrd::Mined(pos),
            None => return Ok(Err(WitnessResolverError::InvalidResolverData)),
        },
    };
    Ok(Ok(WitnessStatus::Resolved(tx, ord)))
}

/// Whether a received assignment has the type of the requested one and an amount the policy
/// accepts. A requested amount of zero accepts any amount.
fn received_matches_requested(
    requested: &Assignment,
    receive_amount_policy: ReceiveAmountPolicy,
    received: &Assignment,
) -> bool {
    if std::mem::discriminant(received) != std::mem::discriminant(requested) {
        return false;
    }
    let Some(requested_amt) = requested.requested_amount() else {
        return true;
    };
    match receive_amount_policy {
        ReceiveAmountPolicy::Whatever => true,
        ReceiveAmountPolicy::Exact => received.amount() == Some(requested_amt),
        ReceiveAmountPolicy::AtLeast => received.amount().is_some_and(|a| a >= requested_amt),
    }
}

/// Whether a receive lookup failed for a transport or protocol reason.
fn proxy_lookup_failed(e: &Error) -> bool {
    matches!(
        e,
        Error::ProxyHttpError { .. }
            | Error::ProxyInvalidResponse { .. }
            | Error::ProxyJsonRpcError { .. }
            | Error::ProxyTimeout { .. }
            | Error::ProxyUnreachable { .. }
    )
}

/// The fee error of a broadcast that the indexer refused.
fn broadcast_fee_error(e: &esplora_client::Error, txid: &str) -> Option<Error> {
    let esplora_client::Error::HttpResponse { message: msg, .. } = e else {
        return None;
    };
    if msg.contains("min relay fee not met") {
        Some(Error::MinFeeNotMet {
            txid: txid.to_string(),
        })
    } else if msg.contains("Fee exceeds maximum configured") {
        Some(Error::MaxFeeExceeded {
            txid: txid.to_string(),
        })
    } else {
        None
    }
}

/// List the transfers to an invoice on a recipient proxy (`transfer.list`), signing the request
/// with the recipient key.
async fn list_invoice_transfers(
    proxy_url: &str,
    invoice_id: &str,
    recipient_seed: &[u8],
) -> Result<JsonRpcResponse<HashMap<String, ProxyTransferState>>, Error> {
    let seed: [u8; 32] = recipient_seed.try_into().map_err(|_| Error::Internal {
        details: s!("invalid recipient secret key"),
    })?;
    let sk = ed25519_from_seed(&seed);
    let timestamp = now().unix_timestamp().to_string();
    let digest = sha256_digest(list_transfers_message(invoice_id, &timestamp).as_bytes());
    let signature = hex::encode(sign_ed25519(&sk, &digest));
    ProxyClient::new(proxy_url)?
        .list_transfers(invoice_id, &signature, &timestamp)
        .await
}

/// Whether the sender proxy knows the operation of `transfer_ids`, registered with the operation
/// (sender) key, i.e. whether an earlier `ack.prepare` for it succeeded.
async fn sender_proxy_knows_operation(
    proxy_client: &ProxyClient,
    transfer_ids: &[String],
    sender_sk: &SigningKey,
) -> Result<bool, Error> {
    match get_ack_signed(proxy_client, transfer_ids, sender_sk)
        .await?
        .error
    {
        None => Ok(true),
        Some(err) => match map_proxy_error(err) {
            Error::OperationNotFound => Ok(false),
            e => Err(e),
        },
    }
}

/// Revoke the signed TXs of `transfer_ids` with `ack.clean`, signed with the sender key.
async fn clean_ack_signed(
    proxy_client: &ProxyClient,
    transfer_ids: &[String],
    sender_sk: &SigningKey,
) -> Result<CleanAckOutcome, Error> {
    let mut transfer_ids = transfer_ids.to_vec();
    transfer_ids.sort();
    let digest = sha256_digest(transfer_ids.concat().as_bytes());
    let sig = hex::encode(sign_ed25519(sender_sk, &digest));
    let res = proxy_client.clean_ack(&transfer_ids, &sig).await?;
    clean_ack_outcome(res.error)
}

/// Interpret the sender proxy's response to `ack.clean`, requested before deliberately failing
/// an outgoing operation.
///
/// Any proxy response other than the ones mapped to a [`CleanAckOutcome`] cannot be unambiguously
/// interpreted safely and is surfaced as an error.
fn clean_ack_outcome(error: Option<JsonRpcError>) -> Result<CleanAckOutcome, Error> {
    match error {
        None => Ok(CleanAckOutcome::Revoked),
        Some(err) => match map_proxy_error(err) {
            Error::ProxyTxAlreadyReleased => Ok(CleanAckOutcome::Released),
            Error::OperationNotFound => Ok(CleanAckOutcome::Unknown),
            e => Err(e),
        },
    }
}

/// Whether the expiration of an outgoing operation has passed on the local clock by more than the
/// clock skew margin, so it has passed on the sender proxy's clock as well and the proxy can no
/// longer release the signed TX, whatever it knows about the operation.
fn expired_beyond_skew_margin(batch_transfer: &DbBatchTransfer) -> bool {
    batch_transfer.is_expired_with_margin(now().unix_timestamp(), PROXY_CLOCK_SKEW_MARGIN_SECS)
}

/// Whether the broadcast deadline of an outgoing operation (its expiration plus the sender proxy
/// retention grace, or just its expiration if unknown) has passed on the local clock by more than
/// the clock skew margin, so the sender proxy can no longer hand out the signed TX, not even to
/// recipients that already obtained it, and recipients stopped broadcasting it.
fn broadcast_deadline_passed_beyond_skew_margin(batch_transfer: &DbBatchTransfer) -> bool {
    batch_transfer
        .broadcast_deadline
        .or(batch_transfer.expiration)
        .is_some_and(|deadline| {
            deadline.saturating_add(i64::from(PROXY_CLOCK_SKEW_MARGIN_SECS))
                < now().unix_timestamp()
        })
}

/// Whether the broadcast deadline of an incoming transfer plus the confirmation margin has passed,
/// after which a transfer whose TX is not confirmed is failed. A transfer with no known broadcast
/// deadline is never considered past it.
fn confirmation_deadline_passed(batch_transfer: &DbBatchTransfer) -> bool {
    batch_transfer.broadcast_deadline.is_some_and(|deadline| {
        deadline.saturating_add(i64::from(CONFIRMATION_MARGIN_SECS)) < now().unix_timestamp()
    })
}

/// Whether an incoming transfer is expired, so it can be failed: a transfer waiting for the
/// broadcast of a TX the sender proxy may still release to it (it has a broadcast deadline) only
/// once past the broadcast deadline plus the confirmation margin, a blind receive reserved on
/// proxies (it has a retention deadline) still waiting for the counterparty only once the invoice
/// expiration has passed on the proxies' clocks too, any other once past the invoice expiration.
fn incoming_expired(batch_transfer: &DbBatchTransfer, now: i64) -> bool {
    if batch_transfer.status == TransferStatus::WaitingBroadcast
        && batch_transfer.broadcast_deadline.is_some()
    {
        return confirmation_deadline_passed(batch_transfer);
    }
    if batch_transfer.status == TransferStatus::WaitingCounterparty
        && batch_transfer.retention_deadline.is_some()
    {
        return batch_transfer.is_expired_with_margin(now, PROXY_CLOCK_SKEW_MARGIN_SECS);
    }
    batch_transfer.is_expired(now)
}

/// The retention grace advertised by a sender proxy (`retention_grace_secs`), i.e. how long
/// after an operation expiration it keeps a released signed TX available to the recipients. A
/// proxy not advertising it is considered to grant none.
async fn sender_proxy_retention_grace(proxy_url: &str) -> Result<u32, Error> {
    let res = ProxyClient::new(proxy_url)?.get_info().await?;
    if let Some(err) = res.error {
        return Err(map_proxy_error(err));
    }
    let info = res.result.ok_or_else(|| Error::Proxy {
        details: s!("missing server.info result"),
    })?;
    Ok(crate::utils::proxy_retention_grace(&info))
}

/// The broadcast deadline from the expires_at of ack.post and the sender proxy retention grace.
/// It is None when the expiration is missing, unparsable, before now or after the invoice
/// expiration, or when there is no invoice expiration.
fn broadcast_deadline(
    expires_at: Option<&str>,
    retention_grace: u32,
    invoice_expiration: Option<i64>,
) -> Option<i64> {
    let expiration = expires_at.and_then(|exp| exp.parse::<i64>().ok())?;
    let invoice_expiration = invoice_expiration?;
    if expiration < now().unix_timestamp() || expiration > invoice_expiration {
        return None;
    }
    Some(expiration.saturating_add(i64::from(retention_grace)))
}

/// Interpret an error returned by the sender proxy to `ack.get`, requested while waiting for the
/// recipients' ACKs.
///
/// The only error with a safe interpretation is the proxy no longer knowing the operation (e.g.
/// it dropped its data): the ACKs cannot be retrieved anymore, so the caller falls back to
/// checking whether the TX was broadcast. That case returns `Ok(())`. Any other proxy response
/// cannot be unambiguously interpreted safely and is surfaced as an error.
///
/// An invalid content signature is not a valid answer to `ack.get`, which carries no content, so
/// it's surfaced as a generic proxy error: [`Error::InvalidContentSignature`] is only returned
/// for a batch settled as untrusted (see `settle_untrusted_batch`), which is what denying its
/// fail relies upon.
fn check_get_ack_error(err: JsonRpcError) -> Result<(), Error> {
    let details = err.details();
    match map_proxy_error(err) {
        Error::OperationNotFound => Ok(()),
        Error::InvalidContentSignature => Err(Error::Proxy { details }),
        e => Err(e),
    }
}

/// The sender proxy's response to `ack.clean`, requested before failing an outgoing operation.
#[derive(Debug)]
pub(crate) enum CleanAckOutcome {
    /// the signed TXs were revoked: nothing can be released anymore
    Revoked,
    /// the TX was already released to a recipient, who may still broadcast it
    Released,
    /// the proxy doesn't know the operation: it was never registered (send_end not completed),
    /// or the proxy lost it, in which case whether the TX was released cannot be known
    Unknown,
}

pub(crate) enum TryFailBatchTransferOutcome {
    Failed,
    Refreshed,
    /// the transfer was not failed: the released signed TX could not be revoked (ack.clean
    /// denied), or the sender proxy no longer knows the operation and it has not expired yet
    Denied,
}

/// The state a transfer's refresh changes, to restore when it fails.
struct TransferSavepoint {
    database: RgbLibDb,
    stock: Option<MemRgbStore>,
    releases: usize,
}

/// A proxy release that waits for a save of the state that holds it.
pub(crate) struct PendingRelease {
    proxy_url: String,
    transfer_id: String,
    recipient_seed: Vec<u8>,
    delete: bool,
}

/// Proxy context needed to receive (and decrypt) a consignment via a proxy server.
#[derive(Clone)]
pub(crate) struct ProxyReceiveData {
    /// endpoint the consignment was downloaded from
    pub(crate) proxy_url: String,
    /// ID of the transfer on the proxies
    pub(crate) transfer_id: String,
    /// sender's proxy endpoint (HTTP URL), where the ACK is posted
    pub(crate) sender_proxy: String,
    /// sender's Ed25519 public key (hex), used to derive the shared secret for decryption
    pub(crate) sender_pubkey: String,
    /// hash of the (plaintext) consignment, signed into the ACK and used for blob verification
    pub(crate) consignment_hash: String,
    /// recipient's encryption preference for this operation
    pub(crate) recipient_encryption: Encryption,
    /// whether the operation is a batch (multiple recipients)
    pub(crate) batch: bool,
}

/// A watched witness receive script.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct WatchedWitnessScript {
    /// whether a receive that it pays is pending
    pub(crate) pending: bool,
    /// whether more than one transfer can pay it (reusable invoice or reused address)
    pub(crate) shared: bool,
}

/// The assignments of a type an operation moves with a transition of the type's default type,
/// beside its main transition (see [`add_or_side_output`]).
#[derive(Default)]
struct SideTransfer {
    inputs: Vec<(Opout, AllocatedState)>,
    outputs: Vec<(BuilderSeal<GraphSeal>, AllocatedState)>,
    /// Set when the main transition can't assign this type but still spends it (a burn), and there
    /// is change: the output of this transition that the main transition then spends, as its seal
    /// and amount. The other outputs are the change.
    split: Option<(GraphSeal, u64)>,
}

/// The amount of `state`, 0 for a state that isn't an amount.
fn state_amount(state: &AllocatedState) -> u64 {
    match state {
        AllocatedState::Amount(amt) => amt.as_u64(),
        _ => 0,
    }
}

/// The number of transitions that take `inputs` inputs, at most `max_inputs` each. Each takes one
/// output and the last takes the rest. Return `None` when there are too few of the `outputs`.
fn side_transition_chunks(inputs: usize, outputs: usize, max_inputs: usize) -> Option<usize> {
    let chunks = inputs.div_ceil(max_inputs).max(1);
    (outputs >= chunks).then_some(chunks)
}

/// Assign `state` of type `ty` to `seal` through the main transition when it can assign the type
/// (and set `main_used`), otherwise through `side_transfers`.
fn add_or_side_output(
    builder: TransitionBuilder,
    main_assignment_types: &HashSet<AssignmentType>,
    main_used: &mut bool,
    side_transfers: &mut BTreeMap<AssignmentType, SideTransfer>,
    ty: AssignmentType,
    seal: BuilderSeal<GraphSeal>,
    state: AllocatedState,
) -> Result<TransitionBuilder, Error> {
    if main_assignment_types.contains(&ty) {
        *main_used = true;
        return Ok(builder.add_owned_state_raw(ty, seal, state)?);
    }
    side_transfers
        .entry(ty)
        .or_default()
        .outputs
        .push((seal, state));
    Ok(builder)
}

/// A destination at which a consignment pays this recipient, see `find_payments`.
pub(crate) struct ConsignmentPayment<'c> {
    pub(crate) bundle: &'c WitnessBundle,
    /// for witness receives, the vout of the bundle witness TX being paid
    pub(crate) vout: Option<u32>,
    pub(crate) receiving: HashMap<Opout, Assignment>,
}

pub(crate) enum ReceiveMatcher {
    Blind(SecretSeal),
    /// the script paid and the blinding of the seal, derived from the keys of both parties.
    /// `None` (out-of-band) accepts any blinding.
    Witness(ScriptBuf, Option<u64>),
}

/// How a receive gets its consignment.
pub(crate) enum ReceiveMode<'a> {
    Proxy(&'a ProxyReceiveData),
    /// The consignment and its media come from the user.
    OutOfBand {
        media: &'a [Vec<u8>],
    },
}

impl DbTransfer {
    pub(crate) fn receive_matcher(&self, blinding: Option<u64>) -> Result<ReceiveMatcher, Error> {
        let recipient_id = self
            .recipient_id
            .clone()
            .expect("transfer should have a recipient ID");
        match self
            .recipient_type
            .as_ref()
            .expect("transfer should have a recipient type")
        {
            RecipientTypeFull::Blind { .. } => {
                let beneficiary = XChainNet::<Beneficiary>::from_str(&recipient_id)
                    .expect("saved recipient ID is invalid");
                match beneficiary.into_inner() {
                    Beneficiary::BlindedSeal(secret_seal) => Ok(ReceiveMatcher::Blind(secret_seal)),
                    _ => unreachable!("beneficiary is blinded"),
                }
            }
            RecipientTypeFull::Witness { .. } => {
                let script_pubkey = script_buf_from_recipient_id(recipient_id)?
                    .expect("witness recipient ID should yield a script");
                Ok(ReceiveMatcher::Witness(script_pubkey, blinding))
            }
        }
    }
}

pub(crate) enum Indexer {
    EsploraAsync(Box<esplora_client::AsyncClient<crate::utils::WasmSleeper>>),
}

impl Indexer {
    pub(crate) async fn block_hash(&self, height: usize) -> Result<String, IndexerError> {
        crate::abort::race(async move {
            Ok(match self {
                Indexer::EsploraAsync(client) => {
                    let hash = client.get_block_hash(height as u32).await?;
                    hash.to_string()
                }
            })
        })
        .await
    }

    pub(crate) async fn broadcast(&self, tx: &BdkTransaction) -> Result<(), esplora_client::Error> {
        match self {
            Indexer::EsploraAsync(client) => client.broadcast(tx).await,
        }
    }

    pub(crate) async fn fee_estimation(&self, blocks: u16) -> Result<f64, Error> {
        crate::abort::race(async move {
            Ok(match self {
                Indexer::EsploraAsync(client) => {
                    let estimate_map = client
                        .get_fee_estimates()
                        .await
                        .map_err(IndexerError::from)?; // in sat/vB
                    if estimate_map.is_empty() {
                        return Err(Error::CannotEstimateFees);
                    }
                    // map needs to be sorted for interpolation to work
                    let estimate_map = BTreeMap::from_iter(estimate_map);
                    match estimate_map.get(&blocks) {
                        Some(estimate) => *estimate,
                        None => {
                            // find the two closest keys
                            let mut lower_key = None;
                            let mut upper_key = None;
                            for k in estimate_map.keys() {
                                match k.cmp(&blocks) {
                                    Ordering::Less => {
                                        lower_key = Some(k);
                                    }
                                    Ordering::Greater => {
                                        upper_key = Some(k);
                                        break;
                                    }
                                    _ => unreachable!("already handled"),
                                }
                            }
                            // use linear interpolation formula
                            match (lower_key, upper_key) {
                                (Some(x1), Some(x2)) => {
                                    let y1 = estimate_map[x1];
                                    let y2 = estimate_map[x2];
                                    y1 + (blocks as f64 - *x1 as f64) / (*x2 as f64 - *x1 as f64)
                                        * (y2 - y1)
                                }
                                _ => {
                                    return Err(Error::Internal {
                                        details: s!(
                                            "esplora map doesn't contain the expected keys"
                                        ),
                                    });
                                }
                            }
                        }
                    }
                }
            })
        })
        .await
    }

    pub(crate) async fn full_scan<K: Ord + Clone + Send, R: Into<FullScanRequest<K>> + Send>(
        &self,
        request: R,
    ) -> Result<FullScanResponse<K>, IndexerError> {
        crate::abort::race(async move {
            match self {
                Indexer::EsploraAsync(client) => {
                    use bdk_esplora::EsploraAsyncExt;
                    client
                        .full_scan(request, INDEXER_STOP_GAP, INDEXER_PARALLEL_REQUESTS)
                        .await
                        .map_err(|e| IndexerError::EsploraAsync(e.to_string()))
                }
            }
        })
        .await
    }

    pub(crate) async fn get_tx_confirmations(&self, txid: &str) -> Result<Option<u64>, Error> {
        crate::abort::race(async move {
            Ok(match self {
                Indexer::EsploraAsync(client) => {
                    let txid = Txid::from_str(txid).unwrap();
                    let tx_status = client
                        .get_tx_status(&txid)
                        .await
                        .map_err(IndexerError::from)?;
                    if let Some(tx_height) = tx_status.block_height {
                        let height = client.get_height().await.map_err(IndexerError::from)?;
                        // a TX height above the tip means an inconsistent indexer
                        let blocks_since = height.checked_sub(tx_height).ok_or_else(|| {
                        Error::Indexer {
                            details: s!(
                                "indexer reported a transaction height greater than the chain tip"
                            ),
                        }
                    })?;
                        Some(u64::from(blocks_since) + 1)
                    } else if client
                        .get_tx(&txid)
                        .await
                        .map_err(IndexerError::from)?
                        .is_none()
                    {
                        None
                    } else {
                        Some(0)
                    }
                }
            })
        })
        .await
    }

    /// Whether a confirmed TX spends the output at `outpoint`.
    pub(crate) async fn output_spent_on_chain(
        &self,
        outpoint: &BdkOutPoint,
    ) -> Result<bool, Error> {
        crate::abort::race(async move {
            Ok(match self {
                Indexer::EsploraAsync(client) => client
                    .get_output_status(&outpoint.txid, u64::from(outpoint.vout))
                    .await
                    .map_err(IndexerError::from)?
                    .is_some_and(|s| s.spent && s.status.is_some_and(|ts| ts.confirmed)),
            })
        })
        .await
    }

    pub(crate) async fn get_latest_block_height(&self) -> Result<u32, Error> {
        crate::abort::race(async move {
            Ok(match self {
                Indexer::EsploraAsync(client) => {
                    client.get_height().await.map_err(IndexerError::from)?
                }
            })
        })
        .await
    }

    /// The height of a mined TX, `None` if it is unknown or not mined, as rgb-lib's resolver.
    pub(crate) async fn get_tx_height(&self, txid: &str) -> Result<Option<u32>, Error> {
        let txid = Txid::from_str(txid).map_err(|_| Error::InvalidTxid)?;
        let tx = self.get_tx_with_status(&txid).await.map_err(|e| match e {
            Error::Aborted => Error::Aborted,
            e => Error::Network {
                details: e.to_string(),
            },
        })?;
        let Some((_, Some(height), Some(time))) = tx else {
            return Ok(None);
        };
        NonZeroU32::new(height)
            .and_then(|h| WitnessPos::bitcoin(h, time as i64))
            .map(|pos| Some(pos.height().get()))
            .ok_or_else(|| Error::Network {
                details: WitnessResolverError::InvalidResolverData.to_string(),
            })
    }

    pub(crate) async fn get_tx_with_status(
        &self,
        txid: &Txid,
    ) -> Result<Option<(BdkTransaction, Option<u32>, Option<u64>)>, Error> {
        crate::abort::race(async move {
            Ok(match self {
                Indexer::EsploraAsync(client) => {
                    let tx = client.get_tx(txid).await.map_err(IndexerError::from)?;
                    if let Some(tx) = tx {
                        let status = client
                            .get_tx_status(txid)
                            .await
                            .map_err(IndexerError::from)?;
                        Some((tx, status.block_height, status.block_time))
                    } else {
                        None
                    }
                }
            })
        })
        .await
    }

    pub(crate) async fn get_block_header(&self, height: NonZeroU32) -> Result<BlockHeader, Error> {
        crate::abort::race(async move {
            Ok(match self {
                Indexer::EsploraAsync(client) => {
                    let hash = client
                        .get_block_hash(height.get())
                        .await
                        .map_err(IndexerError::from)?;
                    client
                        .get_header_by_hash(&hash)
                        .await
                        .map_err(IndexerError::from)?
                }
            })
        })
        .await
    }

    pub(crate) async fn get_merkle_proof(
        &self,
        txid: &Txid,
    ) -> Result<Option<esplora_client::MerkleProof>, IndexerError> {
        crate::abort::race(async move {
            Ok(match self {
                Indexer::EsploraAsync(client) => client.get_merkle_proof(txid).await?,
            })
        })
        .await
    }

    pub(crate) async fn get_spv_proof(&self, txid: &Txid) -> Result<Option<SpvProof>, Error> {
        Ok(self
            .get_merkle_proof(txid)
            .await?
            .and_then(spv_proof_from_esplora))
    }

    pub(crate) fn populate_tx_cache(
        &self,
        #[allow(unused)] bdk_wallet: &PersistedWallet<super::offline::BdkPersister>,
    ) {
        match self {
            Indexer::EsploraAsync(_) => {}
        }
    }

    pub(crate) async fn sync<I: 'static + Send>(
        &self,
        request: impl Into<SyncRequest<I>> + Send,
    ) -> Result<SyncResponse, IndexerError> {
        crate::abort::race(async move {
            match self {
                Indexer::EsploraAsync(client) => {
                    use bdk_esplora::EsploraAsyncExt;
                    client
                        .sync(request, INDEXER_PARALLEL_REQUESTS)
                        .await
                        .map_err(|e| IndexerError::EsploraAsync(e.to_string()))
                }
            }
        })
        .await
    }
}

/// Which keychain contributes SPKs to the sync request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SyncKeychain {
    /// Sync the colored keychain
    Colored,
    /// Sync the vanilla keychain
    Vanilla {
        /// Number of addresses preceding the lookback anchor (last used or, if none, last
        /// revealed) to scan
        lookback: u32,
    },
}

/// Strategy used to build the indexer sync request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SyncStrategy {
    /// BIP44 stop-gap full scan
    FullScan,
    /// Sync all revealed SPKs
    FullSync,
    /// Sync only SPKs we strictly need to observe:
    /// - colored: SPKs used in pending transfers or unconfirmed transactions
    /// - vanilla: a tail of recently revealed SPKs
    FastSync,
}

/// Options driving a single sync invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncOptions {
    /// Which keychain to sync
    pub keychain: SyncKeychain,
    /// Sync strategy
    pub strategy: SyncStrategy,
}

/// Options for the [`Wallet::go_online`] method.
#[derive(Clone, Deserialize, Serialize)]
#[cfg_attr(feature = "camel_case", serde(rename_all = "camelCase"))]
pub struct OnlineOptions {
    /// Indexer the wallet should use
    pub indexer_config: IndexerConfig,
    /// Whether to skip the consistency check when going online.
    ///
    /// When false, going online checks that each asset in the database is in the RGB stock. Then it
    /// runs a full scan. Each output that the database holds as unspent must be unspent after the
    /// scan, unless it is an input of an outgoing transfer that waits for the counterparty. Each
    /// media file in the database must be in the wallet. A mismatch returns
    /// [`Error::Inconsistency`].
    pub skip_consistency_check: bool,
    /// Number of addresses before the last used (or last revealed if none) address to sync when
    /// doing an automatic FastSync for the vanilla keychain
    pub vanilla_sync_lookback: u32,
    /// Seconds after a witness receive fails during which the wallet keeps its script.
    /// A payment to the script in that time becomes an ordinary UTXO.
    /// 0 drops the script at the next sync after the fail.
    pub failed_witness_receive_grace_secs: u32,
    /// Keys that sign calls to proxies that require authentication.
    ///
    /// Maps a transport endpoint (e.g. `rpc://host/json-rpc`) to a hex-encoded 32-byte Ed25519 seed.
    /// The keys stay in memory. Going online again replaces them.
    /// `refresh` uses these keys, so keep a correct key for every endpoint a pending transfer needs.
    pub proxy_auth_keys: HashMap<String, String>,
    /// EVM chains to be used for mint operations on bridged assets, by their EIP-155 chain ID.
    ///
    /// Minting a bridged asset, or receiving a mint of it, needs its chain here. Else
    /// [`Error::NoEvmRpcUrl`] is returned. Going online checks that each endpoint is on its chain
    /// and serves the latest finalized block and the contract state at it. Else
    /// [`Error::InvalidEvmRpcUrl`] is returned. It also checks the mint lock blocks of each chain
    /// ([`Error::InvalidEvmChain`]).
    ///
    /// Only used when the wallet supports the [`AssetSchema::Bfa`] schema.
    pub evm_chains: HashMap<u64, EvmChain>,
}

impl std::fmt::Debug for OnlineOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OnlineOptions")
            .field("indexer_config", &self.indexer_config)
            .field("skip_consistency_check", &self.skip_consistency_check)
            .field("vanilla_sync_lookback", &self.vanilla_sync_lookback)
            .field(
                "failed_witness_receive_grace_secs",
                &self.failed_witness_receive_grace_secs,
            )
            .field("proxy_auth_keys", &self.proxy_auth_keys.keys())
            .field("evm_chains", &self.evm_chains)
            .finish()
    }
}

/// An EVM chain mint operations use, see [`OnlineOptions::evm_chains`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "camel_case", serde(rename_all = "camelCase"))]
pub struct EvmChain {
    /// URL of the EVM JSON-RPC endpoint connected to the chain.
    ///
    /// The wallet trusts this endpoint to report locks and reject lists faithfully. A false
    /// report makes it refuse a valid mint or accept an invalid one. Use an endpoint you trust.
    pub rpc_url: String,
    /// Minimum number of blocks after the latest block that the `before_block` of a mint must be
    /// (see [`Wallet::mint_begin`]). It leaves time for the lock. Received mints skip this check.
    ///
    /// A value below 2 acts as 2. It must be at most
    /// [`max_mint_lock_blocks`](EvmChain::max_mint_lock_blocks), else going online fails with
    /// [`Error::InvalidEvmChain`].
    pub min_mint_lock_blocks: u64,
    /// Maximum number of blocks after the latest block that the `before_block` of a mint can be.
    ///
    /// A received mint further than this is refused, unless its lock is already recorded. Minting
    /// refuses it too (see [`Wallet::mint_begin`]). A value below 2 refuses every mint.
    pub max_mint_lock_blocks: u64,
}

pub(crate) async fn connect_indexer(
    indexer: Option<Indexer>,
    bitcoin_network: BitcoinNetwork,
    invalid: &str,
) -> Result<Indexer, Error> {
    let indexer = indexer.ok_or_else(|| Error::InvalidIndexer {
        details: s!("failed to build esplora async client"),
    })?;
    let genesis_hash = indexer
        .block_hash(0)
        .await
        .map_err(|_| Error::InvalidIndexer {
            details: invalid.to_string(),
        })?;
    crate::utils::check_indexer_network(bitcoin_network, &genesis_hash)?;
    Ok(indexer)
}

/// Return the indexer protocol for the provided URL.
/// An error is raised if the provided indexer URL is invalid or if the service is for the wrong
/// network or doesn't have the required functionality.
///
/// The URL is checked as an esplora server.
pub async fn check_indexer_url(
    indexer_url: &str,
    bitcoin_network: BitcoinNetwork,
) -> Result<IndexerProtocol, Error> {
    let indexer_config = IndexerConfig::Esplora {
        url: indexer_url.to_string(),
    };
    #[cfg(target_arch = "wasm32")]
    let _hold = crate::utils::NoStoreHold::new(indexer_url);
    connect_indexer(
        crate::utils::esplora_indexer(indexer_url),
        bitcoin_network,
        "not a valid electrum nor esplora server",
    )
    .await?;
    Ok(indexer_config.protocol())
}

/// Parse and validate the [`OnlineOptions::proxy_auth_keys`], keying them by proxy URL.
fn parse_proxy_auth_keys(
    proxy_auth_keys: &HashMap<String, String>,
) -> Result<HashMap<String, [u8; 32]>, Error> {
    let mut keys = HashMap::new();
    for (endpoint, seed) in proxy_auth_keys {
        let proxy_url = TransportEndpoint::new(endpoint.clone())?.endpoint;
        let seed: [u8; 32] = hex::decode(seed)
            .ok()
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or_else(|| Error::InvalidProxyAuthKey {
                details: format!(
                    "expected a hex-encoded 32-byte Ed25519 seed for endpoint {endpoint}"
                ),
            })?;
        if keys.insert(proxy_url.clone(), seed).is_some() {
            return Err(Error::DuplicateProxyAuthKey {
                details: format!(
                    "endpoint {endpoint} resolves to a proxy URL ({proxy_url}) already covered by another entry"
                ),
            });
        }
    }
    Ok(keys)
}

pub(crate) struct OnlineData {
    pub(crate) id: u64,
    pub(crate) indexer_config: IndexerConfig,
    indexer: Indexer,
    pub(crate) proxy_auth_keys: HashMap<String, [u8; 32]>,
    pub(crate) failed_witness_receive_grace_secs: u32,
    // EVM chains by chain ID, checked when going online
    evm_chains: HashMap<u64, EvmChain>,
    pub(crate) vanilla_sync_lookback: u32,
}

impl OnlineData {
    /// Signature authenticating a call to the proxy at `proxy_url`, if a key has been configured
    /// for it. The proxy verifies the Ed25519 signature of the SHA-256 digest of `message` against
    /// its configured pubkeys.
    pub(crate) fn proxy_auth_signature(&self, proxy_url: &str, message: &str) -> Option<String> {
        self.proxy_auth_keys.get(proxy_url).map(|seed| {
            let sk = ed25519_from_seed(seed);
            let digest = sha256_digest(message.as_bytes());
            hex::encode(sign_ed25519(&sk, &digest))
        })
    }
}

#[cfg(test)]
impl OnlineData {
    /// Build online data for a native test. No connection is made.
    pub(crate) fn for_test(indexer_url: &str) -> Self {
        Self {
            id: 1,
            indexer_config: IndexerConfig::Esplora {
                url: indexer_url.to_string(),
            },
            indexer: crate::utils::build_indexer(indexer_url).unwrap(),
            proxy_auth_keys: HashMap::new(),
            failed_witness_receive_grace_secs: 604_800,
            evm_chains: HashMap::new(),
            vanilla_sync_lookback: 20,
        }
    }
}

/// A transfer refresh filter.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[cfg_attr(feature = "camel_case", serde(rename_all = "camelCase"))]
pub struct RefreshFilter {
    /// Transfer status
    pub status: RefreshTransferStatus,
    /// Whether the transfer is incoming
    pub incoming: bool,
}

/// A refreshed transfer
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[cfg_attr(feature = "camel_case", serde(rename_all = "camelCase"))]
pub struct RefreshedTransfer {
    /// The updated transfer status, if it has changed
    pub updated_status: Option<TransferStatus>,
    /// Optional failure
    pub failure: Option<Error>,
}

/// The result of a refresh operation
pub type RefreshResult = HashMap<i32, RefreshedTransfer>;

pub(crate) trait RefreshResultTrait {
    fn transfers_changed(&self) -> bool;
}

impl RefreshResultTrait for RefreshResult {
    fn transfers_changed(&self) -> bool {
        self.values().any(|rt| rt.updated_status.is_some())
    }
}

/// The pending status of a [`Transfer`] (eligible for refresh).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize, Serialize)]
pub enum RefreshTransferStatus {
    /// Waiting for the counterparty to take action
    WaitingCounterparty,
    /// Waiting for the safe height to be reached
    WaitingSafeHeight,
    /// Waiting for the transfer transaction to be broadcasted
    WaitingBroadcast,
    /// Waiting for the transfer transaction to reach the minimum number of confirmations
    WaitingConfirmations,
}

impl TryFrom<TransferStatus> for RefreshTransferStatus {
    type Error = &'static str;

    fn try_from(x: TransferStatus) -> Result<Self, Self::Error> {
        match x {
            TransferStatus::WaitingCounterparty => Ok(RefreshTransferStatus::WaitingCounterparty),
            TransferStatus::WaitingSafeHeight => Ok(RefreshTransferStatus::WaitingSafeHeight),
            TransferStatus::WaitingBroadcast => Ok(RefreshTransferStatus::WaitingBroadcast),
            TransferStatus::WaitingConfirmations => Ok(RefreshTransferStatus::WaitingConfirmations),
            _ => Err("RefreshTransferStatus only accepts waiting statuses"),
        }
    }
}

impl Wallet {
    pub(crate) fn vanilla_sync_lookback(&self) -> u32 {
        self.online_data.as_ref().unwrap().vanilla_sync_lookback
    }

    pub(crate) fn indexer(&self) -> &Indexer {
        &self.online_data.as_ref().unwrap().indexer
    }

    pub(crate) async fn safe_height(&self, min_confirmations: u8) -> Result<u32, Error> {
        Ok(self
            .indexer()
            .get_latest_block_height()
            .await?
            .saturating_sub(min_confirmations as u32)
            + 1)
    }

    /// Prefetch the witnesses the stock updates and the headers of their stored SPV proofs.
    /// Keep a failed lookup for its witness, so the stock reports it.
    pub(crate) async fn prefetch_witness_updates(
        &self,
        after_height: u32,
        force_witnesses: &[RgbTxid],
    ) -> Result<PreFetchResolver, Error> {
        let candidates: Vec<(RgbTxid, Option<SpvProof>)> = {
            let runtime = self.rgb_runtime()?;
            let store = runtime.stock.as_store();
            let min_height = NonZeroU32::new(after_height).unwrap_or(NonZeroU32::MIN);
            let Ok(mut ids) = store.witness_ords_to_refresh(min_height);
            let forced: BTreeSet<RgbTxid> = force_witnesses.iter().copied().collect();
            let Ok(forced) = store.witness_ords(&forced);
            ids.extend(forced.into_keys());
            ids.into_iter()
                .map(|id| {
                    let Ok(tx) = store.witness_tx(id);
                    let Ok(proof) = store.witness_spv_proof(id);
                    (id, tx.and(proof))
                })
                .collect()
        };
        prefetch_proven(self.indexer(), self.chain_net(), candidates, None).await
    }

    /// Add an SPV proof to each mined history witness of the consignment and store it.
    pub(crate) async fn attach_spv_proofs(
        &self,
        runtime: &mut RgbRuntime,
        consignment: &mut RgbTransfer,
        new_witness: RgbTxid,
    ) -> Result<(), Error> {
        if self.online_data.is_none() {
            return Ok(());
        }
        let missing: BTreeSet<RgbTxid> = consignment
            .bundled_witnesses()
            .filter(|bw| bw.spv_proof.is_none())
            .map(|bw| bw.witness_id())
            .filter(|id| *id != new_witness)
            .collect();
        let mut proofs = RetrievedSpvProofs::new();
        for id in missing {
            let txid = Txid::from_str(&id.to_string()).map_err(|_| Error::InvalidTxid)?;
            match self.indexer().get_spv_proof(&txid).await {
                Ok(Some(proof)) => {
                    proofs.insert(id, proof);
                }
                Ok(None) => {}
                Err(Error::Aborted) => return Err(Error::Aborted),
                Err(e) => debug!(self.logger, "Cannot get SPV proof for {id}: {e}"),
            }
        }
        for bw in consignment.bundles.iter_mut() {
            if bw.spv_proof.is_none() {
                bw.spv_proof = proofs.get(&bw.witness_id()).cloned();
            }
        }
        runtime.stock.store_spv_proofs(proofs)?;
        Ok(())
    }

    /// Prefetch the headers of the SPV proofs a consignment carries and the witnesses they do
    /// not prove, except offchain. Keep each failed lookup for the validator to report.
    pub(crate) async fn prefetch_consignment_witnesses(
        &self,
        consignment: &RgbTransfer,
        offchain: Option<RgbTxid>,
    ) -> Result<PreFetchResolver, Error> {
        prefetch_proven(
            self.indexer(),
            self.chain_net(),
            consignment
                .bundled_witnesses()
                .map(|bw| (bw.witness_id(), bw.spv_proof.clone())),
            offchain,
        )
        .await
    }

    fn _check_fee_rate(&self, fee_rate: u64) -> Result<FeeRate, Error> {
        if fee_rate < MIN_FEE_RATE {
            return Err(Error::InvalidFeeRate {
                details: format!("value under minimum {MIN_FEE_RATE}"),
            });
        }
        let Some(fee_rate) = FeeRate::from_sat_per_vb(fee_rate) else {
            return Err(Error::InvalidFeeRate {
                details: s!("value overflows"),
            });
        };
        Ok(fee_rate)
    }

    pub(crate) fn check_online(&self, online: Online) -> Result<(), Error> {
        if let Some(online_data) = &self.online_data {
            if online_data.id != online.id {
                error!(self.logger, "Cannot change online object");
                return Err(Error::CannotChangeOnline);
            }
        } else {
            error!(self.logger, "Wallet is offline");
            return Err(Error::Offline);
        }
        Ok(())
    }

    fn _check_xprv(&self) -> Result<(), Error> {
        if self.watch_only {
            error!(self.logger, "Invalid operation for a watch only wallet");
            return Err(Error::WatchOnly);
        }
        Ok(())
    }

    fn _create_split_tx(
        &mut self,
        inputs: &[BdkOutPoint],
        addresses: &Vec<ScriptBuf>,
        size: u32,
        fee_rate: FeeRate,
        change: Option<ScriptBuf>,
    ) -> Result<Psbt, bdk_wallet::error::CreateTxError> {
        let mut tx_builder = self.bdk_wallet.build_tx();
        tx_builder
            .add_utxos(inputs)
            .map_err(|_| bdk_wallet::error::CreateTxError::UnknownUtxo)?
            .manually_selected_only()
            .fee_rate(fee_rate);
        for address in addresses {
            tx_builder.add_recipient(address.clone(), BdkAmount::from_sat(size as u64));
        }
        if let Some(change) = change {
            tx_builder.drain_to(change);
        }
        let mut psbt = tx_builder.finish()?;
        self.add_non_witness_utxos(&mut psbt);
        Ok(psbt)
    }

    /// Fill missing previous TXs on taproot inputs.
    /// A separate signer needs them when its wallet has no chain data.
    fn add_non_witness_utxos(&self, psbt: &mut Psbt) {
        let tx_graph = self.bdk_wallet.tx_graph();
        for (input, txin) in psbt.inputs.iter_mut().zip(&psbt.unsigned_tx.input) {
            if input.non_witness_utxo.is_none()
                && let Some(prev_tx) = tx_graph.get_tx(txin.previous_output.txid)
            {
                input.non_witness_utxo = Some(prev_tx.as_ref().clone());
            }
        }
    }

    pub(crate) fn get_script_pubkey(&self, address: &str) -> Result<ScriptBuf, Error> {
        Ok(parse_address_str(address, self.bitcoin_network())?.script_pubkey())
    }

    fn _get_unspendable_bdk_outpoints(&self) -> Result<Vec<BdkOutPoint>, Error> {
        let mut outpoints: Vec<BdkOutPoint> = self
            .database
            .iter_txos()?
            .into_iter()
            .map(BdkOutPoint::from)
            .collect();
        // BDK can know a colored UTXO before the DB does. It can carry allocations.
        outpoints.extend(
            self.filter_unspents(KeychainKind::External)
                .map(|u| u.outpoint),
        );
        Ok(outpoints)
    }

    fn _transfer_savepoint(&self) -> TransferSavepoint {
        TransferSavepoint {
            database: (*self.database).clone(),
            stock: self
                .rgb_stock
                .borrow()
                .as_ref()
                .map(|s| s.as_store().clone()),
            releases: self.pending_releases.len(),
        }
    }

    #[allow(clippy::arc_with_non_send_sync)] // wasm32 is single-threaded; Arc matches native API
    fn _rollback_transfer(&mut self, savepoint: TransferSavepoint) {
        self.database = Arc::new(savepoint.database);
        *self.rgb_stock.borrow_mut() = savepoint.stock.map(Stock::with);
        self.pending_releases.truncate(savepoint.releases);
    }

    /// Clear the pending witness flag of the TXOs at `outpoints` or that pay one of `scripts`.
    fn _unflag_pending_witness_txos(
        &self,
        outpoints: &HashSet<Outpoint>,
        scripts: &HashSet<ScriptBuf>,
    ) -> Result<(), Error> {
        for txo in self.database.iter_pending_witness_txos()? {
            let outpoint = txo.outpoint();
            let pays_script = || {
                self.bdk_wallet
                    .tx_graph()
                    .get_txout(outpoint.clone().into())
                    .is_some_and(|txout| scripts.contains(&txout.script_pubkey))
            };
            if !outpoints.contains(&outpoint) && !pays_script() {
                continue;
            }
            let mut txo: DbTxoActMod = txo.into();
            txo.pending_witness = ActiveValue::Set(false);
            self.database.update_txo(txo)?;
        }
        Ok(())
    }

    /// Clear the pending witness flag of the TXOs of the witness receives of a failing batch.
    fn _clean_failed_witness_receives(
        &self,
        batch_transfer: &DbBatchTransfer,
    ) -> Result<(), Error> {
        let asset_transfers = self.database.iter_asset_transfers()?;
        let transfers = self.database.iter_transfers()?;
        if !batch_transfer.incoming(&asset_transfers, &transfers)? {
            return Ok(());
        }
        let mut outpoints = HashSet::new();
        let mut scripts = HashSet::new();
        let batch_transfer_data = batch_transfer.get_transfers(&asset_transfers, &transfers)?;
        for transfer in batch_transfer_data
            .asset_transfers_data
            .into_iter()
            .flat_map(|atd| atd.transfers)
        {
            let vout = match transfer.recipient_type {
                Some(RecipientTypeFull::Witness { vout }) => vout,
                _ => continue,
            };
            if let (Some(txid), Some(vout)) = (&batch_transfer.txid, vout) {
                outpoints.insert(Outpoint {
                    txid: txid.clone(),
                    vout,
                });
            }
            // Pending witness reconciliation handles a shared script.
            // Its other TXOs can belong to pending transfers.
            if transfer.receive_dir.is_none()
                && let Some(recipient_id) = transfer.recipient_id
                && let Some(script) = script_buf_from_recipient_id(recipient_id)?
            {
                scripts.insert(script);
            }
        }
        self._unflag_pending_witness_txos(&outpoints, &scripts)
    }

    /// Drop the pending witness state of the witness receives that are not pending anymore and
    /// return the scripts still watched.
    ///
    /// Each returned script tells if its receive is pending and if it is shared.
    fn _reconcile_pending_witness(&self) -> Result<HashMap<String, WatchedWitnessScript>, Error> {
        let pending_witness_scripts = self.database.iter_pending_witness_scripts()?;
        let pending_witness_txos = self.database.iter_pending_witness_txos()?;
        if pending_witness_scripts.is_empty() && pending_witness_txos.is_empty() {
            return Ok(HashMap::new());
        }

        // keep the receives that are pending or failed within the grace time
        let now = now().unix_timestamp();
        let failed_since = now
            - i64::from(
                self.online_data
                    .as_ref()
                    .unwrap()
                    .failed_witness_receive_grace_secs,
            );
        let db_data = self.database.get_db_data(false)?;
        // A shared script is pending if any of its transfers is pending.
        let mut receives: HashMap<String, WatchedWitnessScript> = HashMap::new();
        // The script of a live reusable invoice is always pending.
        // A later transfer can pay it before its consignment is accepted.
        for invoice in self
            .database
            .iter_invoices()?
            .into_iter()
            .filter(|i| i.live(now))
        {
            let Some(recipient_id) = db_data
                .transfers
                .iter()
                .filter(|t| t.invoice_idx == Some(invoice.idx))
                .filter(|t| matches!(t.recipient_type, Some(RecipientTypeFull::Witness { .. })))
                .find_map(|t| t.recipient_id.clone())
            else {
                continue;
            };
            let Some(script) = script_buf_from_recipient_id(recipient_id)? else {
                continue;
            };
            receives.insert(
                script.to_hex_string(),
                WatchedWitnessScript {
                    pending: true,
                    shared: true,
                },
            );
        }
        let mut receive_pending_by_asset_transfer = HashMap::new();
        for batch_transfer in &db_data.batch_transfers {
            let pending = batch_transfer.status.pending();
            let recently_failed = batch_transfer.status == TransferStatus::Failed
                && batch_transfer.updated_at > failed_since;
            if !(pending || recently_failed)
                || !batch_transfer.incoming(&db_data.asset_transfers, &db_data.transfers)?
            {
                continue;
            }
            let batch_transfer_data =
                batch_transfer.get_transfers(&db_data.asset_transfers, &db_data.transfers)?;
            for transfer in batch_transfer_data
                .asset_transfers_data
                .into_iter()
                .flat_map(|atd| atd.transfers)
            {
                if !matches!(
                    transfer.recipient_type,
                    Some(RecipientTypeFull::Witness { .. })
                ) {
                    continue;
                }
                if let Some(recipient_id) = transfer.recipient_id
                    && let Some(script) = script_buf_from_recipient_id(recipient_id)?
                {
                    let entry = receives.entry(script.to_hex_string()).or_default();
                    entry.pending |= pending;
                    entry.shared |= transfer.receive_dir.is_some();
                    receive_pending_by_asset_transfer.insert(transfer.asset_transfer_idx, pending);
                }
            }
        }

        let mut kept_scripts = HashMap::new();
        for pending_witness_script in pending_witness_scripts {
            if let Some(receive_pending) = receives.get(&pending_witness_script.script) {
                kept_scripts.insert(pending_witness_script.script, *receive_pending);
            } else {
                self.database
                    .del_pending_witness_script(pending_witness_script.script)?;
            }
        }

        for txo in pending_witness_txos {
            // the tracked receive decides. The script is the fallback.
            let receive_pending = match db_data
                .colorings
                .iter()
                .filter(|c| c.txo_idx == txo.idx && c.r#type == ColoringType::Receive)
                .find_map(|c| receive_pending_by_asset_transfer.get(&c.asset_transfer_idx))
            {
                Some(pending) => *pending,
                None => self
                    .bdk_wallet
                    .tx_graph()
                    .get_txout(txo.outpoint().into())
                    .and_then(|txout| receives.get(&txout.script_pubkey.to_hex_string()))
                    .is_some_and(|r| r.pending),
            };
            if receive_pending {
                continue;
            }
            let mut txo: DbTxoActMod = txo.into();
            txo.pending_witness = ActiveValue::Set(false);
            self.database.update_txo(txo)?;
        }

        Ok(kept_scripts)
    }

    fn _fail_batch_transfer(
        &mut self,
        batch_transfer: &DbBatchTransfer,
    ) -> Result<DbBatchTransfer, Error> {
        self._clean_failed_witness_receives(batch_transfer)?;
        self.database
            .del_reserved_txos_for_batch_transfer(batch_transfer.idx)?;
        let mut updated_batch_transfer: DbBatchTransferActMod = batch_transfer.clone().into();
        updated_batch_transfer.status = ActiveValue::Set(TransferStatus::Failed);
        Ok(self
            .database
            .update_batch_transfer(&mut updated_batch_transfer)?)
    }

    /// The outputs spent within the consignment by its known transitions. The validation checks
    /// the inputs of a known transition, and the witness TX must close their seals, so only this
    /// wallet can spend an output paying it.
    fn known_spent_opouts(consignment: &RgbTransfer) -> BTreeSet<Opout> {
        consignment
            .bundles
            .iter()
            .flat_map(|wb| wb.bundle.known_transitions.iter())
            .flat_map(|kt| kt.transition.inputs.iter().copied())
            .collect()
    }

    /// Locate the destinations (bundle and, for witness receives, vout) that pay this recipient,
    /// with the assignments not in `spent`. Assignments to one vout of one bundle are one
    /// destination. Trust the result only for a validated consignment.
    fn find_payments<'c, 'a>(
        &'a self,
        consignment: &'c RgbTransfer,
        matcher: &'a ReceiveMatcher,
        spent: &'a BTreeSet<Opout>,
    ) -> impl Iterator<Item = ConsignmentPayment<'c>> + 'a
    where
        'c: 'a,
    {
        let known_concealed = match matcher {
            ReceiveMatcher::Blind(secret_seal) => Some(*secret_seal),
            ReceiveMatcher::Witness(..) => None,
        };
        consignment.bundles.iter().flat_map(move |witness_bundle| {
            // the vouts paid by this bundle, `None` for concealed seals
            let mut vouts: BTreeSet<Option<u32>> = BTreeSet::new();
            let seals = witness_bundle
                .bundle
                .known_transitions
                .iter()
                .flat_map(|kt| kt.transition.assignments.values())
                .flat_map(|typed_assigns| typed_assigns.seals());
            match matcher {
                ReceiveMatcher::Blind(secret_seal) => {
                    if seals
                        .into_iter()
                        .any(|seal| *seal == BuilderSeal::Concealed(*secret_seal))
                    {
                        vouts.insert(None);
                    }
                }
                ReceiveMatcher::Witness(script_pubkey, blinding) => {
                    let tx = &witness_bundle.tx;
                    for seal in seals {
                        let BuilderSeal::Revealed(seal) = *seal else {
                            continue;
                        };
                        if seal.txid != TxPtr::WitnessTx {
                            continue;
                        }
                        // the blinding is derived from the keys of both parties, so a seal with a
                        // different one doesn't pay this transfer
                        if blinding.is_some_and(|b| b != seal.blinding) {
                            continue;
                        }
                        let vout = seal.vout.into_u32();
                        if tx
                            .output
                            .get(vout as usize)
                            .is_some_and(|out| out.script_pubkey == *script_pubkey)
                        {
                            vouts.insert(Some(vout));
                        }
                    }
                }
            }

            vouts.into_iter().filter_map(move |vout| {
                let mut receiving =
                    self.assignments_for_bundle(witness_bundle, vout, known_concealed);
                receiving.retain(|opout, _| !spent.contains(opout));
                (!receiving.is_empty()).then_some(ConsignmentPayment {
                    bundle: witness_bundle,
                    vout,
                    receiving,
                })
            })
        })
    }

    /// Count occupied slots on an unspent TXO, excluding the transfer being processed.
    fn count_utxo_taken_slots(
        &self,
        outpoint: &Outpoint,
        asset_id: &str,
        transfer_idx: i32,
        asset_transfer_idx: i32,
    ) -> Result<TakenSlots, Error> {
        let Some(txo) = self.database.get_txo(outpoint)? else {
            return Ok(TakenSlots::default());
        };
        if txo.spent {
            return Ok(TakenSlots::default());
        }
        let db = &self.database;
        let asset = db.txo_incoming_colorings(txo.idx, Some(asset_id), asset_transfer_idx)?;
        Ok(TakenSlots {
            asset: asset.len(),
            asset_amount: asset
                .iter()
                .map(|c| u128::from(c.assignment.main_amount()))
                .sum(),
            all: db
                .txo_incoming_colorings(txo.idx, None, asset_transfer_idx)?
                .len(),
            invoices: db.count_utxo_unpaid_invoices(outpoint, transfer_idx)?,
            mint_rights: asset
                .iter()
                .filter(|c| c.assignment == Assignment::MintRight)
                .count()
                + db.count_utxo_unpaid_mint_right_invoices(outpoint, asset_id, transfer_idx)?,
        })
    }

    fn assignments_for_bundle(
        &self,
        bundle: &WitnessBundle,
        vout: Option<u32>,
        known_concealed: Option<SecretSeal>,
    ) -> HashMap<Opout, Assignment> {
        let mut received = HashMap::new();
        for KnownTransition { transition, opid } in bundle.bundle.known_transitions.iter() {
            for (ass_type, typed_assigns) in transition.assignments.iter() {
                // A TypedAssigns holds one kind, so only one of these is not empty.
                let seals = typed_assigns
                    .as_fungible()
                    .iter()
                    .map(|a| a.seal)
                    .chain(typed_assigns.as_structured().iter().map(|a| a.seal))
                    .chain(typed_assigns.as_declarative().iter().map(|a| a.seal));
                for (no, seal) in seals.enumerate() {
                    let matches = match seal {
                        BuilderSeal::Concealed(s) => Some(s) == known_concealed,
                        BuilderSeal::Revealed(s) => {
                            s.txid == TxPtr::WitnessTx && Some(s.vout.into_u32()) == vout
                        }
                    };
                    if !matches {
                        continue;
                    }
                    let no = no as u16;
                    if let Some(assignment) =
                        Assignment::from_typed_assigns(*ass_type, typed_assigns, no)
                    {
                        received.insert(Opout::new(*opid, *ass_type, no), assignment);
                    }
                }
            }
        }

        received
    }

    /// The number of allocations of an asset that the inputs of an operation can hold. A burn gets
    /// one less, because a split transition in its bundle adds one entry to the input map.
    fn max_input_allocations(main_transition: &TypeOfTransition) -> usize {
        match main_transition {
            TypeOfTransition::Burn => max_utxo_asset_allocations() - 1,
            _ => max_utxo_asset_allocations(),
        }
    }

    /// Select the UTXOs that hold the assignments of the asset, and add them to `selected`. Skip a
    /// UTXO that takes an asset past `max_allocations`. When a skip leaves too few assignments,
    /// retry from the largest UTXOs.
    fn _select_rgb_inputs(
        &self,
        asset_id: String,
        assignments_needed: &AssignmentsCollection,
        unspents: Vec<LocalUnspent>,
        selected: &mut SelectedInputs,
        max_allocations: usize,
    ) -> Result<AssetSpend, Error> {
        // the sum of the settled amounts of the asset on the UTXO; other assets do not count
        let asset_sum = |unspent: &LocalUnspent, amount: fn(&Assignment) -> u64| -> u64 {
            unspent
                .rgb_allocations
                .iter()
                .filter(|a| a.asset_id.as_ref() == Some(&asset_id) && a.status.settled())
                .map(|a| amount(&a.assignment))
                .sum()
        };

        debug!(self.logger, "Selecting inputs for asset '{}'...", asset_id);
        let mut mut_unspents = unspents;

        // sort unspents first by inflation rights amount, then main amount
        if assignments_needed.inflation > 0 {
            mut_unspents.sort_by_cached_key(|u| asset_sum(u, Assignment::inflation_amount));
        }
        if assignments_needed.fungible > 0 {
            mut_unspents.sort_by_cached_key(|u| asset_sum(u, Assignment::main_amount));
        }

        let selected_before = selected.clone();
        let (mut asset_spend, skipped) = self._select_rgb_inputs_pass(
            &asset_id,
            assignments_needed,
            &mut_unspents,
            selected,
            max_allocations,
        );
        if skipped && !asset_spend.assignments_collected.enough(assignments_needed) {
            debug!(
                self.logger,
                "Retrying input selection for asset '{}' from the largest UTXOs", asset_id
            );
            *selected = selected_before;
            mut_unspents.reverse();
            (asset_spend, _) = self._select_rgb_inputs_pass(
                &asset_id,
                assignments_needed,
                &mut_unspents,
                selected,
                max_allocations,
            );
        }
        if !asset_spend.assignments_collected.enough(assignments_needed) {
            return Err(Error::InsufficientAssignments {
                asset_id,
                available: asset_spend.assignments_collected,
            });
        }

        debug!(
            self.logger,
            "Asset input assignments {:?}", asset_spend.assignments_collected
        );
        Ok(asset_spend)
    }

    /// One pass of `_select_rgb_inputs` over `unspents` in their order. Also return whether a UTXO
    /// was skipped.
    fn _select_rgb_inputs_pass(
        &self,
        asset_id: &str,
        assignments_needed: &AssignmentsCollection,
        unspents: &[LocalUnspent],
        selected: &mut SelectedInputs,
        max_allocations: usize,
    ) -> (AssetSpend, bool) {
        let mut input_outpoints = Vec::new();
        let mut assignments_collected = AssignmentsCollection::default();
        let mut input_btc_amt: u64 = 0;
        let mut skipped = false;
        for unspent in unspents {
            // get spendable allocations for the required asset
            let asset_allocations: Vec<&LocalRgbAllocation> = unspent
                .rgb_allocations
                .iter()
                .filter(|a| a.asset_id.as_deref() == Some(asset_id) && a.status.settled())
                .collect();

            // skip UTXOs with no allocations
            if asset_allocations.is_empty() {
                continue;
            }

            // check if the unspent hosts any needed allocations
            let mut needed = false;
            if assignments_collected.fungible < assignments_needed.fungible
                && asset_allocations
                    .iter()
                    .any(|a| matches!(a.assignment, Assignment::Fungible(_)))
            {
                needed = true;
            }
            if !assignments_collected.non_fungible & assignments_needed.non_fungible
                && asset_allocations
                    .iter()
                    .any(|a| matches!(a.assignment, Assignment::NonFungible))
            {
                needed = true;
            }
            if assignments_collected.inflation < assignments_needed.inflation
                && asset_allocations
                    .iter()
                    .any(|a| matches!(a.assignment, Assignment::InflationRight(_)))
            {
                needed = true;
            }
            if !assignments_collected.link & assignments_needed.link
                && asset_allocations
                    .iter()
                    .any(|a| matches!(a.assignment, Assignment::LinkRight))
            {
                needed = true;
            }
            if assignments_collected.mint < assignments_needed.mint
                && asset_allocations
                    .iter()
                    .any(|a| a.assignment == Assignment::MintRight)
            {
                needed = true;
            }
            // skip UTXOs with no needed allocations
            if !needed {
                continue;
            }

            // skip a UTXO that takes the operation past what a bundle or a transition can spend
            if !selected.select(unspent, max_allocations) {
                debug!(
                    self.logger,
                    "Skipping UTXO {} as it adds too many allocations or too much of an asset",
                    unspent.utxo.outpoint()
                );
                skipped = true;
                continue;
            }

            // add selected allocations to collected assignments
            asset_allocations
                .iter()
                .for_each(|a| a.assignment.add_to_assignments(&mut assignments_collected));
            input_outpoints.push(unspent.utxo.outpoint());

            let utxo_btc_amt = unspent
                .utxo
                .btc_amount
                .parse::<u64>()
                .expect("DB should contain a valid BTC amount");
            input_btc_amt = input_btc_amt
                .checked_add(utxo_btc_amt)
                .expect("total input BTC value cannot exceed u64::MAX");

            // stop as soon as we have the needed assignments
            if assignments_collected.enough(assignments_needed) {
                break;
            }
        }

        (
            AssetSpend {
                input_outpoints,
                assignments_collected,
                input_btc_amt,
            },
            skipped,
        )
    }

    fn _prepare_psbt(
        &mut self,
        input_outpoints: HashSet<BdkOutPoint>,
        witness_recipients: &Vec<(ScriptBuf, u64)>,
        fee_rate: FeeRate,
        lock_time: Option<u32>,
    ) -> Result<(Psbt, Option<BtcChange>), Error> {
        let change_addr = self
            .get_output_address(KeychainKind::External)?
            .script_pubkey();
        let mut builder = self.bdk_wallet.build_tx();
        builder
            .add_data(&[0; 32])
            .add_utxos(&input_outpoints.into_iter().collect::<Vec<_>>())
            .map_err(InternalError::from)?
            .manually_selected_only()
            .fee_rate(fee_rate)
            .ordering(bdk_wallet::tx_builder::TxOrdering::Untouched);
        // When the caller pins a locktime (e.g. 0 for an LN funding tx that must be final),
        // honor it; otherwise keep BDK's anti-fee-sniping default. LDK's
        // funding_transaction_generated rejects a funding tx whose absolute timelock is non-final.
        if let Some(height) = lock_time {
            builder.nlocktime(
                bdk_wallet::bitcoin::locktime::absolute::LockTime::from_height(height).map_err(
                    |e| Error::Internal {
                        details: e.to_string(),
                    },
                )?,
            );
        }
        for (script_buf, amount_sat) in witness_recipients {
            builder.add_recipient(script_buf.clone(), BdkAmount::from_sat(*amount_sat));
        }
        builder.drain_to(change_addr);

        let mut psbt = builder.finish().map_err(|e| match e {
            bdk_wallet::error::CreateTxError::CoinSelection(InsufficientFunds {
                needed,
                available,
            }) => Error::InsufficientBitcoins {
                needed: needed.to_sat(),
                available: available.to_sat(),
            },
            bdk_wallet::error::CreateTxError::OutputBelowDustLimit(_) => {
                Error::OutputBelowDustLimit
            }
            _ => Error::Internal {
                details: e.to_string(),
            },
        })?;
        self.add_non_witness_utxos(&mut psbt);

        // The change is the last output: ordering is untouched. A recipient can pay the same script.
        let change_vout = witness_recipients.len() + 1;
        let btc_change = psbt.unsigned_tx.output.get(change_vout).map(|o| BtcChange {
            vout: change_vout as u32,
            amount: o.value.to_sat(),
        });

        Ok((psbt, btc_change))
    }

    fn _try_prepare_psbt(
        &mut self,
        input_unspents: &[LocalUnspent],
        all_inputs: &mut HashSet<BdkOutPoint>,
        witness_recipients: &Vec<(ScriptBuf, u64)>,
        fee_rate: FeeRate,
        lock_time: Option<u32>,
    ) -> Result<(Psbt, Option<BtcChange>), Error> {
        Ok(loop {
            break match self._prepare_psbt(
                all_inputs.clone(),
                witness_recipients,
                fee_rate,
                lock_time,
            ) {
                Ok(res) => res,
                Err(Error::InsufficientBitcoins { .. }) => {
                    let used_txos: Vec<Outpoint> =
                        all_inputs.clone().into_iter().map(|o| o.into()).collect();
                    let mut free_utxos = self.get_available_allocations(
                        input_unspents,
                        used_txos.as_slice(),
                        Some(0),
                    )?;
                    // sort UTXOs by BTC amount
                    if !free_utxos.is_empty() {
                        // pre-parse BTC amounts to make sure no one will fail
                        for u in &free_utxos {
                            u.utxo
                                .btc_amount
                                .parse::<u64>()
                                .map_err(|e| Error::Internal {
                                    details: e.to_string(),
                                })?;
                        }
                        free_utxos.sort_by_key(|u| u.utxo.btc_amount.parse::<u64>().unwrap());
                    }
                    if let Some(a) = free_utxos.pop() {
                        all_inputs.insert(a.utxo.into());
                        continue;
                    }
                    return Err(Error::InsufficientAllocationSlots);
                }
                Err(e) => return Err(e),
            };
        })
    }

    async fn _restore_missing_bdk_inputs(
        &mut self,
        input_outpoints: &HashSet<BdkOutPoint>,
    ) -> Result<(), Error> {
        let missing_txids: HashSet<Txid> = input_outpoints
            .iter()
            .filter(|outpoint| self.bdk_wallet.get_utxo(**outpoint).is_none())
            .map(|outpoint| outpoint.txid)
            .collect();
        if missing_txids.is_empty() {
            return Ok(());
        }

        let mut transactions = Vec::with_capacity(missing_txids.len());
        for txid in missing_txids {
            let tx = self
                .bdk_wallet
                .tx_graph()
                .get_tx(txid)
                .ok_or_else(|| Error::Internal {
                    details: format!(
                        "selected RGB input transaction {txid} is missing from the BDK graph"
                    ),
                })?;
            transactions.push(tx);
        }

        // Re-observe local full transactions immediately before PSBT construction so BDK can
        // resolve selected RGB outpoints even after an incremental sync evicted them.
        let last_seen = ((js_sys::Date::now() / 1000.0) as u64).saturating_add(1);
        self.bdk_wallet
            .apply_unconfirmed_txs(transactions.into_iter().map(|tx| (tx, last_seen)));
        self.bdk_wallet.persist(&mut self.bdk_database)?;
        Ok(())
    }

    /// Take the slot for an allocation of the asset with ID `asset_id` moved to the RGB change, of
    /// the given amount, on a destination that can receive it, and return it with the seal for it.
    fn take_change_seal(
        &self,
        change_slots: &mut ChangeSlots,
        btc_change: &Option<BtcChange>,
        asset_id: &str,
        amount: u128,
        mint_right: bool,
    ) -> Result<(ChangeDestination, BlindSeal<TxPtr>), Error> {
        if mint_right
            && change_slots
                .mint_right_invoices
                .insert(asset_id.to_string())
        {
            let utxos = self.database.get_mint_right_invoice_utxos(asset_id)?;
            change_slots.add_mint_right_invoices(asset_id, &utxos);
        }
        let (destination, outpoint) = change_slots
            .take(asset_id, amount, mint_right)
            .ok_or(Error::InsufficientAllocationSlots)?;
        debug!(
            self.logger,
            "Change destination for an allocation of asset '{asset_id}': {destination:?}"
        );
        let seal = match outpoint {
            Some(outpoint) => GraphSeal::from(self.get_blind_seal(outpoint).transmutate()),
            None => GraphSeal::new_random_vout(
                btc_change.as_ref().ok_or(InternalError::Unexpected)?.vout,
            ),
        };
        Ok((destination, seal))
    }

    /// Register an output of a TX the wallet builds and return its TXO idx.
    fn register_own_txo(&self, txid: &str, vout: u32, btc_amount: u64) -> Result<i32, Error> {
        let outpoint = Outpoint {
            txid: txid.to_string(),
            vout,
        };
        if let Some(txo) = self.database.get_txo(&outpoint)? {
            // An output of the wallet's own TX never pays a receive.
            if txo.pending_witness {
                self.database.update_txo(DbTxoActMod {
                    idx: ActiveValue::Set(txo.idx),
                    pending_witness: ActiveValue::Set(false),
                    ..Default::default()
                })?;
            }
            return Ok(txo.idx);
        }
        Ok(self.database.set_txo(DbTxoActMod {
            txid: ActiveValue::Set(txid.to_string()),
            vout: ActiveValue::Set(vout),
            btc_amount: ActiveValue::Set(btc_amount.to_string()),
            spent: ActiveValue::Set(false),
            exists: ActiveValue::Set(false),
            pending_witness: ActiveValue::Set(false),
            ..Default::default()
        })?)
    }

    async fn _save_transfers(
        &mut self,
        txid: String,
        transfer_info_map: &BTreeMap<String, InfoAssetTransfer>,
        extra_allocations: ExtraAllocations,
        btc_change: Option<BtcChange>,
        status: TransferStatus,
        min_confirmations: u8,
        expiration_timestamp: Option<i64>,
        created_at: i64,
        operation_secret_key: Option<Vec<u8>>,
        sender_transport_endpoint: Option<String>,
        unsigned_psbt: Option<Vec<u8>>,
        consignment_hashes: &HashMap<String, String>,
        reserved_inputs: &[Outpoint],
    ) -> Result<i32, Error> {
        // look up the inputs before the first insert, so a dropped call writes no row
        let mut input_idxs = HashMap::new();
        let spent = transfer_info_map
            .values()
            .flat_map(|t| t.assignments_spent.keys())
            .chain(extra_allocations.values().flat_map(|m| m.keys()));
        for outpoint in spent {
            if !input_idxs.contains_key(outpoint) {
                let idx = self.get_or_sync_txo_idx(&(*outpoint).into()).await?;
                input_idxs.insert(*outpoint, idx);
            }
        }
        let input_idx = |outpoint: &BdkOutPoint| -> Result<i32, Error> {
            Ok(*input_idxs.get(outpoint).ok_or(InternalError::Unexpected)?)
        };

        let batch_transfer = DbBatchTransferActMod {
            txid: ActiveValue::Set(Some(txid.clone())),
            status: ActiveValue::Set(status),
            expiration: ActiveValue::Set(expiration_timestamp),
            created_at: ActiveValue::Set(created_at),
            min_confirmations: ActiveValue::Set(min_confirmations),
            operation_secret_key: ActiveValue::Set(operation_secret_key.clone()),
            unsigned_psbt: ActiveValue::Set(unsigned_psbt),
            ..Default::default()
        };
        let batch_transfer_idx = self.database.set_batch_transfer(batch_transfer)?;
        // reserve the inputs until the TX is broadcast or the transfer fails
        self.database.set_reserved_txos(
            reserved_inputs.to_vec(),
            None,
            Some(batch_transfer_idx),
        )?;
        let sender_pubkey_hex = match &operation_secret_key {
            Some(seed) => {
                let seed: [u8; 32] = seed.clone().try_into().map_err(|_| Error::Internal {
                    details: s!("invalid operation secret key"),
                })?;
                Some(hex::encode(
                    ed25519_from_seed(&seed).verifying_key().to_bytes(),
                ))
            }
            None => None,
        };

        let btc_change_idx = btc_change
            .map(|c| self.register_own_txo(&txid, c.vout, c.amount))
            .transpose()?;
        let database = self.database.clone();
        let change_idx = |destination: &ChangeDestination| -> Result<i32, Error> {
            Ok(match destination {
                ChangeDestination::BtcChange => btc_change_idx.ok_or(InternalError::Unexpected)?,
                ChangeDestination::Utxo(outpoint) => {
                    database
                        .get_txo(outpoint)?
                        .ok_or(InternalError::Unexpected)?
                        .idx
                }
            })
        };

        for (asset_id, transfer_info) in transfer_info_map {
            // hash of the plaintext consignment for this asset, if already generated: a begin
            // saves the transfers before the consignments are final
            let consignment_hash = consignment_hashes.get(asset_id).cloned();
            let asset_transfer = DbAssetTransferActMod {
                user_driven: ActiveValue::Set(true),
                batch_transfer_idx: ActiveValue::Set(batch_transfer_idx),
                asset_id: ActiveValue::Set(Some(asset_id.clone())),
                transition_type: ActiveValue::Set(Some(transfer_info.main_transition)),
                ..Default::default()
            };
            let asset_transfer_idx = self.database.set_asset_transfer(asset_transfer)?;

            for (outpoint, assignments) in &transfer_info.assignments_spent {
                let txo_idx = input_idx(outpoint)?;
                for assignment in assignments {
                    let db_coloring = DbColoringActMod {
                        txo_idx: ActiveValue::Set(txo_idx),
                        asset_transfer_idx: ActiveValue::Set(asset_transfer_idx),
                        r#type: ActiveValue::Set(ColoringType::Input),
                        assignment: ActiveValue::Set(assignment.clone()),
                    };
                    self.database.set_coloring(db_coloring)?;
                }
            }
            for (assignment, destination) in &transfer_info.change_destinations {
                let db_coloring = DbColoringActMod {
                    txo_idx: ActiveValue::Set(change_idx(destination)?),
                    asset_transfer_idx: ActiveValue::Set(asset_transfer_idx),
                    r#type: ActiveValue::Set(ColoringType::Change),
                    assignment: ActiveValue::Set(assignment.clone()),
                };
                self.database.set_coloring(db_coloring)?;
            }

            // a burn or a link has no recipient, but it gets one transfer row
            if matches!(
                transfer_info.main_transition,
                TypeOfTransition::Burn | TypeOfTransition::Link
            ) {
                let requested_assignment =
                    if transfer_info.main_transition == TypeOfTransition::Burn {
                        Assignment::Fungible(transfer_info.original_assignments_needed.fungible)
                    } else {
                        Assignment::LinkRight
                    };
                let transfer = DbTransferActMod {
                    asset_transfer_idx: ActiveValue::Set(asset_transfer_idx),
                    requested_assignment: ActiveValue::Set(Some(requested_assignment)),
                    incoming: ActiveValue::Set(false),
                    consignment_hash: ActiveValue::Set(consignment_hash.clone()),
                    recipient_encryption: ActiveValue::Set(Encryption::Unsupported),
                    burn_reason: ActiveValue::Set(transfer_info.burn_reason.map(|r| r.to_string())),
                    ..Default::default()
                };
                self.database.set_transfer(transfer)?;
            }

            for recipient in transfer_info.recipients.clone() {
                // the transfer ID on the proxies, only for a proxy recipient
                let proxy_transfer_id = match &sender_pubkey_hex {
                    Some(sender_pk) if !recipient.public_key.is_empty() => {
                        Some(recipient.proxy_ids(sender_pk).1)
                    }
                    _ => None,
                };
                let recipient_pubkey = if recipient.public_key.is_empty() {
                    None
                } else {
                    Some(recipient.public_key.clone())
                };
                // a test mint, with no invoice, pays outputs of the wallet like an inflation
                #[cfg(test)]
                let own_outputs = transfer_info.main_transition == TypeOfTransition::Mint
                    && recipient.transport_endpoints.is_empty();
                #[cfg(not(test))]
                let own_outputs = false;
                let recipient_type = if own_outputs
                    || !matches!(
                        transfer_info.main_transition,
                        TypeOfTransition::Transfer | TypeOfTransition::Mint
                    ) {
                    let LocalRecipientData::Witness(local_witness_data) =
                        &recipient.local_recipient_data
                    else {
                        unreachable!("inflation uses witness recipients")
                    };
                    let vout = local_witness_data.vout;
                    let txo_idx = match self.database.get_txo(&Outpoint {
                        txid: txid.clone(),
                        vout,
                    })? {
                        Some(txo) => txo.idx,
                        None => {
                            let db_utxo = DbTxoActMod {
                                txid: ActiveValue::Set(txid.clone()),
                                vout: ActiveValue::Set(vout),
                                btc_amount: ActiveValue::Set(
                                    local_witness_data.amount_sat.to_string(),
                                ),
                                spent: ActiveValue::Set(false),
                                exists: ActiveValue::Set(false),
                                pending_witness: ActiveValue::Set(false),
                                ..Default::default()
                            };
                            self.database.set_txo(db_utxo)?
                        }
                    };
                    let db_coloring = DbColoringActMod {
                        txo_idx: ActiveValue::Set(txo_idx),
                        asset_transfer_idx: ActiveValue::Set(asset_transfer_idx),
                        r#type: ActiveValue::Set(ColoringType::Issue),
                        assignment: ActiveValue::Set(recipient.assignment.clone()),
                    };
                    self.database.set_coloring(db_coloring)?;
                    Some(RecipientTypeFull::Witness { vout: Some(vout) })
                } else {
                    None
                };

                let transfer = DbTransferActMod {
                    asset_transfer_idx: ActiveValue::Set(asset_transfer_idx),
                    requested_assignment: ActiveValue::Set(Some(recipient.assignment)),
                    incoming: ActiveValue::Set(false),
                    recipient_id: ActiveValue::Set(Some(recipient.recipient_id.clone())),
                    recipient_type: ActiveValue::Set(recipient_type),
                    recipient_pubkey: ActiveValue::Set(recipient_pubkey),
                    consignment_hash: ActiveValue::Set(consignment_hash.clone()),
                    recipient_encryption: ActiveValue::Set(recipient.encryption),
                    proxy_transfer_id: ActiveValue::Set(proxy_transfer_id),
                    invoice_expiration: ActiveValue::Set(recipient.invoice_expiration),
                    ..Default::default()
                };
                let transfer_idx = self.database.set_transfer(transfer)?;
                let has_endpoints = !recipient.transport_endpoints.is_empty();
                for transport_endpoint in recipient.transport_endpoints {
                    self.save_transfer_transport_endpoint(transfer_idx, &transport_endpoint)?;
                }
                // the sender proxy endpoint (where the ACK is collected and the signed TX
                // released) only concerns proxy recipients
                if let (Some(endpoint), true) = (&sender_transport_endpoint, has_endpoints) {
                    let url = self.convert_transport_endpoint_url(endpoint)?;
                    self.save_sender_transport_endpoint(transfer_idx, &url)?;
                }
            }
        }

        for (asset_id, txo_assignments) in extra_allocations {
            let asset_transfer = DbAssetTransferActMod {
                user_driven: ActiveValue::Set(false),
                batch_transfer_idx: ActiveValue::Set(batch_transfer_idx),
                asset_id: ActiveValue::Set(Some(asset_id.clone())),
                transition_type: ActiveValue::Set(Some(TypeOfTransition::Transfer)),
                ..Default::default()
            };
            let asset_transfer_idx = self.database.set_asset_transfer(asset_transfer)?;
            for (outpoint, assignments) in txo_assignments {
                let txo_idx = input_idx(&outpoint)?;
                for (assignment, destination) in assignments {
                    let db_coloring = DbColoringActMod {
                        txo_idx: ActiveValue::Set(txo_idx),
                        asset_transfer_idx: ActiveValue::Set(asset_transfer_idx),
                        r#type: ActiveValue::Set(ColoringType::Input),
                        assignment: ActiveValue::Set(assignment.clone()),
                    };
                    self.database.set_coloring(db_coloring)?;
                    let db_coloring = DbColoringActMod {
                        txo_idx: ActiveValue::Set(change_idx(&destination)?),
                        asset_transfer_idx: ActiveValue::Set(asset_transfer_idx),
                        r#type: ActiveValue::Set(ColoringType::Change),
                        assignment: ActiveValue::Set(assignment),
                    };
                    self.database.set_coloring(db_coloring)?;
                }
            }
        }

        Ok(batch_transfer_idx)
    }

    fn _get_outgoing_batch_transfer(&self, txid: &str) -> Result<Option<DbBatchTransfer>, Error> {
        let db_data = self.database.get_db_data(false)?;
        // a send to oneself shares its txid with the receive transfers: use only the outgoing batch
        for bt in db_data.batch_transfers {
            if bt.txid.as_deref() == Some(txid)
                && !bt.incoming(&db_data.asset_transfers, &db_data.transfers)?
            {
                return Ok(Some(bt));
            }
        }
        Ok(None)
    }

    async fn _update_or_save_transfers(
        &mut self,
        txid: String,
        transfer_info_map: &BTreeMap<String, InfoAssetTransfer>,
        info: &InfoBatchTransfer,
        status: TransferStatus,
        consignment_hashes: &HashMap<String, String>,
        reserved_inputs: &[Outpoint],
        sync_tte_used: bool,
    ) -> Result<i32, Error> {
        let Some(existing) = self._get_outgoing_batch_transfer(&txid)? else {
            let saved = self._save_transfers(
                txid,
                transfer_info_map,
                info.extra_allocations.clone(),
                info.btc_change.clone(),
                status,
                info.min_confirmations,
                info.expiration_timestamp,
                info.created_at,
                info.operation_secret_key.clone(),
                info.sender_transport_endpoint.clone(),
                info.unsigned_psbt.clone(),
                consignment_hashes,
                reserved_inputs,
            );
            return saved.await;
        };
        let mut updated: DbBatchTransferActMod = existing.clone().into();
        updated.status = ActiveValue::Set(status);
        self.database.update_batch_transfer(&mut updated)?;

        // a begin saves the transfers before the consignments are final, so their
        // consignment_hash is None: backfill it now
        for (asset_id, consignment_hash) in consignment_hashes {
            for transfer in self
                .database
                .get_transfers_for_asset(existing.idx, asset_id)?
            {
                if transfer.consignment_hash.is_none() {
                    let mut updated_transfer: DbTransferActMod = transfer.into();
                    updated_transfer.consignment_hash =
                        ActiveValue::Set(Some(consignment_hash.clone()));
                    self.database.update_transfer(&mut updated_transfer)?;
                }
            }
        }

        if sync_tte_used {
            // copy the used flags of the posts to the rows saved at begin; extra allocations have no
            // recipients
            let db_data = self.database.get_db_data(false)?;
            let batch_data =
                existing.get_transfers(&db_data.asset_transfers, &db_data.transfers)?;
            let db_transfers: Vec<&DbTransfer> = batch_data
                .asset_transfers_data
                .iter()
                .flat_map(|a| a.transfers.iter())
                .collect();
            for recipient in transfer_info_map.values().flat_map(|t| &t.recipients) {
                let db_transfer = db_transfers
                    .iter()
                    .find(|t| t.recipient_id.as_deref() == Some(recipient.recipient_id.as_str()))
                    .expect("transfer should be set");
                for (tte, te) in self
                    .database
                    .get_transfer_transport_endpoints_data(db_transfer.idx)?
                    .into_iter()
                    .filter(|(tte, _)| tte.kind == TransportEndpointKind::RecipientProxy)
                {
                    let local_used = recipient
                        .transport_endpoints
                        .iter()
                        .find(|l| l.endpoint == te.endpoint)
                        .is_some_and(|l| l.used);
                    if tte.used != local_used {
                        let mut updated_tte: DbTransferTransportEndpointActMod = tte.into();
                        updated_tte.used = ActiveValue::Set(local_used);
                        self.database
                            .update_transfer_transport_endpoint(&mut updated_tte)?;
                    }
                }
            }
        }
        Ok(existing.idx)
    }

    /// Refuse to end the PSBT of an RGB operation with a vanilla end method.
    pub(crate) fn get_input_unspents(
        &self,
        unspents: &[LocalUnspent],
    ) -> Result<Vec<LocalUnspent>, Error> {
        let mut input_unspents = unspents.to_vec();
        // consider the following UTXOs unspendable:
        // - incoming and pending
        // - outgoing and in initiated or waiting counterparty status
        // - pending incoming witness
        // - pending incoming blinded
        // - inexistent
        input_unspents.retain(|u| {
            !(u.rgb_allocations
                .iter()
                .any(|a| a.incoming && a.status.pending()))
                && !(u.rgb_allocations.iter().any(|a| {
                    !a.incoming && (a.status.initiated() || a.status.waiting_counterparty())
                }))
                && !u.utxo.pending_witness
                && u.pending_blinded == 0
                && u.utxo.exists
        });
        Ok(input_unspents)
    }

    fn _get_transfer_begin_data(
        &mut self,
        fee_rate: u64,
    ) -> Result<(FeeRate, Vec<LocalUnspent>, Vec<LocalUnspent>, RgbRuntime), Error> {
        let fee_rate_checked = self._check_fee_rate(fee_rate)?;

        let db_data = self.database.get_db_data(false)?;

        let utxos = self.database.get_unspent_txos(db_data.txos.clone())?;

        let mut unspents = self.database.get_rgb_allocations(
            utxos,
            Some(db_data.colorings.clone()),
            Some(db_data.batch_transfers.clone()),
            Some(db_data.asset_transfers.clone()),
            Some(db_data.transfers.clone()),
        )?;
        let reserved = self.get_reserved_outpoints()?;
        unspents.retain(|u| !reserved.contains(&u.utxo.outpoint()));

        let input_unspents = self.get_input_unspents(&unspents)?;

        let runtime = self.rgb_runtime()?;

        Ok((fee_rate_checked, unspents, input_unspents, runtime))
    }
}

/// Next connection ID to give.
static NEXT_ONLINE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl Wallet {
    async fn _go_online_wasm(
        &self,
        online_options: &OnlineOptions,
    ) -> Result<(Online, OnlineData), Error> {
        let proxy_auth_keys = parse_proxy_auth_keys(&online_options.proxy_auth_keys)?;
        let indexer_url = online_options.indexer_config.url().to_string();
        let online_id = NEXT_ONLINE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let online = Online { id: online_id };
        let indexer = connect_indexer(
            crate::utils::build_indexer(&indexer_url),
            self.bitcoin_network(),
            "not a valid esplora server",
        )
        .await?;
        indexer.populate_tx_cache(&self.bdk_wallet);
        let evm_chains = self.check_evm_chains(online_options).await?;
        let online_data = OnlineData {
            id: online.id,
            indexer_config: online_options.indexer_config.clone(),
            indexer,
            proxy_auth_keys,
            failed_witness_receive_grace_secs: online_options.failed_witness_receive_grace_secs,
            evm_chains,
            vanilla_sync_lookback: online_options.vanilla_sync_lookback,
        };
        Ok((online, online_data))
    }

    /// Run `call` with `signal`, as [`AbortSignal::run`] does. Use it for every call that fetches,
    /// except the *_end calls. A one-shot call stops only before its end step. After that, it
    /// returns the result of that step.
    pub async fn with_abort<T>(
        &mut self,
        signal: Option<AbortSignal>,
        call: impl AsyncFnOnce(&mut Wallet) -> Result<T, Error>,
    ) -> Result<T, Error> {
        AbortSignal::run(signal, call(self)).await
    }

    async fn check_evm_chains(
        &self,
        online_options: &OnlineOptions,
    ) -> Result<HashMap<u64, EvmChain>, Error> {
        if !self.supports_schema(&AssetSchema::Bfa) {
            return Ok(HashMap::new());
        }
        for (chain_id, evm_chain) in &online_options.evm_chains {
            // with a higher minimum than maximum, no block could be committed to when minting
            if evm_chain.min_mint_lock_blocks > evm_chain.max_mint_lock_blocks {
                return Err(Error::InvalidEvmChain {
                    details: format!(
                        "chain ID {chain_id}: min_mint_lock_blocks ({}) is greater than \
                         max_mint_lock_blocks ({})",
                        evm_chain.min_mint_lock_blocks, evm_chain.max_mint_lock_blocks
                    ),
                });
            }
            let evm_client = EvmClient::new(&evm_chain.rpc_url);
            let actual = evm_client
                .chain_id()
                .await
                .map_err(|e| Error::InvalidEvmRpcUrl {
                    details: e.to_string(),
                })?;
            if actual != *chain_id {
                return Err(Error::EvmChainIdMismatch {
                    expected: *chain_id,
                    actual,
                });
            }
            evm_client.check_mint_support().await?;
            debug!(
                self.logger,
                "EVM RPC endpoint for chain ID {chain_id}: {}",
                evm_client.endpoint()
            );
        }
        Ok(online_options.evm_chains.clone())
    }

    /// Return the existing or freshly generated set of wallet [`Online`] data (wasm32 async).
    ///
    /// See [`OnlineOptions`] for details on the available options.
    pub async fn go_online(&mut self, online_options: OnlineOptions) -> Result<Online, Error> {
        info!(self.logger, "Going online...");
        let online = if let Some(online_data) = &self.online_data {
            let online = Online { id: online_data.id };
            if online_data.indexer_config != online_options.indexer_config {
                let (online, online_data) = self._go_online_wasm(&online_options).await?;
                self.online_data = Some(online_data);
                info!(self.logger, "Went online with new indexer");
                online
            } else {
                self.check_online(online)?;
                // No `..`: a new option must be handled here to compile.
                let OnlineOptions {
                    indexer_config: _,         // unchanged here
                    skip_consistency_check: _, // checked below
                    failed_witness_receive_grace_secs,
                    proxy_auth_keys,
                    evm_chains: _, // checked below
                    vanilla_sync_lookback,
                } = &online_options;
                let proxy_auth_keys = parse_proxy_auth_keys(proxy_auth_keys)?;
                let evm_chains = self.check_evm_chains(&online_options).await?;
                let online_data = self.online_data.as_mut().unwrap();
                online_data.proxy_auth_keys = proxy_auth_keys;
                online_data.failed_witness_receive_grace_secs = *failed_witness_receive_grace_secs;
                online_data.vanilla_sync_lookback = *vanilla_sync_lookback;
                online_data.evm_chains = evm_chains;
                online
            }
        } else {
            let (online, online_data) = self._go_online_wasm(&online_options).await?;
            self.online_data = Some(online_data);
            online
        };
        if !online_options.skip_consistency_check {
            let cp = self.checkpoint("go_online");
            let res = self._check_consistency().await;
            self.commit(cp, res, |_| false).await?;
        }
        info!(self.logger, "Go online completed");
        Ok(online)
    }

    /// Check that the DB matches the RGB stock and BDK.
    async fn _check_consistency(&mut self) -> Result<(), Error> {
        // DB assets must be contracts in the RGB stock
        let contract_ids: HashSet<String> = self
            .rgb_contract_ids()?
            .iter()
            .map(|id| id.to_string())
            .collect();
        if !self
            .database
            .get_asset_ids()?
            .iter()
            .all(|id| contract_ids.contains(id))
        {
            return Err(Error::Inconsistency {
                details: s!("DB assets do not match with ones stored in RGB"),
            });
        }
        // unspent DB TXOs must be in BDK's unspent list after a full scan
        self.sync_wallet(
            SyncOptions {
                keychain: SyncKeychain::Colored,
                strategy: SyncStrategy::FullScan,
            },
            false,
        )
        .await?;
        self.sync_wallet(
            SyncOptions {
                keychain: SyncKeychain::Vanilla {
                    lookback: self.vanilla_sync_lookback(),
                },
                strategy: SyncStrategy::FullScan,
            },
            false,
        )
        .await?;
        let bdk_utxos: HashSet<String> = self
            .bdk_wallet
            .list_unspent()
            .map(|u| u.outpoint.to_string())
            .collect();
        // a recipient can broadcast the TX of a waiting send: skip its inputs
        let db_data = self.database.get_db_data(false)?;
        let mut waiting_txids = HashSet::new();
        for bt in &db_data.batch_transfers {
            if bt.status == TransferStatus::WaitingCounterparty
                && !bt.incoming(&db_data.asset_transfers, &db_data.transfers)?
                && let Some(txid) = &bt.txid
            {
                waiting_txids.insert(txid.clone());
            }
        }
        let skipped: HashSet<String> = self
            .bdk_wallet
            .transactions()
            .filter(|t| waiting_txids.contains(&t.tx_node.txid.to_string()))
            .flat_map(|t| {
                t.tx_node
                    .tx
                    .input
                    .iter()
                    .map(|i| i.previous_output.to_string())
                    .collect::<Vec<_>>()
            })
            .collect();
        let mut spent: Vec<String> = self
            .database
            .iter_txos()?
            .into_iter()
            .filter(|t| !t.spent && t.exists)
            .map(|t| t.outpoint().to_string())
            .filter(|o| !bdk_utxos.contains(o) && !skipped.contains(o))
            .collect();
        if !spent.is_empty() {
            spent.sort();
            spent.dedup();
            return Err(Error::Inconsistency {
                details: format!("spent bitcoins with another wallet: {spent:?}"),
            });
        }
        if self
            .database
            .iter_media()?
            .iter()
            .any(|m| !self.media.borrow().contains_key(&m.digest))
        {
            return Err(Error::Inconsistency {
                details: s!("DB media do not match with the ones stored in media directory"),
            });
        }
        Ok(())
    }

    fn fast_sync_vanilla_spks(&self, lookback: u32) -> HashSet<ScriptBuf> {
        let spk_index = self.bdk_wallet.spk_index();
        let Some(last_revealed) = spk_index.last_revealed_index(KeychainKind::Internal) else {
            return HashSet::new();
        };
        let lookback_anchor = spk_index
            .last_used_index(KeychainKind::Internal)
            .unwrap_or(last_revealed);
        let start = lookback_anchor.saturating_sub(lookback);
        spk_index
            .revealed_keychain_spks(KeychainKind::Internal)
            .filter(|(i, _)| *i >= start && *i <= last_revealed)
            .map(|(_, spk)| spk)
            .collect()
    }

    fn unconfirmed_colored_spks(&self) -> HashSet<ScriptBuf> {
        let spk_index = self.bdk_wallet.spk_index();
        let mut spks: HashSet<ScriptBuf> = HashSet::new();
        for tx in self
            .bdk_wallet
            .transactions()
            .filter(|tx| matches!(tx.chain_position, ChainPosition::Unconfirmed { .. }))
        {
            // one input is enough for the indexer to return the TX info
            for input in tx.tx_node.tx.input.iter() {
                if let Some(((kc, _), txout)) = spk_index.txout(input.previous_output)
                    && kc == KeychainKind::External
                {
                    spks.insert(txout.script_pubkey.clone());
                    break;
                }
            }
        }
        spks
    }

    /// The unconfirmed TXs that pay `keychain` from outside the wallet, per script.
    /// The payer can replace them before they confirm.
    fn incoming_unconfirmed_spk_txids(&self, keychain: KeychainKind) -> Vec<(ScriptBuf, Txid)> {
        let spk_index = self.bdk_wallet.spk_index();
        self.bdk_wallet
            .transactions()
            .filter(|tx| matches!(tx.chain_position, ChainPosition::Unconfirmed { .. }))
            .filter(|tx| {
                tx.tx_node
                    .tx
                    .input
                    .iter()
                    .all(|i| spk_index.txout(i.previous_output).is_none())
            })
            .flat_map(|tx| {
                let txid = tx.tx_node.txid;
                tx.tx_node
                    .tx
                    .output
                    .iter()
                    .filter(|o| {
                        matches!(
                            spk_index.index_of_spk(o.script_pubkey.clone()),
                            Some((kc, _)) if *kc == keychain
                        )
                    })
                    .map(|o| (o.script_pubkey.clone(), txid))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// The `keychain` scripts paid by non-canonical TXs from the last `DROPPED_TX_WATCH_SECS`.
    /// Skips TXs that conflict with a confirmed TX, and their descendants.
    fn non_canonical_txs_spks(&self, keychain: KeychainKind) -> HashSet<ScriptBuf> {
        let spk_index = self.bdk_wallet.spk_index();
        let mut canonical_txids: HashSet<Txid> = HashSet::new();
        let mut confirmed_spends: HashSet<BdkOutPoint> = HashSet::new();
        for tx in self.bdk_wallet.transactions() {
            canonical_txids.insert(tx.tx_node.txid);
            if matches!(tx.chain_position, ChainPosition::Confirmed { .. }) {
                confirmed_spends.extend(tx.tx_node.tx.input.iter().map(|i| i.previous_output));
            }
        }
        let tx_graph = self.bdk_wallet.tx_graph();
        let now = now().unix_timestamp() as u64;
        let mut non_canonical_txs: Vec<_> = tx_graph
            .full_txs()
            .filter(|tx| !canonical_txids.contains(&tx.txid))
            .filter(|tx| {
                // the last time the mempool had or dropped the TX
                let last_known = Ord::max(tx.last_seen, tx_graph.get_last_evicted(tx.txid));
                last_known.is_some_and(|t| now.saturating_sub(t) <= DROPPED_TX_WATCH_SECS)
            })
            .collect();
        let mut dead_txids: HashSet<Txid> = HashSet::new();
        loop {
            let alive = non_canonical_txs.len();
            non_canonical_txs.retain(|tx| {
                let dead = tx.tx.input.iter().any(|i| {
                    confirmed_spends.contains(&i.previous_output)
                        || dead_txids.contains(&i.previous_output.txid)
                });
                if dead {
                    dead_txids.insert(tx.txid);
                }
                !dead
            });
            if non_canonical_txs.len() == alive {
                break;
            }
        }
        non_canonical_txs
            .into_iter()
            .flat_map(|tx| tx.tx.output.clone())
            .map(|o| o.script_pubkey)
            .filter(|spk| {
                matches!(
                    spk_index.index_of_spk(spk.clone()),
                    Some((kc, _)) if *kc == keychain
                )
            })
            .collect()
    }

    /// FastSync one keychain: the colored one if `colored`, else the vanilla one.
    pub(crate) async fn fast_sync(&mut self, colored: bool) -> Result<(), Error> {
        let keychain = if colored {
            SyncKeychain::Colored
        } else {
            SyncKeychain::Vanilla {
                lookback: self.vanilla_sync_lookback(),
            }
        };
        let strategy = SyncStrategy::FastSync;
        self.sync_wallet(SyncOptions { keychain, strategy }, false)
            .await
    }

    pub(crate) async fn sync_wallet(
        &mut self,
        options: SyncOptions,
        include_spent: bool,
    ) -> Result<(), Error> {
        #[cfg(test)]
        crate::utils::INDEXER_SYNCS.set(crate::utils::INDEXER_SYNCS.get() + 1);
        debug!(self.logger, "Syncing {:?}...", options);

        let mut pending_witness_scripts = match options.keychain {
            SyncKeychain::Colored => self._reconcile_pending_witness()?,
            SyncKeychain::Vanilla { .. } => HashMap::new(),
        };
        let kc = match options.keychain {
            SyncKeychain::Colored => KeychainKind::External,
            SyncKeychain::Vanilla { .. } => KeychainKind::Internal,
        };
        // the request builders without a time read std::time, which panics on wasm32
        let start_time = now().unix_timestamp() as u64;
        let latest_checkpoint = self.bdk_wallet.latest_checkpoint();
        let update: Update = match options.strategy {
            SyncStrategy::FullScan => {
                let mut iters = self.bdk_wallet.spk_index().all_unbounded_spk_iters();
                let iter = iters.remove(&kc).expect("keychain must exist");
                let request = FullScanRequest::builder_at(start_time)
                    .chain_tip(latest_checkpoint)
                    .spks_for_keychain(kc, iter);
                self.indexer().full_scan(request).await?.into()
            }
            SyncStrategy::FullSync => {
                let spks: Vec<ScriptBuf> = self
                    .bdk_wallet
                    .spk_index()
                    .revealed_keychain_spks(kc)
                    .map(|(_, spk)| spk)
                    .collect();
                let request = SyncRequest::builder_at(start_time)
                    .chain_tip(latest_checkpoint)
                    .spks(spks)
                    .expected_spk_txids(self.incoming_unconfirmed_spk_txids(kc));
                self.indexer().sync(request).await?.into()
            }
            SyncStrategy::FastSync => {
                let mut spks: HashSet<ScriptBuf> = match options.keychain {
                    SyncKeychain::Colored => pending_witness_scripts
                        .keys()
                        .map(|s| ScriptBuf::from_hex(s).expect("valid script"))
                        .chain(self.unconfirmed_colored_spks())
                        .collect(),
                    SyncKeychain::Vanilla { lookback } => self.fast_sync_vanilla_spks(lookback),
                };
                let expected_spk_txids = self.incoming_unconfirmed_spk_txids(kc);
                spks.extend(expected_spk_txids.iter().map(|(spk, _)| spk.clone()));
                // the indexer can report a dropped TX again
                spks.extend(self.non_canonical_txs_spks(kc));
                let request = SyncRequest::builder_at(start_time)
                    .chain_tip(latest_checkpoint)
                    .spks(spks)
                    .expected_spk_txids(expected_spk_txids);
                self.indexer().sync(request).await?.into()
            }
        };
        self.bdk_wallet
            .apply_update(update)
            .map_err(|e| Error::FailedBdkSync {
                details: e.to_string(),
            })?;
        self.bdk_wallet.persist(&mut self.bdk_database)?;

        if matches!(options.keychain, SyncKeychain::Colored) {
            // run this first, so a new TXO on a script watched again gets flagged
            self.drop_db_txos_of_replaced_txs(&mut pending_witness_scripts)?;
            self.update_db_colored_txos_from_bdk(include_spent, &pending_witness_scripts)?;
        }

        debug!(self.logger, "Synced");
        Ok(())
    }

    /// Whether the BDK wallet holds the TX but does not consider it canonical.
    fn bdk_dropped_tx(&self, txid: &str) -> bool {
        let txid = Txid::from_str(txid).expect("DB holds valid txids");
        self.bdk_wallet.tx_graph().get_tx(txid).is_some() && self.bdk_wallet.get_tx(txid).is_none()
    }

    /// Handle the unspent DB TXOs of TXs the BDK wallet dropped.
    /// Only receive colorings: set `exists` to false. Other colorings: keep the TXO.
    /// No coloring: delete the TXO and watch its pending-witness script again.
    fn drop_db_txos_of_replaced_txs(
        &self,
        pending_witness_scripts: &mut HashMap<String, WatchedWitnessScript>,
    ) -> Result<(), Error> {
        let tx_graph = self.bdk_wallet.tx_graph();
        let canonical_txids: HashSet<Txid> = self
            .bdk_wallet
            .transactions()
            .map(|tx| tx.tx_node.txid)
            .collect();
        let replaced_txos: Vec<DbTxo> = self
            .database
            .iter_txos()?
            .into_iter()
            .filter(|t| t.exists && !t.spent)
            .filter(|t| {
                let txid = Txid::from_str(&t.txid).expect("DB holds valid txids");
                !canonical_txids.contains(&txid) && tx_graph.get_tx(txid).is_some()
            })
            .collect();
        if replaced_txos.is_empty() {
            return Ok(());
        }
        // by TXO, whether all its colorings are receive ones
        let replaced_idxs: HashSet<i32> = replaced_txos.iter().map(|t| t.idx).collect();
        let mut colored_txo_idxs: HashMap<i32, bool> = HashMap::new();
        for coloring in self
            .database
            .iter_colorings()?
            .into_iter()
            .filter(|c| replaced_idxs.contains(&c.txo_idx))
        {
            *colored_txo_idxs.entry(coloring.txo_idx).or_insert(true) &=
                coloring.r#type == ColoringType::Receive;
        }
        for txo in replaced_txos {
            match colored_txo_idxs.get(&txo.idx) {
                Some(true) => {
                    debug!(
                        self.logger,
                        "TXO {} of a dropped TX does not exist anymore",
                        txo.outpoint()
                    );
                    self.database.update_txo(DbTxoActMod {
                        idx: ActiveValue::Set(txo.idx),
                        exists: ActiveValue::Set(false),
                        ..Default::default()
                    })?;
                    continue;
                }
                Some(false) => continue,
                None => {}
            }
            debug!(
                self.logger,
                "Dropping TXO {} of a dropped TX",
                txo.outpoint()
            );
            if txo.pending_witness
                && let Some(txout) = tx_graph.get_txout(txo.outpoint().into())
            {
                let script = txout.script_pubkey.to_hex_string();
                self.database
                    .set_pending_witness_script(DbPendingWitnessScriptActMod {
                        script: ActiveValue::Set(script.clone()),
                    })?;
                pending_witness_scripts
                    .entry(script)
                    .or_insert(WatchedWitnessScript {
                        pending: true,
                        shared: false,
                    });
            }
            self.database.del_txo(txo.idx)?;
        }
        Ok(())
    }

    /// A new TXO that pays one of `pending_witness_scripts` is flagged only if the receive is pending.
    /// The paid script is then dropped. A shared script stays and flags every new TXO.
    /// An output the wallet registered for its own TX is never flagged.
    fn update_db_colored_txos_from_bdk(
        &self,
        include_spent: bool,
        pending_witness_scripts: &HashMap<String, WatchedWitnessScript>,
    ) -> Result<(), Error> {
        let db_txos = self.database.iter_txos()?;

        let db_outpoints: HashSet<String> = db_txos
            .iter()
            .filter(|t| t.exists && (include_spent || !t.spent))
            .map(|u| u.outpoint().to_string())
            .collect();
        let receive_txo_idxs: HashSet<i32> = self
            .database
            .iter_colorings()?
            .into_iter()
            .filter(|c| c.r#type == ColoringType::Receive)
            .map(|c| c.txo_idx)
            .collect();
        let own_outpoints: HashSet<String> = db_txos
            .iter()
            .filter(|t| !t.exists && !receive_txo_idxs.contains(&t.idx))
            .map(|t| t.outpoint().to_string())
            .collect();
        let bdk_utxos: Box<dyn Iterator<Item = LocalOutput>> = if include_spent {
            Box::new(self.bdk_wallet.list_output())
        } else {
            Box::new(self.bdk_wallet.list_unspent())
        };
        let external_bdk_utxos: Vec<LocalOutput> = bdk_utxos
            .filter(|u| u.keychain == KeychainKind::External)
            .collect();

        let new_utxos: Vec<LocalOutput> = external_bdk_utxos
            .clone()
            .into_iter()
            .filter(|u| !db_outpoints.contains(&u.outpoint.to_string()))
            .collect();

        for new_utxo in new_utxos.iter().cloned() {
            let mut new_db_utxo: DbTxoActMod = new_utxo.clone().into();
            let script = new_utxo.txout.script_pubkey.to_hex_string();
            // The wallet's own outputs never pay a watched script.
            if !own_outpoints.contains(&new_utxo.outpoint.to_string())
                && let Some(pws) = pending_witness_scripts.get(&script)
            {
                new_db_utxo.pending_witness = ActiveValue::Set(pws.pending);
                if !pws.shared {
                    self.database.del_pending_witness_script(script)?;
                }
            }
            self.database.set_txo(new_db_utxo.clone())?;
        }

        Ok(())
    }

    /// Sync one keychain with the given [`SyncOptions`] and save new colored UTXOs to the DB.
    /// Call it once per keychain to sync both.
    pub async fn sync(&mut self, online: Online, options: SyncOptions) -> Result<(), Error> {
        let cp = self.checkpoint("sync");
        let res = self._sync(online, options).await;
        self.commit(cp, res, |_| false).await
    }

    /// Sync all revealed scripts of both keychains.
    #[cfg(all(test, target_arch = "wasm32"))]
    pub(crate) async fn full_sync(&mut self, online: Online) -> Result<(), Error> {
        self.sync(
            online.clone(),
            SyncOptions {
                keychain: SyncKeychain::Colored,
                strategy: SyncStrategy::FullSync,
            },
        )
        .await?;
        self.sync(
            online,
            SyncOptions {
                keychain: SyncKeychain::Vanilla { lookback: 20 },
                strategy: SyncStrategy::FullSync,
            },
        )
        .await
    }

    async fn _sync(&mut self, online: Online, options: SyncOptions) -> Result<(), Error> {
        info!(self.logger, "Syncing...");
        self.check_online(online)?;
        self.sync_wallet(options, false).await?;
        info!(self.logger, "Sync completed");
        Ok(())
    }

    async fn _broadcast_tx(&self, tx: BdkTransaction) -> Result<BdkTransaction, Error> {
        crate::abort::check()?;
        fault_point("broadcast")?;
        let txid = tx.compute_txid().to_string();
        #[cfg(test)]
        if MOCK_BROADCAST_FAIL.take() {
            return Err(Error::FailedBroadcast {
                details: s!("mocked broadcast failure"),
            });
        }
        #[cfg(test)]
        crate::utils::BROADCAST_TXIDS.with_borrow_mut(|b| b.push(txid.clone()));
        let indexer = self.indexer();
        let e = match crate::abort::write(async {
            Ok::<_, IndexerError>(indexer.broadcast(&tx).await)
        })
        .await
        {
            Ok(Ok(())) => {
                debug!(self.logger, "Broadcasted TX with ID '{}'", txid);
                fault_point("broadcast_sent")?;
                return Ok(tx);
            }
            Ok(Err(e)) => {
                if let Some(err) = broadcast_fee_error(&e, &txid) {
                    return Err(err);
                }
                IndexerError::from(e)
            }
            // a cut broadcast may have reached the indexer
            Err(e) => e,
        };
        if crate::abort::shield(indexer.get_tx_confirmations(&txid))
            .await?
            .is_none()
        {
            return Err(Error::FailedBroadcast {
                details: e.to_string(),
            });
        }
        Ok(tx)
    }

    async fn _broadcast_psbt(&mut self, signed_psbt: Psbt) -> Result<BdkTransaction, Error> {
        let tx = signed_psbt.extract_tx().map_err(InternalError::from)?;
        self._broadcast_signed_tx(tx).await
    }

    async fn _broadcast_signed_tx(&mut self, tx: BdkTransaction) -> Result<BdkTransaction, Error> {
        let tx = self._broadcast_tx(tx).await?;
        #[cfg(test)]
        self.broadcast_txs.push(tx.clone());

        // Apply the broadcast TX to BDK so its outputs are visible without a sync.
        // Esplora's sync uses second-resolution timestamps for evictions. Advance the local
        // observation by one second so a same-second "not indexed yet" eviction cannot make the
        // transaction non-canonical.
        let last_seen = (now().unix_timestamp() as u64).saturating_add(1);
        self.bdk_wallet
            .apply_unconfirmed_txs([(tx.clone(), last_seen)]);
        fault_point("after_broadcast")?;
        self.bdk_wallet.persist(&mut self.bdk_database)?;

        // Register the new colored outputs (e.g. the change) in the DB.
        let pending_witness_scripts = self._reconcile_pending_witness()?;
        self.update_db_colored_txos_from_bdk(false, &pending_witness_scripts)?;

        for input in &tx.input {
            if let Some(db_txo) = self
                .database
                .get_txo(&Outpoint::from(input.previous_output))?
            {
                let mut db_txo: DbTxoActMod = db_txo.into();
                db_txo.spent = ActiveValue::Set(true);
                self.database.update_txo(db_txo)?;
            }
        }
        // the inputs are spent: release the colored reservations
        self.database
            .del_colored_reserved_txos_by_outpoints(&tx_inputs(&tx))?;

        Ok(tx)
    }

    fn _record_vanilla_begin(
        &self,
        psbt: &Psbt,
        r#type: WalletTransactionType,
    ) -> Result<(), Error> {
        let txid = psbt.unsigned_tx.compute_txid().to_string();
        // A second begin of the same PSBT and type reuses the row.
        let idx = match self.database.get_wallet_transaction_by_txid(&txid)? {
            Some(wt) if wt.r#type != r#type => return Err(Error::WrongOperation { txid }),
            Some(wt) => wt.idx,
            None => self
                .database
                .set_wallet_transaction(DbWalletTransactionActMod {
                    txid: ActiveValue::Set(txid),
                    r#type: ActiveValue::Set(r#type),
                })?,
        };
        // An input that another operation reserved keeps that reservation.
        let reserved: HashSet<Outpoint> = self
            .database
            .iter_reserved_txos()?
            .into_iter()
            .map(Outpoint::from)
            .collect();
        let mut inputs = tx_inputs(&psbt.unsigned_tx);
        inputs.retain(|i| !reserved.contains(i));
        self.database.set_reserved_txos(inputs, Some(idx), None)?;
        self.update_backup_info(false)?;
        Ok(())
    }

    /// End a vanilla operation without a sync: apply the broadcast TX locally.
    async fn _end_vanilla(
        &mut self,
        signed_psbt: String,
        r#type: WalletTransactionType,
    ) -> Result<BdkTransaction, Error> {
        let signed_psbt = Psbt::from_str(&signed_psbt)?;
        self._check_vanilla_end(&signed_psbt, r#type)?;
        // Register the created UTXOs before broadcast.
        if r#type == WalletTransactionType::CreateUtxos {
            let txid = signed_psbt.unsigned_tx.compute_txid().to_string();
            for (vout, out) in signed_psbt.unsigned_tx.output.iter().enumerate() {
                if let Some((KeychainKind::External, _)) = self
                    .bdk_wallet
                    .spk_index()
                    .index_of_spk(out.script_pubkey.clone())
                {
                    self.register_own_txo(&txid, vout as u32, out.value.to_sat())?;
                }
            }
        }
        let tx = self._broadcast_psbt(signed_psbt).await?;
        let txid = tx.compute_txid().to_string();
        if let Some(wt) = self.database.get_wallet_transaction_by_txid(&txid)? {
            self.database
                .del_reserved_txos_for_wallet_transaction(wt.idx)?;
        }
        self.update_backup_info(false)?;
        Ok(tx)
    }

    /// Check that a begin recorded the PSBT for the given vanilla operation.
    /// A dry run records nothing, so its PSBT is unknown.
    fn _check_vanilla_end(&self, psbt: &Psbt, r#type: WalletTransactionType) -> Result<(), Error> {
        let bdk_txid = psbt.unsigned_tx.compute_txid();
        let txid = bdk_txid.to_string();
        // an end or a refresh keeps only the consignments of an RGB operation, and its batch
        if self.transfer_artifacts.contains_key(&txid)
            || self._get_outgoing_batch_transfer(&txid)?.is_some()
        {
            return Err(Error::WrongOperation { txid });
        }
        match self.database.get_wallet_transaction_by_txid(&txid)? {
            Some(t) if t.r#type != r#type => Err(Error::WrongOperation { txid }),
            Some(_) => Ok(()),
            None => Err(Error::UnknownTransfer { txid }),
        }
    }

    /// Create new UTXOs.
    ///
    /// This calls [`create_utxos_begin`](Wallet::create_utxos_begin), signs the resulting PSBT and
    /// finally calls [`create_utxos_end`](Wallet::create_utxos_end).
    ///
    /// `exact` works as in [`create_utxos_begin`](Wallet::create_utxos_begin).
    ///
    /// A wallet with private keys is required.
    pub async fn create_utxos(
        &mut self,
        online: Online,
        up_to: bool,
        exact: bool,
        num: Option<u8>,
        size: Option<u32>,
        fee_rate: u64,
        skip_sync: bool,
    ) -> Result<u8, Error> {
        let cp = self.checkpoint("create_utxos");
        let on_drop = self.rollback_on_drop(cp);
        let res = self
            ._create_utxos(online, up_to, exact, num, size, fee_rate, skip_sync)
            .await;
        let cp = on_drop.disarm();
        crate::abort::shield(self.commit(cp, res, |_| false)).await
    }

    async fn _create_utxos(
        &mut self,
        online: Online,
        up_to: bool,
        exact: bool,
        num: Option<u8>,
        size: Option<u32>,
        fee_rate: u64,
        skip_sync: bool,
    ) -> Result<u8, Error> {
        info!(self.logger, "Creating UTXOs...");
        self._check_xprv()?;
        let psbt = self
            ._create_utxos_begin(online, up_to, exact, num, size, fee_rate, skip_sync, false)
            .await?;
        let signed_psbt = self.sign_psbt(psbt, None)?;
        let res = crate::abort::end(self._create_utxos_end(online, signed_psbt)).await?;
        info!(self.logger, "Create UTXOs completed");
        Ok(res)
    }

    /// Prepare a transaction to create new UTXOs for RGB allocations (wasm32 async).
    ///
    /// If `dry_run` is true, the wallet records no pending operation and reserves no inputs.
    /// It does not change its backup info.
    /// [`create_utxos_end`](Wallet::create_utxos_end) refuses the PSBT with [`Error::UnknownTransfer`].
    ///
    /// If `exact` is true, the PSBT creates exactly the requested number of UTXOs of `size` sats.
    /// The funds must pay for all the UTXOs and the fee. If they do not, the call fails with
    /// [`Error::InsufficientBitcoins`] and reserves and records nothing. `needed` includes the fee.
    /// If no vanilla UTXO is free, `needed` is the amount one vanilla UTXO must hold. If `exact` is
    /// false, the PSBT creates as many of these UTXOs as the funds allow. When `up_to` is true, the
    /// requested number is `num` less the UTXOs that can take an allocation. If that number is zero
    /// or less, the call fails with [`Error::AllocationsAlreadyAvailable`] in both modes. A dry run
    /// checks an exact request in the same way.
    ///
    /// Unless `dry_run` is true, sign the returned PSBT separately and then give it to
    /// [`create_utxos_end`](Wallet::create_utxos_end).
    ///
    /// This doesn't require the wallet to have private keys.
    ///
    /// Returns a PSBT ready to be signed.
    pub async fn create_utxos_begin(
        &mut self,
        online: Online,
        up_to: bool,
        exact: bool,
        num: Option<u8>,
        size: Option<u32>,
        fee_rate: u64,
        skip_sync: bool,
        dry_run: bool,
    ) -> Result<String, Error> {
        let cp = self.checkpoint("create_utxos_begin");
        let res = self
            ._create_utxos_begin(
                online, up_to, exact, num, size, fee_rate, skip_sync, dry_run,
            )
            .await;
        self.commit(cp, res, |_| false).await
    }

    async fn _create_utxos_begin(
        &mut self,
        online: Online,
        up_to: bool,
        exact: bool,
        num: Option<u8>,
        size: Option<u32>,
        fee_rate: u64,
        skip_sync: bool,
        dry_run: bool,
    ) -> Result<String, Error> {
        info!(self.logger, "Creating UTXOs (begin)...");
        self.check_online(online)?;
        let fee_rate_checked = self._check_fee_rate(fee_rate)?;

        if !skip_sync {
            self.fast_sync(false).await?;
        }

        let unspent_txos = self.database.get_unspent_txos(vec![])?;
        let unspents = self
            .database
            .get_rgb_allocations(unspent_txos, None, None, None, None)?;

        let mut utxos_to_create = num.unwrap_or(UTXO_NUM);
        if up_to {
            // the count of allocatable UTXOs can exceed u8::MAX
            let allocatable = self.get_available_allocations(unspents, &[], None)?.len();
            if allocatable >= utxos_to_create as usize {
                return Err(Error::AllocationsAlreadyAvailable);
            }
            utxos_to_create -=
                u8::try_from(allocatable).expect("allocatable count cannot exceed u8::MAX");
        }
        debug!(self.logger, "Will try to create {} UTXOs", utxos_to_create);

        let reserved = self.get_reserved_vanilla_outpoints()?;
        let (inputs, usable_btc_amount) = self
            .internal_unspents()
            .filter(|u| !reserved.contains(&u.outpoint))
            .try_fold((vec![], 0u64), |(mut inputs, sum), u| {
                inputs.push(u.outpoint);
                let sum =
                    sum.checked_add(u.txout.value.to_sat())
                        .ok_or_else(|| Error::Internal {
                            details: s!("total UTXO value cannot exceed u64::MAX"),
                        })?;
                Ok::<_, Error>((inputs, sum))
            })?;
        let utxo_size = size.unwrap_or(UTXO_SIZE);
        if utxo_size == 0 {
            return Err(Error::InvalidAmountZero);
        }
        let possible_utxos = usable_btc_amount / utxo_size as u64;
        let max_possible_utxos: u8 = if possible_utxos > u8::MAX as u64 {
            u8::MAX
        } else {
            possible_utxos as u8
        };
        let mut btc_needed: u64 = (utxo_size as u64 * utxos_to_create as u64) + 1000;
        let mut btc_available: u64 = 0;
        let num_try_creating = if exact {
            utxos_to_create
        } else {
            min(utxos_to_create, max_possible_utxos)
        };
        let mut addresses = vec![];
        for _i in 0..num_try_creating {
            addresses.push(
                self.get_output_address(KeychainKind::External)?
                    .script_pubkey(),
            );
        }
        let change = self.vanilla_change()?;
        if exact && !addresses.is_empty() && inputs.is_empty() {
            // BDK needs an input to compute the amount: assume one of the internal keychain
            let output = addresses
                .iter()
                .map(|spk| TxOut {
                    value: BdkAmount::from_sat(utxo_size as u64),
                    script_pubkey: spk.clone(),
                })
                .collect();
            let tx = BdkTransaction {
                version: BdkTxVersion::TWO,
                lock_time: BdkLockTime::ZERO,
                input: vec![],
                output,
            };
            let satisfaction = self
                .bdk_wallet
                .public_descriptor(KeychainKind::Internal)
                .max_weight_to_satisfy()
                .map_err(|e| Error::Internal {
                    details: e.to_string(),
                })?;
            return Err(Error::InsufficientBitcoins {
                needed: utxo_size as u64 * addresses.len() as u64
                    + (fee_rate_checked * tx.weight()).to_sat()
                    + (fee_rate_checked * (TxIn::default().segwit_weight() + satisfaction))
                        .to_sat(),
                available: 0,
            });
        }
        while !addresses.is_empty() {
            match self._create_split_tx(
                &inputs,
                &addresses,
                utxo_size,
                fee_rate_checked,
                change.clone(),
            ) {
                Ok(psbt) => {
                    if !dry_run {
                        self._record_vanilla_begin(&psbt, WalletTransactionType::CreateUtxos)?;
                    }
                    info!(self.logger, "Create UTXOs (begin) completed");
                    return Ok(psbt.to_string());
                }
                Err(e) => {
                    (btc_needed, btc_available) = match e {
                        bdk_wallet::error::CreateTxError::CoinSelection(InsufficientFunds {
                            needed,
                            available,
                        }) => (needed.to_sat(), available.to_sat()),
                        bdk_wallet::error::CreateTxError::OutputBelowDustLimit(_) => {
                            return Err(Error::OutputBelowDustLimit);
                        }
                        _ => {
                            return Err(Error::Internal {
                                details: e.to_string(),
                            });
                        }
                    };
                    if exact {
                        break;
                    }
                    addresses.pop()
                }
            };
        }
        Err(Error::InsufficientBitcoins {
            needed: btc_needed,
            available: btc_available,
        })
    }

    /// Broadcast the provided PSBT to create new UTXOs (wasm32 async).
    ///
    /// The provided PSBT, prepared with the [`create_utxos_begin`](Wallet::create_utxos_begin)
    /// function, needs to have already been signed.
    ///
    /// This doesn't require the wallet to have private keys.
    ///
    /// The wallet does not sync: it applies the broadcast TX locally.
    ///
    /// Returns the number of created UTXOs.
    pub async fn create_utxos_end(
        &mut self,
        online: Online,
        signed_psbt: String,
    ) -> Result<u8, Error> {
        let cp = self.checkpoint("create_utxos_end");
        let res = self._create_utxos_end(online, signed_psbt).await;
        self.commit(cp, res, |_| false).await
    }

    async fn _create_utxos_end(
        &mut self,
        online: Online,
        signed_psbt: String,
    ) -> Result<u8, Error> {
        info!(self.logger, "Creating UTXOs (end)...");
        self.check_online(online)?;

        let tx = self
            ._end_vanilla(signed_psbt, WalletTransactionType::CreateUtxos)
            .await?;
        let txid = tx.compute_txid();
        let num_utxos_created = self
            .bdk_wallet
            .list_unspent()
            .filter(|u| u.outpoint.txid == txid && u.keychain == KeychainKind::External)
            .count() as u8;

        info!(self.logger, "Create UTXOs (end) completed");
        Ok(num_utxos_created)
    }

    /// The index of the TXO at `outpoint`, syncing the wallet first if it's not known yet.
    async fn get_or_sync_txo_idx(&mut self, outpoint: &Outpoint) -> Result<i32, Error> {
        if let Some(txo) = self.database.get_txo(outpoint)? {
            return Ok(txo.idx);
        }
        self.sync_wallet(
            SyncOptions {
                keychain: SyncKeychain::Colored,
                strategy: SyncStrategy::FastSync,
            },
            true,
        )
        .await?;
        Ok(self
            .database
            .get_txo(outpoint)?
            .ok_or(InternalError::Unexpected)?
            .idx)
    }

    /// Async version of `_prepare_rgb_psbt` for wasm32.
    ///
    /// Mirrors the native `_prepare_rgb_psbt` but stores consignment bytes and transfer info
    /// in `self.transfer_artifacts` instead of the filesystem, and uses
    /// `_get_reject_list_async` instead of `_get_reject_list`.
    async fn _prepare_rgb_psbt_wasm(
        &mut self,
        psbt: &mut Psbt,
        transfer_info_map: &mut BTreeMap<String, InfoAssetTransfer>,
        txid_key: &str,
        donation: bool,
        unspents: Vec<LocalUnspent>,
        runtime: &mut RgbRuntime,
        min_confirmations: u8,
        expiration_timestamp: Option<i64>,
        btc_change: Option<BtcChange>,
        rejected: &mut HashSet<Opout>,
        reject_lists: &mut RejectLists,
    ) -> Result<Option<Vec<u8>>, Error> {
        let prev_outputs = psbt
            .unsigned_tx
            .input
            .iter()
            .map(|txin| txin.previous_output)
            .collect::<HashSet<OutPoint>>();

        let input_outpoints: Vec<Outpoint> =
            prev_outputs.iter().map(|o| Outpoint::from(*o)).collect();

        // prefer empty UTXOs, then those due to receive allocations, each by fewest slots taken
        let mut change_utxos =
            self.get_available_allocations(&*unspents, &input_outpoints, Some(u32::MAX))?;
        change_utxos.sort_by_key(|u| {
            let rank = if u.rgb_allocations.is_empty() {
                0
            } else if u.rgb_allocations.iter().any(|a| a.future()) {
                1
            } else {
                2
            };
            (rank, u.rgb_allocations.len() + u.pending_blinded as usize)
        });
        let mut change_slots = ChangeSlots::new(
            btc_change.is_some(),
            &change_utxos,
            self.max_allocations_per_utxo() as usize,
            max_utxo_asset_allocations(),
        );

        let mut asset_beneficiaries = bmap![];
        let mut extra_state =
            HashMap::<ContractId, Vec<(BdkOutPoint, Opout, AllocatedState)>>::new();
        let mut input_opouts: HashMap<ContractId, HashMap<Opout, AllocatedState>> = HashMap::new();
        for (asset_id, transfer_info) in transfer_info_map.iter_mut() {
            let asset_utxos = transfer_info.asset_spend.input_outpoints.iter().cloned();
            let mut all_opout_state_vec = Vec::new();
            for (explicit_seal, opout_state_map) in runtime.contract_assignments_for(
                transfer_info.asset_info.contract_id,
                asset_utxos.clone(),
            )? {
                all_opout_state_vec.extend(
                    opout_state_map
                        .into_iter()
                        .map(|(o, s)| (explicit_seal.to_outpoint(), o, s)),
                );
            }

            all_opout_state_vec.sort_by_key(|(_, _, state)| state_amount(state));

            let mut inputs_added = AssignmentsCollection::default();
            let mut asset_transition_builder = runtime.transition_builder(
                transfer_info.asset_info.contract_id,
                transfer_info.main_transition.clone().type_name(),
            )?;
            // the main transition only takes some assignment types as inputs and assignments:
            // the others are moved by a transition of their default type in the same bundle
            let schema = runtime.contract_schema(transfer_info.asset_info.contract_id)?;
            let main_schema = &schema
                .transitions
                .get(&asset_transition_builder.transition_type())
                .expect("main transition missing from the schema")
                .transition_schema;
            let main_input_types: HashSet<AssignmentType> =
                main_schema.inputs.keys().copied().collect();
            let main_assignment_types: HashSet<AssignmentType> =
                main_schema.assignments.keys().copied().collect();
            let mut main_inputs = vec![];
            let mut main_used = false;
            let mut side_transfers: BTreeMap<AssignmentType, SideTransfer> = BTreeMap::new();
            // a retry raises the need, but the transition spends no more mint rights than asked
            let inputs_needed = AssignmentsCollection {
                mint: transfer_info.original_assignments_needed.mint,
                ..transfer_info.assignments_needed.clone()
            };
            for (outpoint, opout, state) in all_opout_state_vec {
                let mut should_add_as_input = !rejected.contains(&opout);
                if should_add_as_input {
                    should_add_as_input =
                        inputs_added.opout_contributes(&opout, &state, &inputs_needed);
                }
                if !should_add_as_input {
                    extra_state
                        .entry(transfer_info.asset_info.contract_id)
                        .or_default()
                        .push((outpoint, opout, state.clone()));
                    continue;
                }

                inputs_added.add_opout_state(&opout, &state);
                transfer_info
                    .assignments_spent
                    .entry(outpoint)
                    .or_default()
                    .push(Assignment::from_opout_and_state(opout, &state));
                if main_input_types.contains(&opout.ty) {
                    main_inputs.push((opout, state.clone()));
                } else {
                    side_transfers
                        .entry(opout.ty)
                        .or_default()
                        .inputs
                        .push((opout, state.clone()));
                }
                input_opouts
                    .entry(transfer_info.asset_info.contract_id)
                    .or_default()
                    .insert(opout, state);
            }
            // the inputs left after excluding the rejected ones may not cover what the operation
            // needs, as for a rejected link right: selecting inputs again would select it again,
            // as it's the only one
            if !inputs_added.enough(&transfer_info.original_assignments_needed) {
                return Err(Error::InsufficientAssignments {
                    asset_id: asset_id.clone(),
                    available: inputs_added,
                });
            }

            let mut beneficiaries = vec![];
            for recipient in &transfer_info.recipients {
                let seal: BuilderSeal<GraphSeal> = match &recipient.local_recipient_data {
                    LocalRecipientData::Blind(secret_seal) => BuilderSeal::Concealed(*secret_seal),
                    LocalRecipientData::Witness(witness_data) => {
                        let graph_seal = if let Some(blinding) = witness_data.blinding {
                            GraphSeal::with_blinded_vout(witness_data.vout, blinding)
                        } else {
                            GraphSeal::new_random_vout(witness_data.vout)
                        };
                        BuilderSeal::Revealed(graph_seal)
                    }
                };

                beneficiaries.push(seal);

                let (ty, state) = match &recipient.assignment {
                    Assignment::Fungible(amt) => (OS_ASSET, Amount::from(*amt).into()),
                    Assignment::InflationRight(amt) => (OS_INFLATION, Amount::from(*amt).into()),
                    Assignment::LinkRight => (OS_LINK, AllocatedState::Void),
                    Assignment::MintRight => (OS_MINT, AllocatedState::Void),
                    Assignment::NonFungible => (OS_ASSET, main_inputs[0].1.clone()),
                    Assignment::Any => unreachable!(),
                };
                asset_transition_builder = add_or_side_output(
                    asset_transition_builder,
                    &main_assignment_types,
                    &mut main_used,
                    &mut side_transfers,
                    ty,
                    seal,
                    state,
                )?;
            }

            let change = inputs_added.change(&transfer_info.original_assignments_needed);

            if change != AssignmentsCollection::default() {
                let mut change_outputs: Vec<(AssignmentType, AllocatedState, Assignment)> = vec![];
                if change.fungible > 0 {
                    change_outputs.push((
                        OS_ASSET,
                        Amount::from(change.fungible).into(),
                        Assignment::Fungible(change.fungible),
                    ));
                }
                if change.inflation > 0 {
                    change_outputs.push((
                        OS_INFLATION,
                        Amount::from(change.inflation).into(),
                        Assignment::InflationRight(change.inflation),
                    ));
                }
                for _ in 0..change.mint {
                    change_outputs.push((OS_MINT, AllocatedState::Void, Assignment::MintRight));
                }
                for (ty, state, assignment) in change_outputs {
                    // each allocation of the change takes its own slot
                    let (destination, seal) = self.take_change_seal(
                        &mut change_slots,
                        &btc_change,
                        asset_id,
                        u128::from(assignment.main_amount()),
                        ty == OS_MINT,
                    )?;
                    transfer_info
                        .change_destinations
                        .push((assignment, destination));
                    // split the inputs into change and the burn amount, sealed to an outpoint
                    // this TX spends; the main transition spends that split output
                    if !main_assignment_types.contains(&ty) && main_input_types.contains(&ty) {
                        let side = side_transfers.entry(ty).or_default();
                        if side.split.is_none() {
                            let (split_inputs, rest): (Vec<_>, Vec<_>) =
                                main_inputs.into_iter().partition(|(o, _)| o.ty == ty);
                            main_inputs = rest;
                            let inputs_amount: u64 =
                                split_inputs.iter().map(|(_, s)| state_amount(s)).sum();
                            let needed = inputs_amount
                                .checked_sub(state_amount(&state))
                                .ok_or(InternalError::Unexpected)?;
                            side.inputs.extend(split_inputs);
                            let split_seal =
                                GraphSeal::rand_from(psbt.unsigned_tx.input[0].previous_output);
                            side.split = Some((split_seal, needed));
                            side.outputs.push((
                                BuilderSeal::Revealed(split_seal),
                                Amount::from(needed).into(),
                            ));
                        }
                    }
                    asset_transition_builder = add_or_side_output(
                        asset_transition_builder,
                        &main_assignment_types,
                        &mut main_used,
                        &mut side_transfers,
                        ty,
                        BuilderSeal::Revealed(seal),
                        state,
                    )?;
                }
            };

            // the transitions moving the assignment types the main transition doesn't, before
            // the main one, which may spend the output of a split
            for (ty, side) in side_transfers {
                let transition_type = schema.default_transition_for_assignment(&ty);
                let max_inputs = schema
                    .transitions
                    .get(&transition_type)
                    .expect("default transition missing from the schema")
                    .transition_schema
                    .inputs
                    .get(&ty)
                    .map(|o| o.max_value() as usize)
                    .unwrap_or(usize::MAX);
                let chunks =
                    side_transition_chunks(side.inputs.len(), side.outputs.len(), max_inputs)
                        .ok_or_else(|| Error::Internal {
                            details: format!("not enough outputs to move assignments of type {ty}"),
                        })?;
                let builder = runtime.transition_builder_raw(
                    transfer_info.asset_info.contract_id,
                    transition_type,
                )?;
                let mut inputs = side.inputs.into_iter();
                let mut outputs = side.outputs.into_iter();
                for chunk in 0..chunks {
                    let mut side_builder = builder.clone();
                    for (opout, state) in inputs.by_ref().take(max_inputs) {
                        side_builder = side_builder.add_input(opout, state)?;
                    }
                    let n_out = if chunk + 1 == chunks { usize::MAX } else { 1 };
                    for (seal, state) in outputs.by_ref().take(n_out) {
                        side_builder = side_builder.add_owned_state_raw(ty, seal, state)?;
                    }
                    let side_transition = side_builder.complete_transition()?;
                    if let Some((split_seal, needed)) = side.split
                        && let Some(no) = side_transition.assignments.get(&ty).and_then(|a| {
                            a.as_fungible()
                                .iter()
                                .position(|a| a.revealed_seal() == Some(split_seal))
                        })
                    {
                        main_inputs.push((
                            Opout::new(side_transition.id(), ty, no as u16),
                            Amount::from(needed).into(),
                        ));
                    }
                    psbt.push_rgb_transition(side_transition)
                        .map_err(InternalError::from)?;
                }
            }
            for (opout, state) in main_inputs {
                asset_transition_builder = asset_transition_builder.add_input(opout, state)?;
            }

            if transfer_info.main_transition == TypeOfTransition::Inflate {
                let inflation = transfer_info.original_assignments_needed.inflation;
                main_used = true;
                asset_transition_builder = asset_transition_builder
                    .add_global_state(RGB_GLOBAL_ISSUED_SUPPLY, Amount::from(inflation))
                    .unwrap()
                    .add_metadata(
                        RGB_METADATA_ALLOWED_INFLATION,
                        Amount::from(change.inflation),
                    )
                    .unwrap();
            }
            if transfer_info.main_transition == TypeOfTransition::Burn {
                let burn = transfer_info.original_assignments_needed.fungible;
                main_used = true;
                asset_transition_builder = asset_transition_builder
                    .add_global_state(RGB_GLOBAL_BURNED_ASSET, Amount::from(burn))
                    .unwrap();
                if let Some(burn_reason) = transfer_info.burn_reason {
                    asset_transition_builder = asset_transition_builder
                        .add_global_state(RGB_GLOBAL_BURN_REASON, burn_reason)?;
                }
            }
            if transfer_info.main_transition == TypeOfTransition::Link {
                let linked_to_contract =
                    transfer_info.linked_to_contract.ok_or(Error::Internal {
                        details: s!("link transfer is missing the contract to link to"),
                    })?;
                main_used = true;
                asset_transition_builder = asset_transition_builder
                    .add_global_state(RGB_GLOBAL_LINKED_TO_CONTRACT, linked_to_contract)?;
            }
            if transfer_info.main_transition == TypeOfTransition::Mint {
                let before_block = transfer_info.before_block.ok_or(Error::Internal {
                    details: s!("mint transfer is missing the external chain block"),
                })?;
                #[allow(unused_mut)]
                let mut minted: u64 = transfer_info
                    .recipients
                    .iter()
                    .map(|r| r.assignment.main_amount())
                    .sum();
                // test mock: the minter keeps `kept` more of the mint
                #[cfg(test)]
                if let Some(kept) = MOCK_MINT_KEPT_AMOUNT.take() {
                    asset_transition_builder = asset_transition_builder.add_owned_state_raw(
                        OS_ASSET,
                        BuilderSeal::Revealed(GraphSeal::new_random_vout(0)),
                        Amount::from(kept).into(),
                    )?;
                    minted += kept;
                }
                main_used = true;
                asset_transition_builder = asset_transition_builder
                    .add_global_state(RGB_GLOBAL_ISSUED_SUPPLY, Amount::from(minted))
                    .unwrap()
                    .add_metadata("beforeBlock", rgbstd::stl::BlockNumber::from(before_block))
                    .unwrap();
            }

            // a transition must spend something: skip a main transition that spends and does
            // nothing (a transfer of rights only, which side transitions move)
            if asset_transition_builder.has_inputs() {
                let transition = asset_transition_builder.complete_transition()?;
                #[cfg(test)]
                let transition = mock_spam_recipient_assignments(transition);
                #[cfg(test)]
                mock_spam_hidden_spends(psbt, &transition);
                psbt.push_rgb_transition(transition)
                    .map_err(InternalError::from)?;
            } else if main_used {
                return Err(Error::Internal {
                    details: s!("main transition assigning or recording state without inputs"),
                });
            }
            asset_beneficiaries.insert(asset_id.clone(), beneficiaries);
        }

        for id in runtime.contracts_assigning(prev_outputs.clone())? {
            let asset_utxos = transfer_info_map
                .get(&id.to_string())
                .map(|t| &t.asset_spend.input_outpoints);
            let state = runtime.contract_assignments_for(id, prev_outputs.clone())?;
            let entry = extra_state.entry(id).or_default();
            for (explicit_seal, opout_state_map) in state {
                // a batch asset moves the allocations on its own inputs: extra transitions move the others
                if asset_utxos.is_some_and(|u| u.contains(&explicit_seal.to_outpoint().into())) {
                    continue;
                }
                entry.extend(
                    opout_state_map
                        .into_iter()
                        .map(|(o, s)| (explicit_seal.to_outpoint(), o, s)),
                );
            }
        }

        let mut extra_allocations = ExtraAllocations::new();
        // Push all extra transitions at once. One push per transition rewrites the contract consumers each time.
        let mut extra_transitions = vec![];
        for (cid, opout_state_map) in extra_state {
            let schema = runtime.contract_schema(cid)?;
            // Load one builder per transition type and clone it for each allocation. Each load reads the contract schema rules.
            let mut builders: HashMap<TransitionType, TransitionBuilder> = HashMap::new();
            for (outpoint, opout, state) in opout_state_map {
                let transition_type = schema.default_transition_for_assignment(&opout.ty);
                let mut extra_builder = match builders.entry(transition_type) {
                    Entry::Occupied(entry) => entry.get().clone(),
                    Entry::Vacant(entry) => entry
                        .insert(runtime.transition_builder_raw(cid, transition_type)?)
                        .clone(),
                };
                let assignment = Assignment::from_opout_and_state(opout, &state);
                let (destination, seal) = self.take_change_seal(
                    &mut change_slots,
                    &btc_change,
                    &cid.to_string(),
                    u128::from(assignment.main_amount()),
                    opout.ty == OS_MINT,
                )?;
                extra_builder = extra_builder
                    .add_input(opout, state.clone())?
                    .add_owned_state_raw(opout.ty, seal, state)?;
                let extra_transition = extra_builder.complete_transition()?;
                extra_allocations
                    .entry(cid.to_string())
                    .or_default()
                    .entry(outpoint)
                    .or_default()
                    .push((assignment, destination));
                extra_transitions.push(extra_transition);
            }
        }
        psbt.push_rgb_transitions(extra_transitions)
            .map_err(InternalError::from)?;

        psbt.set_opret_host();
        let entropy = SysRng
            .try_next_u64()
            .expect("OS randomness source unavailable");
        let opret_idx = psbt
            .unsigned_tx
            .output
            .iter()
            .position(|o| o.script_pubkey.is_op_return())
            .expect("psbt should have an op_return output");
        psbt.outputs[opret_idx]
            .set_mpc_entropy(entropy)
            .map_err(InternalError::from)?;

        psbt.set_rgb_close_method(CloseMethod::OpretFirst);
        let fascia = psbt.rgb_commit().map_err(|e| Error::Internal {
            details: e.to_string(),
        })?;
        let entropy = psbt
            .outputs
            .iter()
            .find_map(|o| o.mpc_entropy())
            .expect("commit sets the entropy");
        strip_rgb_data(psbt);
        check_psbt_parsable(psbt)?;

        let witness_txid = psbt.get_txid();

        let fascia_bytes = fascia
            .to_strict_serialized::<FASCIA_MAX_LEN>()
            .map_err(|e| Error::Internal {
                details: format!("cannot serialize fascia: {e}"),
            })?
            .release();

        for (asset_id, transfer_info) in transfer_info_map.iter_mut() {
            let beneficiaries = asset_beneficiaries[asset_id].clone();
            let (beneficiaries_witness, beneficiaries_blinded) = beneficiaries.into_iter().fold(
                (Vec::new(), Vec::new()),
                |(mut witness, mut blinded), builder_seal| {
                    match builder_seal {
                        BuilderSeal::Revealed(seal) => {
                            let explicit_seal = ExplicitSeal::with(witness_txid, seal.vout);
                            witness.push(explicit_seal);
                        }
                        BuilderSeal::Concealed(secret_seal) => {
                            blinded.push(secret_seal);
                        }
                    }
                    (witness, blinded)
                },
            );
            transfer_info.beneficiaries_witness = beneficiaries_witness;
            transfer_info.beneficiaries_blinded = beneficiaries_blinded;

            let contract_id = transfer_info.asset_info.contract_id;
            // Check every operation, also those with no recipient (inflation, burn).
            let reject_list_source = genesis_reject_list_source_validated(
                transfer_info.asset_info.schema,
                &runtime.genesis(contract_id)?,
            )?;
            let should_build_dag = reject_list_source.is_some();

            if should_build_dag {
                let (_, ops_dag) = runtime.transfer_from_fascia_with_dag(
                    contract_id,
                    transfer_info.beneficiaries_witness.clone(),
                    transfer_info.beneficiaries_blinded.clone(),
                    transfer_info.requested_opids(&fascia),
                    &fascia,
                )?;

                // fetch a list once per operation, so that all retries use the same version
                let source = reject_list_source.as_ref().unwrap();
                if !reject_lists.contains_key(source) {
                    let decisions = self._get_reject_list_async(source).await?;
                    reject_lists.insert(source.clone(), decisions);
                }
                let (reject_opouts, allow_opouts) = &reject_lists[source];
                let asset_opouts = input_opouts
                    .get(&transfer_info.asset_info.contract_id)
                    .unwrap();
                let asset_input_opouts = asset_opouts.keys().cloned().collect();
                let to_reject =
                    rejected_opouts(&ops_dag, reject_opouts, allow_opouts, &asset_input_opouts)?;
                if !to_reject.is_empty() {
                    // Grow the need only if the other holdings cover the original need.
                    let input_unspents = self.get_input_unspents(&unspents)?;
                    let outpoints = input_unspents
                        .iter()
                        .filter(|u| {
                            u.rgb_allocations.iter().any(|a| {
                                a.asset_id.as_ref() == Some(asset_id) && a.status.settled()
                            })
                        })
                        .map(|u| u.utxo.outpoint());
                    let mut available = AssignmentsCollection::default();
                    // A witness TX seal resolves at each witness of its bundle.
                    // Count each opout once.
                    let mut seen = HashSet::new();
                    for (_, states) in runtime.contract_assignments_for(contract_id, outpoints)? {
                        for (opout, state) in states {
                            if !rejected.contains(&opout)
                                && !to_reject.contains(&opout)
                                && seen.insert(opout)
                            {
                                match state {
                                    // BFA holdings can exceed u64::MAX.
                                    AllocatedState::Amount(amt) if opout.ty == OS_ASSET => {
                                        available.fungible =
                                            available.fungible.saturating_add(amt.as_u64());
                                    }
                                    _ => available.add_opout_state(&opout, &state),
                                }
                            }
                        }
                    }
                    if !available.enough(&transfer_info.original_assignments_needed) {
                        return Err(Error::InsufficientAssignments {
                            asset_id: asset_id.clone(),
                            available,
                        });
                    }
                    warn!(
                        self.logger,
                        "Found {} rejected input opout(s), retrying transfer",
                        to_reject.len()
                    );
                    for rejected_opout in &to_reject {
                        if let Some(state) = asset_opouts.get(rejected_opout) {
                            transfer_info
                                .assignments_needed
                                .add_opout_state(rejected_opout, state);
                        }
                        rejected.insert(*rejected_opout);
                    }
                    return Ok(None);
                }
            }

            self.transfer_artifacts
                .entry(txid_key.to_string())
                .or_default()
                .fascia = Some(fascia_bytes.clone());

            // Store asset transfer info in memory
            self.transfer_artifacts
                .entry(txid_key.to_string())
                .or_default()
                .asset_infos
                .insert(asset_id.clone(), transfer_info.clone());
        }

        // Store batch transfer info in memory instead of filesystem
        let info_contents = InfoBatchTransfer {
            btc_change,
            extra_allocations,
            donation,
            min_confirmations,
            expiration_timestamp,
            created_at: now().unix_timestamp(),
            entropy,
            operation_secret_key: None,
            sender_transport_endpoint: None,
            unsigned_psbt: None,
        };
        self.transfer_artifacts
            .entry(txid_key.to_string())
            .or_default()
            .batch_info = Some(info_contents);

        Ok(Some(fascia_bytes))
    }

    async fn _prepare_transfer_psbt_wasm(
        &mut self,
        transfer_info_map: &mut BTreeMap<String, InfoAssetTransfer>,
        donation: bool,
        unspents: Vec<LocalUnspent>,
        input_unspents: &[LocalUnspent],
        witness_recipients: &Vec<(ScriptBuf, u64)>,
        fee_rate_checked: FeeRate,
        min_confirmations: u8,
        expiration_timestamp: Option<i64>,
        lock_time: Option<u32>,
        operation_secret_key: Option<Vec<u8>>,
        sender_transport_endpoint: Option<String>,
        runtime: &mut RgbRuntime,
        rejected: &mut HashSet<Opout>,
        reject_lists: &mut RejectLists,
        dry_run: bool,
    ) -> Result<PrepareTransferPsbtResult, Error> {
        // prepare BDK PSBT
        let mut all_inputs: HashSet<BdkOutPoint> = transfer_info_map
            .values()
            .flat_map(|ti| {
                ti.asset_spend
                    .input_outpoints
                    .iter()
                    .map(|o| o.clone().into())
            })
            .collect();
        self._restore_missing_bdk_inputs(&all_inputs).await?;
        let (mut psbt, btc_change) = self._try_prepare_psbt(
            input_unspents,
            &mut all_inputs,
            witness_recipients,
            fee_rate_checked,
            lock_time,
        )?;
        psbt.unsigned_tx.output[0].script_pubkey = ScriptBuf::new_op_return([]);

        // Get txid for in-memory storage key
        let txid = psbt
            .clone()
            .extract_tx()
            .map_err(InternalError::from)?
            .compute_txid()
            .to_string();

        // prepare RGB PSBT (stores artifacts in self.transfer_artifacts)
        let fascia = match self
            ._prepare_rgb_psbt_wasm(
                &mut psbt,
                transfer_info_map,
                &txid,
                donation,
                unspents,
                runtime,
                min_confirmations,
                expiration_timestamp,
                btc_change,
                rejected,
                reject_lists,
            )
            .await?
        {
            Some(fascia) => fascia,
            None => {
                // a retry builds a new TXID: drop what this attempt stored
                self.transfer_artifacts.remove(&txid);
                return Ok(PrepareTransferPsbtResult::Retry);
            }
        };

        // Recompute txid after rgb_commit changed the OP_RETURN output
        let final_txid = psbt
            .clone()
            .extract_tx()
            .map_err(InternalError::from)?
            .compute_txid()
            .to_string();
        if final_txid != txid
            && let Some(artifacts) = self.transfer_artifacts.remove(&txid)
        {
            self.transfer_artifacts
                .insert(final_txid.clone(), artifacts);
        }
        let batch_info = self
            .transfer_artifacts
            .get_mut(&final_txid)
            .and_then(|a| a.batch_info.as_mut())
            .expect("set by _prepare_rgb_psbt_wasm");
        batch_info.operation_secret_key = operation_secret_key;
        batch_info.sender_transport_endpoint = sender_transport_endpoint;
        batch_info.unsigned_psbt = Some(psbt.serialize());
        let info = batch_info.clone();

        let batch_transfer_idx = if dry_run {
            None
        } else {
            // save the send as Initiated to reserve its inputs
            Some(
                self._save_transfers(
                    final_txid,
                    transfer_info_map,
                    info.extra_allocations,
                    info.btc_change,
                    TransferStatus::Initiated,
                    min_confirmations,
                    expiration_timestamp,
                    info.created_at,
                    info.operation_secret_key,
                    info.sender_transport_endpoint,
                    info.unsigned_psbt,
                    &HashMap::new(),
                    &tx_inputs(&psbt.unsigned_tx),
                )
                .await?,
            )
        };

        Ok(PrepareTransferPsbtResult::Success(BeginOperationData {
            psbt: psbt.to_string(),
            fascia,
            entropy: info.entropy,
            batch_transfer_idx,
        }))
    }

    fn _evm_chain(&self, chain_id: u64) -> Option<&EvmChain> {
        self.online_data.as_ref().unwrap().evm_chains.get(&chain_id)
    }

    fn _evm_client(&self, chain_id: u64) -> Option<EvmClient> {
        self._evm_chain(chain_id)
            .map(|evm_chain| EvmClient::new(&evm_chain.rpc_url))
    }

    /// Confirm the claims of a consignment that have a lock recorded by its bridge as of the
    /// latest finalized block of the external chain, included before the block they commit to.
    ///
    /// Return the claims not confirmed yet. A claim whose lock will never be confirmed gives
    /// [`Error::MintLockExpired`]. Without a usable EVM RPC endpoint for the chain, return
    /// [`ClaimsResolution::Retry`].
    async fn _resolve_claims(
        &self,
        pending: &mut PendingConsignment<true>,
        claims: Option<&PendingClaims>,
    ) -> Result<ClaimsResolution, Error> {
        let Some(PendingClaims {
            bridge_location: location,
            claims,
        }) = claims
        else {
            return Ok(ClaimsResolution::NoClaims);
        };
        let BridgeLocation::Evm(EvmContract { chain_id, address }) = location.clone();
        let Some(evm_client) = self._evm_client(chain_id) else {
            warn!(
                self.logger,
                "Cannot resolve mint locks: no EVM RPC URL configured for chain ID {chain_id}, \
                 will retry"
            );
            return Ok(ClaimsResolution::Retry(Error::NoEvmRpcUrl { chain_id }));
        };
        let resolver = MintClaimResolver::fetch(&evm_client, location, claims).await?;
        let checked = match CheckedClaimResolver::with(&resolver, location.clone()) {
            Ok(checked) => checked,
            Err(ClaimResolverError::WrongChainId { expected, actual }) => {
                warn!(
                    self.logger,
                    "Cannot resolve mint locks: the EVM RPC endpoint configured for chain ID \
                     {expected} is on chain ID {actual}, will retry"
                );
                return Ok(ClaimsResolution::Retry(Error::EvmChainIdMismatch {
                    expected,
                    actual,
                }));
            }
            Err(e) => return Err(e.into()),
        };
        let unconfirmed =
            resolve_claims(pending, &checked, claims, |opid| resolver.is_expired(opid))?;
        Ok(ClaimsResolution::Resolved {
            evm_client,
            chain_id,
            address,
            unconfirmed,
        })
    }

    /// Whether the received consignment is still waiting for the mint locks saved for it: none
    /// of them expired and some not finalized yet. Anything else is left to the processing of the
    /// consignment.
    async fn _waiting_for_mint_locks(
        &self,
        transfer: &DbTransfer,
        consignment_bytes: &[u8],
    ) -> Result<bool, Error> {
        let Some(entry) = self.pending_mint_locks.get(&self.get_receive_dir(transfer)) else {
            return Ok(false);
        };
        if hex::encode(sha256_digest(consignment_bytes)) != entry.consignment_digest {
            return Ok(false);
        }
        let chain_id = entry.evm_chain_id;
        let Some(evm_client) = self._evm_client(chain_id) else {
            return Ok(false);
        };
        let location = BridgeLocation::Evm(EvmContract {
            chain_id,
            address: entry.bridge_contract,
        });
        let resolver = MintClaimResolver::fetch(&evm_client, &location, &entry.claims).await?;
        let checked = match CheckedClaimResolver::with(&resolver, location) {
            Ok(checked) => checked,
            Err(ClaimResolverError::WrongChainId { .. }) => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        let mut unconfirmed = 0;
        for claim in &entry.claims {
            if !checked.is_confirmed(claim)? {
                let Claim::Lock { opid, .. } = claim;
                if resolver.is_expired(opid) {
                    return Ok(false);
                }
                unconfirmed += 1;
            }
        }
        if unconfirmed == 0 {
            return Ok(false);
        }
        info!(
            self.logger,
            "{unconfirmed} mint lock(s) not found or not confirmed on the external chain yet, \
             will retry"
        );
        Ok(true)
    }

    async fn _get_reject_list_async(&self, source: &RejectListSource) -> Result<RejectList, Error> {
        let (reject_list, invalid) = match source {
            RejectListSource::Url(url) => parse_reject_list(
                &crate::abort::race(RejectListClient::new(url)?.get_reject_list()).await?,
            ),
            RejectListSource::Evm(EvmContract { chain_id, address }) => {
                let evm_client = self._evm_client(*chain_id).ok_or(Error::NoEvmRpcUrl {
                    chain_id: *chain_id,
                })?;
                (
                    reject_list_from_evm(&evm_client.reject_list_entries(address).await?)?,
                    0,
                )
            }
        };
        if invalid > 0 {
            warn!(
                self.logger,
                "Ignoring {invalid} invalid opout(s) in reject list"
            );
        }
        Ok(reject_list)
    }

    /// The canonical ACK/NACK content message digest used both when signing (recipient) and
    /// verifying (sender) an ACK (SHA-256 of `transfer_id || true|false || consignment_hash`).
    fn ack_digest(transfer_id: &str, ack: bool, consignment_hash: &str) -> [u8; 32] {
        let msg = format!(
            "{transfer_id}{}{consignment_hash}",
            if ack { "true" } else { "false" }
        );
        sha256_digest(msg.as_bytes())
    }

    /// Symmetric key from the own operation seed and the counterparty's Ed25519 pubkey (hex).
    fn shared_key(own_seed: &[u8], counterparty_pubkey_hex: &str) -> Result<[u8; 32], Error> {
        let seed: [u8; 32] = own_seed.try_into().map_err(|_| Error::Internal {
            details: s!("invalid own secret key"),
        })?;
        let own_sk = ed25519_from_seed(&seed);
        let counterparty_vk =
            verifying_key_from_bytes(&hex::decode(counterparty_pubkey_hex).map_err(|_| {
                Error::Internal {
                    details: s!("invalid counterparty pubkey"),
                }
            })?)?;
        Ok(derive_shared(&own_sk, &counterparty_vk)?.sym_key)
    }

    fn shared_key_and_hash(
        own_seed: &[u8],
        counterparty_pubkey_hex: &str,
        hash_hex: &str,
    ) -> Result<([u8; 32], [u8; 32]), Error> {
        Ok((
            Self::shared_key(own_seed, counterparty_pubkey_hex)?,
            decode_hash_hex(hash_hex)?,
        ))
    }

    /// Verify a downloaded blob against its expected plaintext hash, first decrypting it with the
    /// key shared with the counterparty as dictated by `encryption`, the mode the payload is
    /// expected in: the recipient's invoice preference for consignments and media, always
    /// `Required` for the signed TX. For `Optional` the encrypted form is tried first, falling back
    /// to cleartext; for `Unsupported` the blob is taken as cleartext. Anything that doesn't match
    /// the hash afterwards is rejected.
    fn decrypt_blob_with_shared_key(
        raw: Vec<u8>,
        encryption: Encryption,
        own_seed: &[u8],
        counterparty_pubkey_hex: &str,
        hash_hex: &str,
    ) -> Result<Vec<u8>, Error> {
        let (sym_key, hash_raw) =
            Self::shared_key_and_hash(own_seed, counterparty_pubkey_hex, hash_hex)?;
        let plaintext = match encryption {
            Encryption::Unsupported => raw,
            Encryption::Required => decrypt_blob(&raw, &sym_key, &hash_raw)?,
            Encryption::Optional => match decrypt_blob(&raw, &sym_key, &hash_raw) {
                Ok(p) => p,
                Err(_) => raw,
            },
        };
        if hex::encode(sha256_digest(&plaintext)) != hash_hex {
            return Err(Error::HashMismatch);
        }
        Ok(plaintext)
    }

    /// [`decrypt_blob_with_shared_key`](Self::decrypt_blob_with_shared_key) for a payload as the
    /// proxy delivers it: base64-encoded in its JSON-RPC response.
    fn decrypt_payload_with_shared_key(
        payload_b64: &str,
        encryption: Encryption,
        own_seed: &[u8],
        counterparty_pubkey_hex: &str,
        hash_hex: &str,
    ) -> Result<Vec<u8>, Error> {
        let raw = general_purpose::STANDARD.decode(payload_b64).map_err(|e| {
            Error::InvalidEncryptedBlob {
                details: e.to_string(),
            }
        })?;
        Self::decrypt_blob_with_shared_key(
            raw,
            encryption,
            own_seed,
            counterparty_pubkey_hex,
            hash_hex,
        )
    }

    /// Sign an ACK/NACK with the recipient's operation key and post it to the sender's proxy.
    async fn sign_and_post_ack(
        &self,
        sender_proxy: &str,
        transfer_id: &str,
        ack: bool,
        consignment_hash: &str,
        recipient_seed: &[u8],
    ) -> Result<PostAckResponse, Error> {
        let seed: [u8; 32] = recipient_seed.try_into().map_err(|_| Error::Internal {
            details: s!("invalid recipient secret key"),
        })?;
        let sk = ed25519_from_seed(&seed);
        let digest = Self::ack_digest(transfer_id, ack, consignment_hash);
        let sig = hex::encode(sign_ed25519(&sk, &digest));
        let proxy_client = ProxyClient::new(sender_proxy)?;
        let res = proxy_client.post_ack(transfer_id, ack, &sig).await?;
        if let Some(err) = res.error {
            return Err(map_proxy_error(err));
        }
        res.result.ok_or_else(|| Error::Proxy {
            details: s!("missing ack.post result"),
        })
    }

    /// Decrypt the released signed TX, verify it, save it so it can be broadcast again until the
    /// broadcast deadline and broadcast it.
    ///
    /// With a broadcast deadline, a failed broadcast doesn't fail the refresh: the ACK released the
    /// TX, which the sender may still broadcast, and the refresh broadcasts it again until the
    /// deadline, failing the transfer if it isn't confirmed by then. Without one, the error is
    /// returned and the transfer can only be failed once expired (see `fail_transfers`).
    ///
    /// Return `false` for an invalid payload or a wrong txid: do not save or broadcast it.
    /// The sender has the ACK and can still broadcast the expected TX, so the transfer waits.
    #[allow(clippy::too_many_arguments)]
    async fn broadcast_received_tx(
        &mut self,
        transfer: &DbTransfer,
        expected_txid: &str,
        signed_tx_b64: &str,
        signed_tx_hash: &str,
        sender_pubkey_hex: &str,
        recipient_seed: &[u8],
        has_broadcast_deadline: bool,
    ) -> Result<bool, Error> {
        // An invalid local key is an error, not an invalid release.
        let sym_key = Self::shared_key(recipient_seed, sender_pubkey_hex)?;
        let decoded_tx = || -> Result<(BdkTransaction, Vec<u8>), Error> {
            let enc = general_purpose::STANDARD
                .decode(signed_tx_b64)
                .map_err(InternalError::from)?;
            let hash_raw = decode_hash_hex(signed_tx_hash)?;
            let tx_bytes = decrypt_blob(&enc, &sym_key, &hash_raw)?;
            if hex::encode(sha256_digest(&tx_bytes)) != signed_tx_hash {
                return Err(Error::HashMismatch);
            }
            let tx = bdk_wallet::bitcoin::consensus::encode::deserialize(&tx_bytes)
                .map_err(InternalError::from)?;
            Ok((tx, tx_bytes))
        };
        let (tx, tx_bytes) = match decoded_tx() {
            Ok(v) => v,
            Err(e) => {
                warn!(self.logger, "Ignoring invalid released TX: {e}");
                return Ok(false);
            }
        };
        let txid = tx.compute_txid().to_string();
        if txid != expected_txid {
            warn!(
                self.logger,
                "Ignoring the released TX {txid}, expected {expected_txid}"
            );
            return Ok(false);
        }
        self.received_signed_txs
            .insert(self.get_receive_dir(transfer), tx_bytes);
        match self._broadcast_tx(tx).await {
            Ok(_) => Ok(true),
            Err(e) if has_broadcast_deadline => {
                warn!(
                    self.logger,
                    "Failed to broadcast the released TX, will retry until the broadcast deadline: {e}"
                );
                Ok(true)
            }
            Err(e) => Err(e),
        }
    }

    /// Broadcast again the signed TX released to a recipient, if saved, e.g. after it was evicted
    /// from the mempool. Failures are only logged, as the TX may e.g. have been replaced.
    async fn rebroadcast_received_tx(&self, transfer: &DbTransfer) {
        let Some(tx_bytes) = self
            .received_signed_txs
            .get(&self.get_receive_dir(transfer))
        else {
            return;
        };
        let tx: BdkTransaction = match bdk_wallet::bitcoin::consensus::encode::deserialize(tx_bytes)
        {
            Ok(tx) => tx,
            Err(e) => {
                warn!(self.logger, "Cannot load saved signed TX: {e}");
                return;
            }
        };
        debug!(self.logger, "Broadcasting the saved signed TX again");
        if let Err(e) = self._broadcast_tx(tx).await {
            warn!(
                self.logger,
                "Failed to broadcast the saved signed TX again: {e}"
            );
        }
    }

    /// Keep only the consignments of the ended transfer with this TXID.
    fn keep_only_consignments(&mut self, txid: &str) {
        if let Some(artifacts) = self.transfer_artifacts.get_mut(txid) {
            *artifacts = TransferArtifacts {
                consignment_bytes: std::mem::take(&mut artifacts.consignment_bytes),
                ..Default::default()
            };
        }
    }

    /// Forget the proxy data of a received consignment. The consignment stays.
    fn clear_received_data(&mut self, transfer: &DbTransfer) {
        let key = self.get_receive_dir(transfer);
        self.received_valid_consignments.remove(&key);
        self.received_consignment_meta.remove(&key);
        self.received_unsafe_txids.remove(&key);
        self.received_signed_txs.remove(&key);
        self.pending_mint_locks.remove(&key);
    }

    async fn _refuse_consignment_async(
        &mut self,
        mode: &ReceiveMode<'_>,
        transfer: &DbTransfer,
        recipient_seed: &[u8],
        updated_batch_transfer: &mut DbBatchTransferActMod,
        mint: bool,
    ) -> Result<Option<DbBatchTransfer>, Error> {
        let recipient_id = transfer
            .recipient_id
            .as_deref()
            .expect("transfer should have a recipient ID");
        debug!(
            self.logger,
            "Refusing invalid consignment for {recipient_id}"
        );
        // A mint has no operation on the sender proxy, and an out-of-band receive has no proxy:
        // neither gets a NACK.
        if let ReceiveMode::Proxy(data) = mode
            && !mint
        {
            match self
                .sign_and_post_ack(
                    &data.sender_proxy,
                    &data.transfer_id,
                    false,
                    &data.consignment_hash,
                    recipient_seed,
                )
                .await
            {
                Ok(r) => debug!(self.logger, "Consignment NACK response: {:?}", r),
                Err(Error::ProxyCannotChange { .. }) => {
                    warn!(self.logger, "Found an ACK when trying NACK");
                }
                // the sender proxy may have no operation (e.g. donation): just fail locally
                Err(Error::OperationNotFound) => {}
                Err(e) => {
                    error!(self.logger, "Failed to post NACK: {e}");
                    return Err(e);
                }
            };
        }
        // A sync can flag a TXO that pays the script of the refused receive.
        // Pending witness reconciliation handles a shared script.
        if transfer.receive_dir.is_none() {
            let scripts = script_buf_from_recipient_id(recipient_id.to_string())?
                .into_iter()
                .collect();
            self._unflag_pending_witness_txos(&HashSet::new(), &scripts)?;
        }
        self.clear_received_data(transfer);
        // An out-of-band receive keeps the consignment it was given.
        if let ReceiveMode::Proxy(_) = mode {
            let key = self.get_receive_dir(transfer);
            self.received_consignments.remove(&key);
        }
        updated_batch_transfer.status = ActiveValue::Set(TransferStatus::Failed);
        Ok(Some(
            self.database
                .update_batch_transfer(updated_batch_transfer)?,
        ))
    }

    async fn _get_consignment_async(
        &self,
        proxy_url: &str,
        transfer_id: &str,
    ) -> Result<Option<GetConsignmentResponse>, Error> {
        let res = ProxyClient::new(proxy_url)?
            .get_consignment(transfer_id)
            .await?;
        if res.error.is_some() {
            debug!(
                self.logger,
                "Consignment GET response error: {:?}", res.error
            );
        }
        lookup_answer(proxy_url, res, CONSIGNMENT_GONE_CODES)
    }

    /// Find the transfer to an invoice on a recipient proxy and download its consignment.
    ///
    /// The proxy is asked for the pending transfers of the invoice, the first one whose transfer
    /// ID matches the one derived from the invoice ID and the sender pubkey is returned. It returns
    /// Ok(None) when the proxy answers and holds no matching transfer. It returns an error when a
    /// request fails or an answer cannot be read.
    async fn find_invoice_transfer(
        &self,
        proxy_url: &str,
        invoice_id: &str,
        recipient_seed: &[u8],
    ) -> Result<Option<(String, GetConsignmentResponse)>, Error> {
        let Some(listed) = self
            .list_proxy_invoice_transfers(proxy_url, invoice_id, recipient_seed)
            .await?
        else {
            return Ok(None);
        };
        let mut failure = None;
        for (tid, state) in listed {
            if state != ProxyTransferState::Pending {
                continue;
            }
            match self
                .fetch_invoice_transfer(proxy_url, invoice_id, &tid)
                .await
            {
                Ok(Some(r)) => return Ok(Some((tid, r))),
                Ok(None) => continue,
                Err(e) if proxy_lookup_failed(&e) => {
                    failure.get_or_insert(e);
                }
                Err(e) => return Err(e),
            }
        }
        failure.map_or(Ok(None), Err)
    }

    /// Transfers to an invoice on a proxy, with their state, sorted by ID.
    /// Returns `None` if the proxy does not know the invoice. Ignores IDs that fail
    /// [`is_transfer_id`].
    async fn list_proxy_invoice_transfers(
        &self,
        proxy_url: &str,
        invoice_id: &str,
        recipient_seed: &[u8],
    ) -> Result<Option<Vec<(String, ProxyTransferState)>>, Error> {
        let res = list_invoice_transfers(proxy_url, invoice_id, recipient_seed).await?;
        let Some(transfers) = lookup_answer(proxy_url, res, INVOICE_UNKNOWN_CODES)? else {
            return Ok(None);
        };
        let mut listed: Vec<(String, ProxyTransferState)> = transfers
            .into_iter()
            .filter(|(transfer_id, _)| {
                let valid = is_transfer_id(transfer_id);
                if !valid {
                    warn!(self.logger, "Ignoring invalid transfer ID {transfer_id:?}");
                }
                valid
            })
            .collect();
        listed.sort_by(|(a, _), (b, _)| a.cmp(b));
        Ok(Some(listed))
    }

    /// Download the consignment of a transfer.
    /// Returns `None` if it is not available or the sender pubkey does not match the transfer ID.
    async fn fetch_invoice_transfer(
        &self,
        proxy_url: &str,
        invoice_id: &str,
        transfer_id: &str,
    ) -> Result<Option<GetConsignmentResponse>, Error> {
        let Some(result) = self._get_consignment_async(proxy_url, transfer_id).await? else {
            return Ok(None);
        };
        if !Self::posted_by_sender(invoice_id, transfer_id, &result) {
            warn!(
                self.logger,
                "Ignoring transfer {transfer_id}, which does not match its sender pubkey"
            );
            return Ok(None);
        }
        Ok(Some(result))
    }

    /// Seal blinding of a proxy transfer, derived from the keys of both parties.
    /// Returns `None` if the sender pubkey is invalid.
    fn proxy_seal_blinding(
        recipient_seed: &[u8],
        sender_pubkey: &str,
    ) -> Result<Option<u64>, Error> {
        let seed: [u8; 32] = recipient_seed.try_into().map_err(|_| Error::Internal {
            details: s!("invalid recipient secret key"),
        })?;
        let Some(sender_vk) = hex::decode(sender_pubkey)
            .ok()
            .and_then(|pk| verifying_key_from_bytes(&pk).ok())
        else {
            return Ok(None);
        };
        Ok(Some(
            derive_shared(&ed25519_from_seed(&seed), &sender_vk)?.seal_blinding,
        ))
    }

    /// Whether the transfer ID matches the sender pubkey. If not, the sender did not post it.
    fn posted_by_sender(
        invoice_id: &str,
        transfer_id: &str,
        result: &GetConsignmentResponse,
    ) -> bool {
        self::transfer_id(invoice_id, &result.sender_pk) == transfer_id
    }

    /// Whether a blind receive still waiting for the counterparty may be failed, which releases its
    /// blinded UTXO. Before the invoice expiration the receive can be cancelled. After it, the
    /// blinded UTXO stays reserved until the invoice expiration has passed on the proxies' clocks
    /// too and then, on each recipient proxy, either a `transfer.list` shows no pending transfer
    /// or the proxy retention grace has passed, since a transfer created before the expiration
    /// can be downloaded until then and would otherwise assign its assets to a spent UTXO. An
    /// "invoice not reserved" answer is taken as no pending transfer.
    async fn blind_receive_may_be_failed(
        &self,
        batch_transfer: &DbBatchTransfer,
        db_data: &DbData,
    ) -> Result<bool, Error> {
        let Some(retention_deadline) = batch_transfer.retention_deadline else {
            return Ok(true);
        };
        let now = now().unix_timestamp();
        if !batch_transfer.is_expired(now) {
            return Ok(true);
        }
        let skew_margin = i64::from(PROXY_CLOCK_SKEW_MARGIN_SECS);
        if !batch_transfer.is_expired_with_margin(now, PROXY_CLOCK_SKEW_MARGIN_SECS) {
            return Ok(false);
        }
        if retention_deadline.saturating_add(skew_margin) < now {
            return Ok(true);
        }
        let batch_transfer_data =
            batch_transfer.get_transfers(&db_data.asset_transfers, &db_data.transfers)?;
        let (_, transfer) = self.database.get_incoming_transfer(&batch_transfer_data)?;
        let (Some(recipient_id), Some(recipient_pubkey), Some(recipient_seed)) = (
            &transfer.recipient_id,
            &transfer.recipient_pubkey,
            &batch_transfer.operation_secret_key,
        ) else {
            return Ok(true);
        };
        let invoice_id = invoice_id(recipient_id, &hex::encode(recipient_pubkey));
        for (tte, te) in self
            .database
            .get_transfer_transport_endpoints_data(transfer.idx)?
        {
            if tte.kind != TransportEndpointKind::RecipientProxy {
                continue;
            }
            let res = list_invoice_transfers(&te.endpoint, &invoice_id, recipient_seed).await;
            let nothing_pending = match res {
                Ok(res) => match (res.result, res.error) {
                    (Some(transfers), None) => transfers
                        .values()
                        .all(|state| *state != ProxyTransferState::Pending),
                    (_, Some(err)) => matches!(map_proxy_error(err), Error::InvoiceNotReserved),
                    (None, None) => false,
                },
                Err(_) => false,
            };
            if !nothing_pending {
                debug!(
                    self.logger,
                    "Recipient proxy {} may still hold a transfer to the invoice", te.endpoint
                );
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Queue a [`Self::release_transfer_data`] call for the next save of the state.
    /// After a rollback the wallet may still need the proxy data.
    fn release_transfer_data_on_commit(
        &mut self,
        proxy_url: &str,
        transfer_id: &str,
        recipient_seed: &[u8],
        delete: bool,
    ) {
        self.pending_releases.push(PendingRelease {
            proxy_url: proxy_url.to_string(),
            transfer_id: transfer_id.to_string(),
            recipient_seed: recipient_seed.to_vec(),
            delete,
        });
    }

    /// Run the releases of a saved state. With `shielded`, an abort does not stop them.
    pub(crate) async fn release_committed_transfers(&mut self, shielded: bool) {
        for r in std::mem::take(&mut self.pending_releases) {
            let release = self.release_transfer_data(
                &r.proxy_url,
                &r.transfer_id,
                &r.recipient_seed,
                r.delete,
            );
            if shielded {
                crate::abort::shield(release).await;
            } else {
                release.await;
            }
        }
    }

    /// Let the proxy delete the data of a handled transfer (`transfer.retrieved`).
    /// With `delete`, also free its invoice quota slot (`transfer.delete`). Failures are only logged.
    async fn release_transfer_data(
        &self,
        proxy_url: &str,
        transfer_id: &str,
        recipient_seed: &[u8],
        delete: bool,
    ) {
        let Ok(seed) = <[u8; 32]>::try_from(recipient_seed) else {
            return;
        };
        let sk = ed25519_from_seed(&seed);
        let message = if delete {
            delete_transfer_message(transfer_id)
        } else {
            transfer_retrieved_message(transfer_id)
        };
        let signature = hex::encode(sign_ed25519(&sk, &sha256_digest(message.as_bytes())));
        let res = match ProxyClient::new(proxy_url) {
            Ok(client) if delete => client.delete_transfer(transfer_id, &signature).await,
            Ok(client) => client.transfer_retrieved(transfer_id, &signature).await,
            Err(e) => Err(e),
        };
        match res {
            Ok(r) if r.error.is_none() => {}
            Ok(r) => warn!(
                self.logger,
                "Failed to release the transfer data: {:?}", r.error
            ),
            Err(e) => warn!(self.logger, "Failed to release the transfer data: {e}"),
        }
    }

    async fn ack_consignment(
        &mut self,
        batch_transfer: &DbBatchTransfer,
        transfer: &DbTransfer,
        updated_batch_transfer: &mut DbBatchTransferActMod,
        data: &ProxyReceiveData,
        recipient_seed: &[u8],
        // the sender proxy retention grace, for a transfer whose TX the sender proxy releases
        retention_grace: Option<u32>,
        // signed TX embedded in the consignment (donation flow), broadcast directly if present
        donation_tx: Option<BdkTransaction>,
    ) -> Result<Option<DbBatchTransfer>, Error> {
        debug!(self.logger, "ACKing consignment...");

        // record our own ACK on the transfer
        let mut updated_transfer: DbTransferActMod = transfer.clone().into();
        updated_transfer.ack = ActiveValue::Set(Some(true));

        let res = match self
            .sign_and_post_ack(
                &data.sender_proxy,
                &data.transfer_id,
                true,
                &data.consignment_hash,
                recipient_seed,
            )
            .await
        {
            Ok(r) => r,
            // the sender proxy may have no operation (e.g. donation): broadcast locally
            Err(Error::OperationNotFound) if donation_tx.is_some() => {
                self.database.update_transfer(&mut updated_transfer)?;
                self._broadcast_tx(donation_tx.expect("checked to be some"))
                    .await?;
                updated_batch_transfer.status =
                    ActiveValue::Set(TransferStatus::WaitingConfirmations);
                return Ok(Some(
                    self.database
                        .update_batch_transfer(updated_batch_transfer)?,
                ));
            }
            // a NACK is already recorded for this recipient (only this wallet could have posted
            // it, as ACKs are signed with its operation key): the sender fails the operation on
            // seeing it, so there is nothing left to wait for
            Err(Error::ProxyCannotChange { .. }) => {
                warn!(
                    self.logger,
                    "A NACK was already posted for this recipient, failing the transfer"
                );
                return Ok(Some(self._fail_batch_transfer(batch_transfer)?));
            }
            Err(e) => return Err(e),
        };
        debug!(self.logger, "Consignment ACK response: {:?}", res);

        self.database.update_transfer(&mut updated_transfer)?;

        // the shared deadline for broadcasting the TX, after which (plus a confirmation margin)
        // the transfer is failed if the TX is not confirmed
        let mut has_broadcast_deadline = false;
        if let Some(grace) = retention_grace {
            let deadline =
                broadcast_deadline(res.expires_at.as_deref(), grace, batch_transfer.expiration);
            has_broadcast_deadline = deadline.is_some();
            updated_batch_transfer.broadcast_deadline = ActiveValue::Set(deadline);
        }

        let released = match (res.signed_tx, res.signed_tx_hash) {
            (Some(signed_tx), Some(signed_tx_hash)) => {
                let expected_txid = match &updated_batch_transfer.txid {
                    ActiveValue::Set(Some(t)) | ActiveValue::Unchanged(Some(t)) => t.clone(),
                    _ => return Err(InternalError::Unexpected.into()),
                };
                // Use the sender key from the consignment, not from the ACK reply.
                // The key authenticates the witnesses, which the txid excludes.
                self.broadcast_received_tx(
                    transfer,
                    &expected_txid,
                    &signed_tx,
                    &signed_tx_hash,
                    &data.sender_pubkey,
                    recipient_seed,
                    has_broadcast_deadline,
                )
                .await?
            }
            _ => false,
        };
        updated_batch_transfer.status = ActiveValue::Set(if released {
            TransferStatus::WaitingConfirmations
        } else if let Some(tx) = donation_tx {
            // donation: the consignment has the signed TX, use it also after an invalid release
            self._broadcast_tx(tx).await?;
            TransferStatus::WaitingConfirmations
        } else {
            // poll until a valid release or expiry
            if !data.batch {
                warn!(
                    self.logger,
                    "No signed TX released for a non-batch operation"
                );
            }
            TransferStatus::WaitingBroadcast
        });

        Ok(Some(
            self.database
                .update_batch_transfer(updated_batch_transfer)?,
        ))
    }

    /// ACK a received consignment. A mint gets no ACK: wait for its broadcast.
    #[allow(clippy::too_many_arguments)]
    async fn _ack_received_consignment(
        &mut self,
        batch_transfer: &DbBatchTransfer,
        transfer: &DbTransfer,
        updated_batch_transfer: &mut DbBatchTransferActMod,
        mode: &ReceiveMode<'_>,
        recipient_seed: &[u8],
        donation_tx: Option<BdkTransaction>,
        mint: bool,
    ) -> Result<Option<DbBatchTransfer>, Error> {
        // a mint has no operation on the sender proxy: wait for the minter to broadcast its TX
        if mint {
            let mut updated_transfer: DbTransferActMod = transfer.clone().into();
            updated_transfer.ack = ActiveValue::Set(Some(true));
            self.database.update_transfer(&mut updated_transfer)?;
            updated_batch_transfer.status = ActiveValue::Set(TransferStatus::WaitingBroadcast);
            return Ok(Some(
                self.database
                    .update_batch_transfer(updated_batch_transfer)?,
            ));
        }
        let data = match mode {
            ReceiveMode::Proxy(data) => data,
            // The ACK goes to the sender out-of-band.
            ReceiveMode::OutOfBand { .. } => {
                let mut updated_transfer: DbTransferActMod = transfer.clone().into();
                updated_transfer.ack = ActiveValue::Set(Some(true));
                self.database.update_transfer(&mut updated_transfer)?;
                let status = if let Some(tx) = donation_tx {
                    self._broadcast_tx(tx).await?;
                    TransferStatus::WaitingConfirmations
                } else {
                    TransferStatus::WaitingBroadcast
                };
                updated_batch_transfer.status = ActiveValue::Set(status);
                return Ok(Some(
                    self.database
                        .update_batch_transfer(updated_batch_transfer)?,
                ));
            }
        };
        #[cfg(test)]
        if MOCK_ACK_PENDING.take() {
            return Ok(None);
        }

        // the sender proxy retention grace is how long after the operation expiration a released
        // signed TX can still be retrieved: a non-donation transfer whose sender proxy grants
        // less than the acceptable minimum is NACKed
        let mut retention_grace = None;
        if donation_tx.is_none() {
            let grace = sender_proxy_retention_grace(&data.sender_proxy).await?;
            if grace < MIN_SENDER_RETENTION_GRACE_SECS {
                warn!(
                    self.logger,
                    "Sender proxy retention grace ({grace}s) is below the acceptable minimum"
                );
                return self
                    ._refuse_consignment_async(
                        mode,
                        transfer,
                        recipient_seed,
                        updated_batch_transfer,
                        false,
                    )
                    .await;
            }
            retention_grace = Some(grace);
        }

        self.ack_consignment(
            batch_transfer,
            transfer,
            updated_batch_transfer,
            data,
            recipient_seed,
            retention_grace,
            donation_tx,
        )
        .await
    }

    /// Check the media of a contract. Return `false` if a media is missing. A proxy receive
    /// adds the fetched blobs to the wallet only after all of them verify.
    #[allow(clippy::too_many_arguments)]
    async fn _contract_media_verified(
        &mut self,
        runtime: &RgbRuntime,
        valid_contract: &ValidContract,
        asset_schema: AssetSchema,
        mode: &ReceiveMode<'_>,
        recipient_seed: &[u8],
    ) -> Result<bool, Error> {
        let attachments = self.extract_attachments(runtime, valid_contract, asset_schema)?;
        let data = match mode {
            ReceiveMode::Proxy(data) => data,
            // Use the wallet media first, then the given bytes that match the digest.
            ReceiveMode::OutOfBand { media } => {
                let Some(new_media) = self.match_media(attachments, media) else {
                    error!(
                        self.logger,
                        "Cannot find the media file but the contract defines one"
                    );
                    return Ok(false);
                };
                self.media.borrow_mut().extend(new_media);
                return Ok(true);
            }
        };
        let seed: &[u8; 32] = &recipient_seed.try_into().map_err(|_| Error::Internal {
            details: s!("invalid recipient secret key"),
        })?;
        let sender_vk = &hex::decode(&data.sender_pubkey)
            .ok()
            .and_then(|pk| verifying_key_from_bytes(&pk).ok())
            .ok_or_else(|| Error::Internal {
                details: s!("invalid sender pubkey"),
            })?;
        let mut fetched = HashMap::new();
        for attachment in attachments {
            let digest = hex::encode(attachment.digest);
            if self.media.borrow().contains_key(&digest) || fetched.contains_key(&digest) {
                continue;
            }
            let derived = derive_shared(&ed25519_from_seed(seed), sender_vk)?;
            let media_id = derived.media_id(&digest);
            let media_res = ProxyClient::new(&data.proxy_url)?
                .get_media(&data.transfer_id, &media_id)
                .await?;
            let Some(media_b64) = media_res.result else {
                error!(
                    self.logger,
                    "Cannot find the media file but the contract defines one"
                );
                return Ok(false);
            };
            // also checks the plaintext against the digest in the contract. A mismatch is an
            // error: the transfer stays pending and the next refresh tries again.
            let plaintext = Self::decrypt_payload_with_shared_key(
                &media_b64,
                data.recipient_encryption,
                recipient_seed,
                &data.sender_pubkey,
                &digest,
            )
            .inspect_err(|e| {
                warn!(
                    self.logger,
                    "Attached file does not match the contract: {e}"
                )
            })?;
            fetched.insert(digest, plaintext);
        }
        self.media.borrow_mut().extend(fetched);
        Ok(true)
    }

    /// Validate a consignment: the deterministic checks, the claims, then the witnesses. Return
    /// it with the chain resolver that served the witnesses.
    async fn _validate_consignment(
        &self,
        consignment: &RgbTransfer,
        witness_id: RgbTxid,
        validation_config: &ValidationConfig,
    ) -> Result<(ValidConsignment<true>, PreFetchResolver), Error> {
        let asset_schema: AssetSchema = consignment.schema_id().try_into()?;
        let mut pending = consignment
            .clone()
            .validate_deterministic(&asset_schema.schema_rules(), validation_config)
            .map_err(Self::validation_error)?;
        let claims = pending_claims(&mut pending, asset_schema)?;
        match self._resolve_claims(&mut pending, claims.as_ref()).await? {
            ClaimsResolution::NoClaims => {}
            ClaimsResolution::Resolved { unconfirmed, .. } => {
                if let Some(opid) = unconfirmed.first() {
                    return Err(Error::MintLockNotFound {
                        opid: opid.to_string(),
                    });
                }
            }
            ClaimsResolution::Retry(e) => return Err(e),
        }
        let chain_resolver = self
            .prefetch_consignment_witnesses(consignment, Some(witness_id))
            .await?;
        let resolver = OffchainResolverWasm {
            witness_id: Some(witness_id),
            consignment,
            fallback: &chain_resolver,
        };
        pending
            .pending()
            .resolve_all(&resolver)
            .map_err(Self::validation_error)?;
        Ok((pending.finalize(), chain_resolver))
    }

    /// The validated copy of a received consignment. Validate again when it is gone.
    async fn _received_valid_transfer(
        &self,
        batch_transfer: &DbBatchTransfer,
        transfer: &DbTransfer,
    ) -> Result<ValidConsignment<true>, Error> {
        if let Some(v) = self
            .received_valid_consignments
            .get(&self.get_receive_dir(transfer))
        {
            return Ok(v.clone());
        }
        let consignment_bytes = self
            .received_consignments
            .get(&self.get_receive_dir(transfer))
            .ok_or_else(|| Error::Internal {
                details: s!("consignment not found in memory"),
            })?;
        let consignment = RgbTransfer::load(&consignment_bytes[..]).map_err(InternalError::from)?;
        let txid = batch_transfer
            .txid
            .as_deref()
            .expect("received batch_transfer with a consignment must have a txid");
        let witness_id = RgbTxid::from_str(txid).map_err(|_| Error::InvalidTxid)?;
        let validation_config = ValidationConfig {
            chain_net: self.chain_net(),
            build_ops_dag: false,
            safe_height: NonZeroU32::new(self.safe_height(batch_transfer.min_confirmations).await?),
        };
        #[cfg(test)]
        RECEIVED_CONSIGNMENT_VALIDATIONS.with_borrow_mut(|n| *n += 1);
        self._validate_consignment(&consignment, witness_id, &validation_config)
            .await
            .map(|(valid, _)| valid)
            .map_err(|e| match e {
                Error::ConsignmentValidationFailed { details } => Error::Internal {
                    details: format!("received consignment failed re-validation: {details}"),
                },
                e => e,
            })
    }

    /// Resolve the witnesses, then check what a consignment pays and its history. `None` means
    /// refuse the consignment. The history is checked against the reject list only when
    /// `check_reject_list` is true.
    #[allow(clippy::too_many_arguments)]
    async fn _check_received_consignment(
        &self,
        mut pending: PendingConsignment<true>,
        consignment: &RgbTransfer,
        witness_id: RgbTxid,
        receiving: &HashMap<Opout, Assignment>,
        asset_schema: AssetSchema,
        check_reject_list: bool,
    ) -> Result<Option<(ValidConsignment<true>, HashMap<Opout, Assignment>)>, Error> {
        let chain_resolver = self
            .prefetch_consignment_witnesses(consignment, Some(witness_id))
            .await?;
        let resolver = OffchainResolverWasm {
            witness_id: Some(witness_id),
            consignment,
            fallback: &chain_resolver,
        };
        if let Err(e) = pending.pending().resolve_all(&resolver) {
            match e {
                ValidationError::InvalidConsignment(e) => {
                    error!(self.logger, "Consignment is invalid: {e}");
                    return Ok(None);
                }
                e => return Err(Self::validation_error(e)),
            }
        }
        let valid_consignment = pending.finalize();
        let validation_status = valid_consignment.validation_status();
        let validity = validation_status.validity();
        debug!(self.logger, "Consignment validity: {:?}", validity);

        if check_reject_list {
            match self
                ._check_reject_list(&valid_consignment, asset_schema, receiving)
                .await
            {
                Err(Error::ConsignmentRejected { .. }) => return Ok(None),
                res => res?,
            }
        }

        Ok(Some((valid_consignment, receiving.clone())))
    }

    /// Check the assignments `receiving` against the reject list of the asset, if any.
    async fn _check_reject_list(
        &self,
        valid_consignment: &ValidConsignment<true>,
        asset_schema: AssetSchema,
        receiving: &HashMap<Opout, Assignment>,
    ) -> Result<(), Error> {
        let Some(source) =
            genesis_reject_list_source_validated(asset_schema, &valid_consignment.genesis)?
        else {
            return Ok(());
        };
        let (reject_opouts, allow_opouts) = self._get_reject_list_async(&source).await?;
        let to_reject = rejected_opouts(
            valid_consignment
                .validation_status()
                .ops_dag
                .as_ref()
                .ok_or_else(|| Error::Internal {
                    details: s!("no operations DAG to check against the reject list"),
                })?,
            &reject_opouts,
            &allow_opouts,
            &receiving.keys().copied().collect(),
        )?;
        if to_reject.is_empty() {
            info!(
                self.logger,
                "Didn't find any opout(s) that should be rejected"
            );
            return Ok(());
        }
        error!(
            self.logger,
            "Found {} opout(s) that must be rejected",
            to_reject.len()
        );
        let mut opouts: Vec<String> = to_reject.iter().map(|o| o.to_string()).collect();
        opouts.sort();
        Err(Error::ConsignmentRejected { opouts })
    }

    /// Prepare the PSBT of an operation on one asset (an inflation, a burn or a mint).
    /// Retry without the inputs that the reject list rejects, and select more inputs to replace them.
    #[allow(clippy::too_many_arguments)]
    async fn _prepare_single_asset_psbt(
        &mut self,
        transfer_info: InfoAssetTransfer,
        unspents: Vec<LocalUnspent>,
        input_unspents: &[LocalUnspent],
        witness_recipients: &Vec<(ScriptBuf, u64)>,
        fee_rate_checked: FeeRate,
        min_confirmations: u8,
        operation_secret_key: Option<Vec<u8>>,
        sender_transport_endpoint: Option<String>,
        runtime: &mut RgbRuntime,
        dry_run: bool,
    ) -> Result<BeginOperationData, Error> {
        let asset_id = transfer_info.asset_info.contract_id.to_string();
        let mut rejected = HashSet::new();
        let mut reject_lists = RejectLists::new();
        let mut transfer_info_map = BTreeMap::from([(asset_id.clone(), transfer_info.clone())]);
        loop {
            match self
                ._prepare_transfer_psbt_wasm(
                    &mut transfer_info_map,
                    false,
                    unspents.clone(),
                    input_unspents,
                    witness_recipients,
                    fee_rate_checked,
                    min_confirmations,
                    None,
                    None,
                    operation_secret_key.clone(),
                    sender_transport_endpoint.clone(),
                    runtime,
                    &mut rejected,
                    &mut reject_lists,
                    dry_run,
                )
                .await?
            {
                PrepareTransferPsbtResult::Retry => {
                    // select the inputs again, without the rejected ones
                    let assignments_needed =
                        transfer_info_map[&asset_id].assignments_needed.clone();
                    let asset_spend = self._select_rgb_inputs(
                        asset_id.clone(),
                        &assignments_needed,
                        input_unspents.to_vec(),
                        &mut SelectedInputs::default(),
                        Self::max_input_allocations(&transfer_info_map[&asset_id].main_transition),
                    )?;
                    transfer_info_map = BTreeMap::from([(
                        asset_id.clone(),
                        InfoAssetTransfer {
                            asset_spend,
                            assignments_needed,
                            ..transfer_info.clone()
                        },
                    )]);
                }
                PrepareTransferPsbtResult::Success(begin_data) => return Ok(begin_data),
            }
        }
    }

    async fn _wait_consignment_async(
        &mut self,
        batch_transfer: &DbBatchTransfer,
        db_data: &DbData,
    ) -> Result<Option<DbBatchTransfer>, Error> {
        debug!(self.logger, "Waiting consignment...");

        let batch_transfer_data =
            batch_transfer.get_transfers(&db_data.asset_transfers, &db_data.transfers)?;
        let (asset_transfer, transfer) =
            self.database.get_incoming_transfer(&batch_transfer_data)?;
        let recipient_id = transfer
            .recipient_id
            .clone()
            .expect("transfer should have a recipient ID");
        debug!(self.logger, "Recipient ID: {recipient_id}");
        if transfer.uses_out_of_band_exchange() {
            debug!(self.logger, "Skipping consignment exchange out-of-band");
            return Ok(None);
        }

        let tte_data = self
            .database
            .get_transfer_transport_endpoints_data(transfer.idx)?;

        let mut updated_batch_transfer: DbBatchTransferActMod = batch_transfer.clone().into();

        // the recipient's per-operation Ed25519 secret seed (used to derive the shared secret)
        let recipient_seed =
            batch_transfer
                .operation_secret_key
                .clone()
                .ok_or_else(|| Error::Internal {
                    details: s!("missing operation secret key"),
                })?;

        // if the consignment was downloaded in a previous attempt that failed for a transient
        // reason, reuse it instead of hitting the proxy again
        let cached = match (
            self.received_consignments
                .contains_key(&self.get_receive_dir(&transfer)),
            self.received_consignment_meta
                .get(&self.get_receive_dir(&transfer)),
        ) {
            (true, Some(meta)) => meta.transfer_id.clone().and_then(|cached_transfer_id| {
                tte_data
                    .iter()
                    .find(|(tte, te)| {
                        tte.kind == TransportEndpointKind::RecipientProxy
                            && meta
                                .proxy_url
                                .as_ref()
                                .map_or(tte.used, |url| url == &te.endpoint)
                    })
                    .map(|(tte, te)| {
                        (
                            tte.clone(),
                            ProxyReceiveData {
                                proxy_url: te.endpoint.clone(),
                                transfer_id: cached_transfer_id,
                                sender_proxy: meta.sender_transport_endpoint.clone(),
                                sender_pubkey: meta.sender_pubkey.clone(),
                                consignment_hash: meta.consignment_hash.clone(),
                                recipient_encryption: transfer.recipient_encryption,
                                batch: meta.batch,
                            },
                        )
                    })
            }),
            _ => None,
        };
        let data = if let Some((cached_tte, data)) = cached {
            debug!(
                self.logger,
                "Reusing previously-downloaded consignment for {recipient_id}"
            );
            if !cached_tte.used {
                let mut updated_tte: DbTransferTransportEndpointActMod = cached_tte.into();
                updated_tte.used = ActiveValue::Set(true);
                self.database
                    .update_transfer_transport_endpoint(&mut updated_tte)?;
            }
            if transfer.consignment_hash.is_none() || transfer.proxy_transfer_id.is_none() {
                let mut ut: DbTransferActMod = transfer.clone().into();
                ut.consignment_hash = ActiveValue::Set(Some(data.consignment_hash.clone()));
                ut.proxy_transfer_id = ActiveValue::Set(Some(data.transfer_id.clone()));
                self.database.update_transfer(&mut ut)?;
            }
            if !tte_data
                .iter()
                .any(|(tte, _)| tte.kind == TransportEndpointKind::SenderProxy)
            {
                self.save_sender_transport_endpoint(transfer.idx, &data.sender_proxy)?;
            }
            data
        } else {
            // discover the transfer to the invoice and download its consignment
            let recipient_pk = hex::encode(transfer.recipient_pubkey.as_ref().ok_or_else(
                || Error::Internal {
                    details: s!("missing recipient pubkey"),
                },
            )?);
            let invoice_id = invoice_id(&recipient_id, &recipient_pk);
            // discover_invoice_transfers finds reusable transfers and sets their transfer ID.
            if transfer.invoice_idx.is_some() && transfer.proxy_transfer_id.is_none() {
                return Ok(None);
            }
            let mut proxy_res = None;
            let mut lookup_failure = None;
            for (transfer_transport_endpoint, transport_endpoint) in tte_data {
                if transfer_transport_endpoint.kind != TransportEndpointKind::RecipientProxy {
                    continue;
                }
                let lookup = match &transfer.proxy_transfer_id {
                    // Download a discovered transfer from the endpoint where it was found.
                    Some(transfer_id) if transfer_transport_endpoint.used => self
                        .fetch_invoice_transfer(
                            &transport_endpoint.endpoint,
                            &invoice_id,
                            transfer_id,
                        )
                        .await
                        .map(|res| res.map(|r| (transfer_id.clone(), r))),
                    Some(_) => Ok(None),
                    None => {
                        self.find_invoice_transfer(
                            &transport_endpoint.endpoint,
                            &invoice_id,
                            &recipient_seed,
                        )
                        .await
                    }
                };
                let found = match lookup {
                    Ok(Some(found)) => found,
                    Ok(None) => {
                        info!(
                            self.logger,
                            "Skipping transport endpoint: {:?}", &transport_endpoint
                        );
                        continue;
                    }
                    Err(e) if proxy_lookup_failed(&e) => {
                        warn!(self.logger, "Receive lookup failed: {e}");
                        lookup_failure.get_or_insert(e);
                        continue;
                    }
                    Err(e) => return Err(e),
                };

                proxy_res = Some((transport_endpoint.endpoint, found));
                let mut updated_tte: DbTransferTransportEndpointActMod =
                    transfer_transport_endpoint.into();
                updated_tte.used = ActiveValue::Set(true);
                self.database
                    .update_transfer_transport_endpoint(&mut updated_tte)?;
                break;
            }
            let Some((proxy_url, (transfer_id, result))) = proxy_res else {
                return lookup_failure.map_or(Ok(None), Err);
            };
            let data = self.proxy_receive_data(&transfer, proxy_url, transfer_id, &result)?;
            let Some(consignment) =
                self.decrypt_received_consignment(&result.consignment, &data, &recipient_seed)
            else {
                // An unreadable consignment is not a known mint, so it gets a NACK.
                let res = self
                    ._refuse_consignment_async(
                        &ReceiveMode::Proxy(&data),
                        &transfer,
                        &recipient_seed,
                        &mut updated_batch_transfer,
                        false,
                    )
                    .await?;
                self.release_handled_transfer(
                    &transfer,
                    &data.proxy_url,
                    &data.transfer_id,
                    &recipient_seed,
                    res.as_ref(),
                );
                return Ok(res);
            };
            self.record_received_consignment(&transfer, &data, consignment)?;
            data
        };

        let res = self
            ._process_received_consignment_async(
                batch_transfer,
                &asset_transfer,
                &transfer,
                &ReceiveMode::Proxy(&data),
                &recipient_seed,
                &mut updated_batch_transfer,
            )
            .await?;
        self.release_handled_transfer(
            &transfer,
            &data.proxy_url,
            &data.transfer_id,
            &recipient_seed,
            res.as_ref(),
        );
        Ok(res)
    }

    /// The data of a transfer downloaded from a recipient proxy for `transfer`.
    fn proxy_receive_data(
        &self,
        transfer: &DbTransfer,
        proxy_url: String,
        transfer_id: String,
        result: &GetConsignmentResponse,
    ) -> Result<ProxyReceiveData, Error> {
        Ok(ProxyReceiveData {
            proxy_url,
            transfer_id,
            // Convert the RgbTransport (rpc://) sender endpoint to an HTTP URL.
            sender_proxy: self.convert_transport_endpoint_url(&result.sender_transport_endpoint)?,
            sender_pubkey: result.sender_pk.clone(),
            consignment_hash: result.consignment_hash.clone(),
            recipient_encryption: transfer.recipient_encryption,
            batch: result.batch,
        })
    }

    /// Decrypt the consignment if needed. Return `None` on failure.
    /// A malformed payload is a failure.
    fn decrypt_received_consignment(
        &self,
        consignment: &str,
        data: &ProxyReceiveData,
        recipient_seed: &[u8],
    ) -> Option<Vec<u8>> {
        Self::decrypt_payload_with_shared_key(
            consignment,
            data.recipient_encryption,
            recipient_seed,
            &data.sender_pubkey,
            &data.consignment_hash,
        )
        .inspect_err(|_| error!(self.logger, "Failed to decrypt/verify consignment"))
        .ok()
    }

    /// Keep the consignment and its metadata, so processing does not download it again.
    /// Also save the transfer ID, the consignment hash and the sender endpoint (for the ACK).
    /// The data is kept after the database writes, so a failed write keeps none.
    fn record_received_consignment(
        &mut self,
        transfer: &DbTransfer,
        data: &ProxyReceiveData,
        consignment: Vec<u8>,
    ) -> Result<(), Error> {
        let mut ut: DbTransferActMod = transfer.clone().into();
        ut.consignment_hash = ActiveValue::Set(Some(data.consignment_hash.clone()));
        ut.proxy_transfer_id = ActiveValue::Set(Some(data.transfer_id.clone()));
        self.database.update_transfer(&mut ut)?;
        self.save_sender_transport_endpoint(transfer.idx, &data.sender_proxy)?;
        let receive_dir = self.get_receive_dir(transfer);
        self.received_consignments
            .insert(receive_dir.clone(), consignment);
        self.received_consignment_meta.insert(
            receive_dir,
            ReceivedConsignmentMeta {
                proxy_url: Some(data.proxy_url.clone()),
                transfer_id: Some(data.transfer_id.clone()),
                sender_transport_endpoint: data.sender_proxy.clone(),
                sender_pubkey: data.sender_pubkey.clone(),
                consignment_hash: data.consignment_hash.clone(),
                batch: data.batch,
            },
        );
        Ok(())
    }

    /// After the ACK or refusal (`handled`), let the proxy delete the transfer data after the save.
    /// The transfer still counts in the invoice quota.
    /// A refused reusable transfer is deleted instead, which frees its quota slot.
    fn release_handled_transfer(
        &mut self,
        transfer: &DbTransfer,
        proxy_url: &str,
        transfer_id: &str,
        recipient_seed: &[u8],
        handled: Option<&DbBatchTransfer>,
    ) {
        let Some(updated) = handled else {
            return;
        };
        let delete = transfer.invoice_idx.is_some() && updated.status == TransferStatus::Failed;
        self.release_transfer_data_on_commit(proxy_url, transfer_id, recipient_seed, delete);
    }

    /// Find new transfers of live reusable invoices (of `asset_id`, if given) on their proxies.
    /// A transfer is stored only after its consignment is downloaded, checked and saved.
    /// Delete rejected and failed transfers from the proxy. A later call retries a failed deletion.
    async fn discover_invoice_transfers(&mut self, asset_id: Option<&str>) -> Result<(), Error> {
        let now = now().unix_timestamp();
        let invoices: Vec<DbInvoice> = self
            .database
            .iter_invoices()?
            .into_iter()
            .filter(|i| i.live(now))
            .filter(|i| asset_id.is_none() || i.asset_id.as_deref() == asset_id)
            .collect();
        if invoices.is_empty() {
            return Ok(());
        }
        let db_data = self.database.get_db_data(false)?;
        for invoice in invoices {
            let mut invoice_transfers: Vec<(DbTransfer, DbBatchTransfer)> = vec![];
            for t in db_data
                .transfers
                .iter()
                .filter(|t| t.invoice_idx == Some(invoice.idx))
            {
                let (_, bt) =
                    t.related_transfers(&db_data.asset_transfers, &db_data.batch_transfers)?;
                invoice_transfers.push((t.clone(), bt));
            }
            invoice_transfers.sort_by_key(|(t, _)| t.idx);
            // The invoice creates the first transfer, which holds its data.
            let Some((first, first_batch)) = invoice_transfers.first().cloned() else {
                continue;
            };
            let mut known: HashSet<String> = invoice_transfers
                .iter()
                .filter_map(|(t, _)| t.proxy_transfer_id.clone())
                .collect();
            let failed: HashSet<String> = invoice_transfers
                .iter()
                .filter(|(_, bt)| bt.failed())
                .filter_map(|(t, _)| t.proxy_transfer_id.clone())
                .collect();
            let mut active = invoice_transfers
                .iter()
                .filter(|(t, bt)| t.proxy_transfer_id.is_some() && !bt.failed())
                .count() as u32;
            let mut first_free = first.proxy_transfer_id.is_none()
                && first_batch.status == TransferStatus::WaitingCounterparty;
            if active >= invoice.quota && failed.is_empty() {
                continue;
            }
            let recipient_id = first
                .recipient_id
                .clone()
                .expect("transfer should have a recipient ID");
            let recipient_pk = hex::encode(first.recipient_pubkey.clone().unwrap_or_default());
            let invoice_id = invoice_id(&recipient_id, &recipient_pk);
            let recipient_seed = first_batch.operation_secret_key.clone().unwrap_or_default();
            let tte_data: Vec<_> = self
                .database
                .get_transfer_transport_endpoints_data(first.idx)?
                .into_iter()
                .filter(|(tte, _)| tte.kind == TransportEndpointKind::RecipientProxy)
                .collect();
            for (tte, te) in &tte_data {
                let Ok(Some(listed)) = self
                    .list_proxy_invoice_transfers(&te.endpoint, &invoice_id, &recipient_seed)
                    .await
                else {
                    continue;
                };
                for (transfer_id, state) in listed {
                    if failed.contains(&transfer_id) {
                        self.release_transfer_data_on_commit(
                            &te.endpoint,
                            &transfer_id,
                            &recipient_seed,
                            true,
                        );
                        continue;
                    }
                    if state != ProxyTransferState::Pending
                        || active >= invoice.quota
                        || known.contains(&transfer_id)
                    {
                        continue;
                    }
                    let Ok(Some(result)) = self
                        ._get_consignment_async(&te.endpoint, &transfer_id)
                        .await
                    else {
                        continue;
                    };
                    if !Self::posted_by_sender(&invoice_id, &transfer_id, &result) {
                        warn!(
                            self.logger,
                            "Deleting transfer {transfer_id}, which does not match its sender pubkey"
                        );
                        self.release_transfer_data(
                            &te.endpoint,
                            &transfer_id,
                            &recipient_seed,
                            true,
                        )
                        .await;
                        continue;
                    }
                    debug!(
                        self.logger,
                        "Discovered transfer {transfer_id} to invoice {}", invoice.idx
                    );
                    let assign_first = first_free;
                    let savepoint = self._transfer_savepoint();
                    // A later refresh discovers a transfer that cannot be saved.
                    let saved = match self.check_discovered_transfer(
                        &first,
                        &invoice,
                        &te.endpoint,
                        &transfer_id,
                        &result,
                        &recipient_seed,
                    ) {
                        Ok(Some((data, consignment))) => {
                            let transfer = if assign_first {
                                let mut updated_tte: DbTransferTransportEndpointActMod =
                                    tte.clone().into();
                                updated_tte.used = ActiveValue::Set(true);
                                self.database
                                    .update_transfer_transport_endpoint(&mut updated_tte)
                                    .map_err(Error::from)
                                    .map(|_| first.clone())
                            } else {
                                self.add_invoice_transfer(
                                    &first,
                                    &first_batch,
                                    &invoice,
                                    &tte_data,
                                    &te.endpoint,
                                    &transfer_id,
                                )
                            };
                            transfer
                                .and_then(|t| {
                                    self.record_received_consignment(&t, &data, consignment)
                                })
                                .map(|_| true)
                        }
                        Ok(None) => Ok(false),
                        Err(e) => Err(e),
                    };
                    match saved {
                        Ok(true) => {
                            first_free &= !assign_first;
                            known.insert(transfer_id);
                            active += 1;
                        }
                        // Send a best-effort NACK and delete it from the proxy to free its quota slot.
                        // It has no local transfer, so a new discovery retries a failed deletion.
                        Ok(false) => {
                            warn!(
                                self.logger,
                                "Refusing transfer {transfer_id}, which cannot pay invoice {}",
                                invoice.idx
                            );
                            if let Ok(sender_proxy) = self
                                .convert_transport_endpoint_url(&result.sender_transport_endpoint)
                                && let Err(e) = self
                                    .sign_and_post_ack(
                                        &sender_proxy,
                                        &transfer_id,
                                        false,
                                        &result.consignment_hash,
                                        &recipient_seed,
                                    )
                                    .await
                            {
                                warn!(self.logger, "Failed to post NACK: {e}");
                            }
                            self.release_transfer_data(
                                &te.endpoint,
                                &transfer_id,
                                &recipient_seed,
                                true,
                            )
                            .await;
                        }
                        Err(e) => {
                            warn!(
                                self.logger,
                                "Failed to save discovered transfer {transfer_id}: {e}"
                            );
                            self._rollback_transfer(savepoint);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Add an incoming transfer to a reusable invoice with the data of the `first` transfer.
    /// Returns the new transfer.
    fn add_invoice_transfer(
        &self,
        first: &DbTransfer,
        first_batch: &DbBatchTransfer,
        invoice: &DbInvoice,
        tte_data: &[(DbTransferTransportEndpoint, DbTransportEndpoint)],
        proxy_url: &str,
        transfer_id: &str,
    ) -> Result<DbTransfer, Error> {
        let batch_transfer_idx = self.database.set_batch_transfer(DbBatchTransferActMod {
            status: ActiveValue::Set(TransferStatus::WaitingCounterparty),
            expiration: ActiveValue::Set(first_batch.expiration),
            created_at: ActiveValue::Set(now().unix_timestamp()),
            min_confirmations: ActiveValue::Set(first_batch.min_confirmations),
            operation_secret_key: ActiveValue::Set(first_batch.operation_secret_key.clone()),
            retention_deadline: ActiveValue::Set(first_batch.retention_deadline),
            ..Default::default()
        })?;
        // Use the invoice asset: an any-asset first transfer takes the asset it receives.
        let asset_transfer_idx = self.database.set_asset_transfer(DbAssetTransferActMod {
            user_driven: ActiveValue::Set(true),
            batch_transfer_idx: ActiveValue::Set(batch_transfer_idx),
            asset_id: ActiveValue::Set(invoice.asset_id.clone()),
            ..Default::default()
        })?;
        let recipient_id = first
            .recipient_id
            .clone()
            .expect("transfer should have a recipient ID");
        // A witness recipient type gets its vout when the consignment is accepted.
        let recipient_type = match &first.recipient_type {
            Some(RecipientTypeFull::Witness { .. }) => RecipientTypeFull::Witness { vout: None },
            other => other
                .clone()
                .expect("transfer should have a recipient type"),
        };
        // list_proxy_invoice_transfers checks that the transfer ID is a hex digest.
        let receive_dir = format!(
            "{}_{}",
            self.normalize_recipient_id(&recipient_id),
            &transfer_id[..16]
        );
        let transfer_idx = self.database.set_transfer(DbTransferActMod {
            asset_transfer_idx: ActiveValue::Set(asset_transfer_idx),
            requested_assignment: ActiveValue::Set(first.requested_assignment.clone()),
            receive_amount_policy: ActiveValue::Set(first.receive_amount_policy),
            incoming: ActiveValue::Set(true),
            recipient_id: ActiveValue::Set(Some(recipient_id.clone())),
            recipient_type: ActiveValue::Set(Some(recipient_type)),
            invoice_string: ActiveValue::Set(first.invoice_string.clone()),
            recipient_pubkey: ActiveValue::Set(first.recipient_pubkey.clone()),
            recipient_encryption: ActiveValue::Set(first.recipient_encryption),
            invoice_idx: ActiveValue::Set(first.invoice_idx),
            proxy_transfer_id: ActiveValue::Set(Some(transfer_id.to_string())),
            receive_dir: ActiveValue::Set(Some(receive_dir)),
            ..Default::default()
        })?;
        for (_, te) in tte_data {
            self.save_transfer_transport_endpoint(
                transfer_idx,
                &LocalTransportEndpoint {
                    endpoint: te.endpoint.clone(),
                    transport_type: te.transport_type,
                    used: te.endpoint == proxy_url,
                    usable: true,
                },
            )?;
        }
        Ok(self
            .database
            .get_transfer(transfer_idx)?
            .expect("transfer should exist"))
    }

    /// Decrypt a discovered consignment. Return its data and bytes if it can pay `first`:
    /// one destination that no other transfer has received (so a copy of a received transfer is
    /// refused), the expected seal blinding, a supported schema and the invoice asset.
    /// This rejects spam. Processing validates the consignment later.
    fn check_discovered_transfer(
        &self,
        first: &DbTransfer,
        invoice: &DbInvoice,
        proxy_url: &str,
        transfer_id: &str,
        result: &GetConsignmentResponse,
        recipient_seed: &[u8],
    ) -> Result<Option<(ProxyReceiveData, Vec<u8>)>, Error> {
        let Ok(data) = self.proxy_receive_data(
            first,
            proxy_url.to_string(),
            transfer_id.to_string(),
            result,
        ) else {
            error!(self.logger, "Invalid sender transport endpoint");
            return Ok(None);
        };
        let Some(bytes) =
            self.decrypt_received_consignment(&result.consignment, &data, recipient_seed)
        else {
            return Ok(None);
        };
        let consignment = match RgbTransfer::load(&bytes[..]) {
            Ok(c) => c,
            Err(e) => {
                error!(self.logger, "Failed to load consignment: {e}");
                return Ok(None);
            }
        };
        let Ok(asset_schema) = AssetSchema::try_from(consignment.schema_id()) else {
            error!(self.logger, "Consignment has an unknown schema");
            return Ok(None);
        };
        if !self.supports_schema(&asset_schema) {
            error!(
                self.logger,
                "The wallet doesn't support the provided schema: {}", asset_schema
            );
            return Ok(None);
        }
        if invoice
            .asset_id
            .as_ref()
            .is_some_and(|a| *a != consignment.contract_id().to_string())
        {
            error!(
                self.logger,
                "Received a different asset than the expected one"
            );
            return Ok(None);
        }
        let Some(blinding) = Self::proxy_seal_blinding(recipient_seed, &data.sender_pubkey)? else {
            error!(self.logger, "Invalid sender pubkey");
            return Ok(None);
        };
        let matcher = first.receive_matcher(Some(blinding))?;
        let (payments, _) = self.new_payments(&consignment, &matcher, first, None)?;
        if payments.len() != 1 {
            error!(
                self.logger,
                "Consignment does not pay the invoice at a single destination"
            );
            return Ok(None);
        }
        Ok(Some((data, bytes)))
    }

    /// The payments to `transfer` that no transfer other than `except` has received yet, and
    /// whether any was dropped. An incoming, not failed transfer with the same recipient ID has
    /// received a payment when it holds its TXID (and vout, for a witness receive). A repeat payer
    /// carries its earlier payments in the consignment history.
    fn new_payments<'c>(
        &self,
        consignment: &'c RgbTransfer,
        matcher: &ReceiveMatcher,
        transfer: &DbTransfer,
        except: Option<i32>,
    ) -> Result<(Vec<ConsignmentPayment<'c>>, bool), Error> {
        let spent = Self::known_spent_opouts(consignment);
        let payments: Vec<_> = self.find_payments(consignment, matcher, &spent).collect();
        if payments.is_empty() {
            return Ok((payments, false));
        }
        let asset_transfers = self.database.iter_asset_transfers()?;
        let batch_transfers = self.database.iter_batch_transfers()?;
        let mut received = vec![];
        for t in self.database.iter_transfers()? {
            if !t.incoming || Some(t.idx) == except || t.recipient_id != transfer.recipient_id {
                continue;
            }
            let (_, batch) = t.related_transfers(&asset_transfers, &batch_transfers)?;
            if !batch.failed() {
                received.push((batch.txid, t.recipient_type));
            }
        }
        let (already, payments): (Vec<_>, Vec<_>) = payments.into_iter().partition(|p| {
            let txid = p.bundle.witness_id().to_string();
            received.iter().any(|(t_txid, rtype)| {
                t_txid.as_deref() == Some(txid.as_str())
                    && match rtype {
                        Some(RecipientTypeFull::Witness { vout }) => *vout == p.vout,
                        _ => true,
                    }
            })
        });
        Ok((payments, !already.is_empty()))
    }

    #[allow(clippy::too_many_arguments)]
    async fn _process_received_consignment_async(
        &mut self,
        batch_transfer: &DbBatchTransfer,
        asset_transfer: &DbAssetTransfer,
        transfer: &DbTransfer,
        mode: &ReceiveMode<'_>,
        recipient_seed: &[u8],
        updated_batch_transfer: &mut DbBatchTransferActMod,
    ) -> Result<Option<DbBatchTransfer>, Error> {
        let receive_dir = self.get_receive_dir(transfer);
        let consignment_bytes = self
            .received_consignments
            .get(&self.get_receive_dir(transfer))
            .ok_or_else(|| Error::Internal {
                details: s!("consignment not found in memory"),
            })?
            .clone();

        // a consignment waiting for mint locks is validated as far as it can be without them
        if self
            ._waiting_for_mint_locks(transfer, &consignment_bytes)
            .await?
        {
            return Ok(None);
        }

        // a mint already checked, or found below, gets no NACK when refused
        let checked_mint = self
            .received_mints
            .contains_key(&self.get_receive_dir(transfer));
        let mut mint_known = checked_mint;
        let mut runtime = self.rgb_runtime()?;
        let consignment = match RgbTransfer::load(&consignment_bytes[..]) {
            Ok(c) => c,
            Err(e) => {
                error!(self.logger, "Failed to deserialize consignment: {e}");
                return self
                    ._refuse_consignment_async(
                        mode,
                        transfer,
                        recipient_seed,
                        updated_batch_transfer,
                        mint_known,
                    )
                    .await;
            }
        };
        let contract_id = consignment.contract_id();
        let asset_id = contract_id.to_string();
        let asset_schema: AssetSchema = consignment.schema_id().try_into()?;

        if !self.supports_schema(&asset_schema) {
            error!(
                self.logger,
                "The wallet doesn't support the provided schema: {}", asset_schema
            );
            return self
                ._refuse_consignment_async(
                    mode,
                    transfer,
                    recipient_seed,
                    updated_batch_transfer,
                    mint_known,
                )
                .await;
        }

        // validate consignment
        if let Some(aid) = asset_transfer.asset_id.clone()
            && aid != asset_id
        {
            error!(
                self.logger,
                "Received a different asset than the expected one"
            );
            return self
                ._refuse_consignment_async(
                    mode,
                    transfer,
                    recipient_seed,
                    updated_batch_transfer,
                    mint_known,
                )
                .await;
        }

        // refuse a blind receive whose UTXO is gone or has a dropped TX
        let blinded_utxo_idx = match &transfer.recipient_type {
            Some(RecipientTypeFull::Blind { unblinded_utxo }) => {
                match self.database.get_txo(unblinded_utxo)? {
                    Some(txo) if txo.exists || !self.bdk_dropped_tx(&txo.txid) => Some(txo.idx),
                    _ => {
                        warn!(
                            self.logger,
                            "The blinded UTXO {unblinded_utxo} does not exist anymore"
                        );
                        return self
                            ._refuse_consignment_async(
                                mode,
                                transfer,
                                recipient_seed,
                                updated_batch_transfer,
                                mint_known,
                            )
                            .await;
                    }
                }
            }
            _ => None,
        };

        // An out-of-band witness seal has the blinding the sender chose.
        let blinding = match mode {
            ReceiveMode::Proxy(data) => {
                let Some(blinding) =
                    Self::proxy_seal_blinding(recipient_seed, &data.sender_pubkey)?
                else {
                    error!(self.logger, "Invalid sender pubkey");
                    return self
                        ._refuse_consignment_async(
                            mode,
                            transfer,
                            recipient_seed,
                            updated_batch_transfer,
                            mint_known,
                        )
                        .await;
                };
                Some(blinding)
            }
            ReceiveMode::OutOfBand { .. } => None,
        };
        let matcher = transfer.receive_matcher(blinding)?;

        debug!(self.logger, "Validating consignment...");
        let schema_rules = asset_schema.schema_rules();
        let safe_height =
            NonZeroU32::new(self.safe_height(batch_transfer.min_confirmations).await?);
        let validation_config = ValidationConfig {
            chain_net: self.chain_net(),
            // Only schemas with a reject list need the DAG.
            build_ops_dag: asset_schema.supports_reject_list(),
            safe_height,
        };
        #[cfg(test)]
        RECEIVED_CONSIGNMENT_VALIDATIONS.with_borrow_mut(|n| *n += 1);
        let mut pending = match consignment
            .clone()
            .validate_deterministic(&schema_rules, &validation_config)
        {
            Ok(pending) => pending,
            Err(ValidationError::InvalidConsignment(e)) => {
                error!(self.logger, "Consignment is invalid: {}", e);
                return self
                    ._refuse_consignment_async(
                        mode,
                        transfer,
                        recipient_seed,
                        updated_batch_transfer,
                        mint_known,
                    )
                    .await;
            }
            Err(e) => return Err(Self::validation_error(e)),
        };
        let claims = match pending_claims(&mut pending, asset_schema) {
            Ok(claims) => claims,
            Err(Error::ConsignmentValidationFailed { details }) => {
                error!(self.logger, "Consignment is invalid: {details}");
                return self
                    ._refuse_consignment_async(
                        mode,
                        transfer,
                        recipient_seed,
                        updated_batch_transfer,
                        mint_known,
                    )
                    .await;
            }
            Err(e) => return Err(e),
        };
        let (mut payments, any_received) =
            self.new_payments(&consignment, &matcher, transfer, Some(transfer.idx))?;
        if payments.len() != 1 {
            if payments.is_empty() && any_received {
                error!(
                    self.logger,
                    "The payment has already been received by another transfer"
                );
            } else if payments.is_empty() {
                error!(
                    self.logger,
                    "Cannot find any unspent assignment paying this recipient"
                );
            } else {
                error!(
                    self.logger,
                    "Consignment pays this recipient at {} destinations, refusing it as ambiguous",
                    payments.len()
                );
            }
            return self
                ._refuse_consignment_async(
                    mode,
                    transfer,
                    recipient_seed,
                    updated_batch_transfer,
                    mint_known,
                )
                .await;
        }
        let ConsignmentPayment {
            bundle: paying_bundle,
            vout,
            receiving,
        } = payments.remove(0);
        let witness_id = paying_bundle.witness_id();
        let txid = witness_id.to_string();

        let single_allocation = receiving.len() == 1;
        #[cfg(test)]
        let single_allocation =
            single_allocation || MOCK_ACCEPT_MULTIPLE_ALLOCATIONS.with_borrow(|a| *a);
        if !single_allocation {
            error!(
                self.logger,
                "Consignment pays this recipient {} allocations, refusing it",
                receiving.len()
            );
            return self
                ._refuse_consignment_async(
                    mode,
                    transfer,
                    recipient_seed,
                    updated_batch_transfer,
                    mint_known,
                )
                .await;
        }

        // The mint that pays this recipient, not a mint in its history.
        let paying_opid = paying_mint_opid(
            asset_schema,
            paying_bundle,
            receiving.keys().map(|opout| opout.op),
        );

        // Refuse an assignment of a type the invoice does not request, or an amount its receive
        // amount policy refuses. A mint must pay the requested amount exactly, because its lock
        // must equal the amount minted. A donation is already broadcast: a refusal does not stop it.
        let donation_tx = Self::donation_signed_tx(&paying_bundle.tx);
        let receive_amount_policy = if paying_opid.is_some() {
            Some(ReceiveAmountPolicy::Exact)
        } else if donation_tx.is_some() {
            None
        } else {
            Some(
                transfer
                    .receive_amount_policy
                    .unwrap_or(ReceiveAmountPolicy::Whatever),
            )
        };
        if let Some(policy) = receive_amount_policy
            && let Some(requested) = transfer
                .requested_assignment
                .as_ref()
                .filter(|a| **a != Assignment::Any)
            && let Some(received) = receiving.values().next()
            && !received_matches_requested(requested, policy, received)
        {
            error!(
                self.logger,
                "Received {received:?}, requested {requested:?} with policy {policy:?}"
            );
            return self
                ._refuse_consignment_async(
                    mode,
                    transfer,
                    recipient_seed,
                    updated_batch_transfer,
                    mint_known,
                )
                .await;
        }

        // The mint that pays this recipient. Its lock must equal the amount received, and all of
        // that amount must come from this mint.
        let mut paying_claim = None;
        if let Some(paying_opid) = paying_opid {
            if matches!(mode, ReceiveMode::OutOfBand { .. }) {
                error!(
                    self.logger,
                    "Consignment is a mint, which cannot be received out-of-band"
                );
                return self
                    ._refuse_consignment_async(
                        mode,
                        transfer,
                        recipient_seed,
                        updated_batch_transfer,
                        mint_known,
                    )
                    .await;
            }
            let claim = claims.as_ref().and_then(|p| {
                p.claims
                    .iter()
                    .find(|Claim::Lock { opid, .. }| *opid == paying_opid)
                    .cloned()
            });
            let minted = claim.as_ref().map(|Claim::Lock { amount, .. }| *amount);
            let received = receiving.values().map(|a| a.main_amount()).sum::<u64>();
            if minted != Some(received) || receiving.keys().any(|opout| opout.op != paying_opid) {
                error!(
                    self.logger,
                    "Mint of {minted:?} pays this recipient {received} from it, refusing it"
                );
                return self
                    ._refuse_consignment_async(
                        mode,
                        transfer,
                        recipient_seed,
                        updated_batch_transfer,
                        mint_known,
                    )
                    .await;
            }
            paying_claim = claim;
        }
        // Pending allocations and unpaid invoices count because they may still settle.
        let receive_outpoint = match &transfer.recipient_type {
            Some(RecipientTypeFull::Blind { unblinded_utxo }) => unblinded_utxo.clone(),
            Some(RecipientTypeFull::Witness { .. }) => Outpoint {
                txid: txid.clone(),
                vout: vout.ok_or(InternalError::Unexpected)?,
            },
            _ => return Err(InternalError::Unexpected.into()),
        };
        let taken = self.count_utxo_taken_slots(
            &receive_outpoint,
            &asset_id,
            transfer.idx,
            asset_transfer.idx,
        )?;
        let max_per_utxo = self.max_allocations_per_utxo() as usize;
        if taken.all + taken.invoices + receiving.len() > max_per_utxo {
            error!(
                self.logger,
                "Consignment pays {} allocation(s) to a UTXO already holding {} and with {} other \
                 unpaid invoice(s), exceeding the {max_per_utxo} allowed per UTXO",
                receiving.len(),
                taken.all,
                taken.invoices
            );
            return self
                ._refuse_consignment_async(
                    mode,
                    transfer,
                    recipient_seed,
                    updated_batch_transfer,
                    mint_known,
                )
                .await;
        }
        if taken.asset + taken.invoices + receiving.len() > max_utxo_asset_allocations() {
            error!(
                self.logger,
                "Consignment pays {} allocation(s) of the asset to a UTXO already holding {} and \
                 with {} other unpaid invoice(s), exceeding the {} a UTXO can hold and still be \
                 spent",
                receiving.len(),
                taken.asset,
                taken.invoices,
                max_utxo_asset_allocations()
            );
            return self
                ._refuse_consignment_async(
                    mode,
                    transfer,
                    recipient_seed,
                    updated_batch_transfer,
                    mint_known,
                )
                .await;
        }
        let received_amount: u128 = receiving
            .values()
            .map(|a| u128::from(a.main_amount()))
            .sum();
        if taken.asset_amount + received_amount > u128::from(u64::MAX) {
            error!(
                self.logger,
                "Consignment pays {received_amount} of the asset to a UTXO already holding {}, \
                 exceeding the {} a UTXO can hold and still be spent",
                taken.asset_amount,
                u64::MAX
            );
            return self
                ._refuse_consignment_async(
                    mode,
                    transfer,
                    recipient_seed,
                    updated_batch_transfer,
                    mint_known,
                )
                .await;
        }
        // A UTXO holds at most one mint right of an asset.
        if receiving.values().any(|a| *a == Assignment::MintRight) && taken.mint_rights > 0 {
            error!(
                self.logger,
                "Consignment pays a mint right to a UTXO already holding or due to receive one"
            );
            return self
                ._refuse_consignment_async(
                    mode,
                    transfer,
                    recipient_seed,
                    updated_batch_transfer,
                    mint_known,
                )
                .await;
        }

        let received_mint = paying_claim
            .as_ref()
            .map(|claim| {
                let Claim::Lock {
                    opid,
                    amount,
                    before_block,
                    ..
                } = claim;
                let BridgeLocation::Evm(EvmContract { chain_id, address }) =
                    BridgedFungibleAsset::bridge_location(&consignment.genesis).map_err(|e| {
                        Error::Internal {
                            details: format!("unexpected bridge location error: {e:?}"),
                        }
                    })?;
                Ok::<_, Error>(ReceivedMint {
                    opid: opid.to_string(),
                    lock_id: LockId::from(claim).to_string(),
                    amount: *amount,
                    before_block: *before_block,
                    evm_chain_id: chain_id,
                    bridge_contract: address.to_string(),
                })
            })
            .transpose()?;
        mint_known |= received_mint.is_some();
        // a mint whose lock may be made completes whatever the wallet does: the reject list is
        // not checked again for a mint already checked, nor for one whose lock is recorded
        let mut committed_mint = checked_mint;
        let mut bridge = None;
        match self._resolve_claims(&mut pending, claims.as_ref()).await {
            Err(e @ Error::MintLockExpired { .. }) => {
                error!(self.logger, "{e}");
                return self
                    ._refuse_consignment_async(
                        mode,
                        transfer,
                        recipient_seed,
                        updated_batch_transfer,
                        mint_known,
                    )
                    .await;
            }
            Err(e) => return Err(e),
            Ok(ClaimsResolution::Retry(_)) => return Ok(None),
            Ok(ClaimsResolution::NoClaims) => {}
            Ok(ClaimsResolution::Resolved {
                evm_client,
                chain_id,
                address,
                unconfirmed,
            }) => {
                let paying_opid = paying_claim.as_ref().map(|Claim::Lock { opid, .. }| *opid);
                if let Some(opid) = &paying_opid
                    && !unconfirmed.contains(opid)
                {
                    debug!(self.logger, "Mint lock already finalized");
                    committed_mint = true;
                }
                if !unconfirmed.is_empty() {
                    let others_unconfirmed =
                        unconfirmed.iter().any(|opid| Some(*opid) != paying_opid);
                    // an unchecked mint waits for the other locks first: look up only those
                    let mut waiting_for = unconfirmed.clone();
                    if received_mint.is_some() && !checked_mint && others_unconfirmed {
                        info!(
                            self.logger,
                            "Mint not checked yet, waiting for the other mints it relies on"
                        );
                        waiting_for.retain(|opid| Some(*opid) != paying_opid);
                    }
                    // check the mint once before the lock, so the user knows what to lock
                    if let Some(mint) = &received_mint
                        && let Some(claim) = &paying_claim
                        && !checked_mint
                        && !others_unconfirmed
                    {
                        if !committed_mint
                            && evm_client
                                .mint_lock_recorded(
                                    &address,
                                    &LockId::from(claim),
                                    mint.amount,
                                    mint.before_block,
                                )
                                .await?
                        {
                            debug!(self.logger, "Mint lock already recorded");
                            committed_mint = true;
                        }
                        if !committed_mint {
                            let max_mint_lock_blocks = self
                                ._evm_chain(chain_id)
                                .expect("configured along with the EVM RPC URL")
                                .max_mint_lock_blocks;
                            let latest_block = evm_client.block_number().await?;
                            if mint.before_block > latest_block.saturating_add(max_mint_lock_blocks)
                            {
                                error!(
                                    self.logger,
                                    "Mint lock has to be included before block {}, more than {} \
                                     blocks after the latest external chain block {}",
                                    mint.before_block,
                                    max_mint_lock_blocks,
                                    latest_block
                                );
                                return self
                                    ._refuse_consignment_async(
                                        mode,
                                        transfer,
                                        recipient_seed,
                                        updated_batch_transfer,
                                        mint_known,
                                    )
                                    .await;
                            }
                        }
                        let mut assumed = pending.clone();
                        let unresolved: Vec<Claim> =
                            assumed.pending().unresolved_claims().cloned().collect();
                        for claim in &unresolved {
                            assumed.pending().resolve_claim(claim).map_err(|e| {
                                Error::Internal {
                                    details: format!("unexpected claim resolution error: {e}"),
                                }
                            })?;
                        }
                        let checked = self
                            ._check_received_consignment(
                                assumed,
                                &consignment,
                                witness_id,
                                &receiving,
                                asset_schema,
                                !committed_mint,
                            )
                            .await?;
                        let Some((valid_consignment, ..)) = checked else {
                            return self
                                ._refuse_consignment_async(
                                    mode,
                                    transfer,
                                    recipient_seed,
                                    updated_batch_transfer,
                                    mint_known,
                                )
                                .await;
                        };
                        // the proxy can delete the media before the mint settles: verify it now
                        if asset_transfer.asset_id.is_none()
                            && self.database.check_asset_exists(asset_id.clone()).is_err()
                            && !self
                                ._contract_media_verified(
                                    &runtime,
                                    &valid_consignment.into_valid_contract(),
                                    asset_schema,
                                    mode,
                                    recipient_seed,
                                )
                                .await?
                        {
                            return self
                                ._refuse_consignment_async(
                                    mode,
                                    transfer,
                                    recipient_seed,
                                    updated_batch_transfer,
                                    mint_known,
                                )
                                .await;
                        }
                        self.received_mints
                            .insert(receive_dir.clone(), mint.clone());
                        // a backup made before the check does not have it: mark one as required
                        self.update_backup_info(false)?;
                    }
                    let claims: Vec<Claim> = pending
                        .pending()
                        .unresolved_claims()
                        .filter(|Claim::Lock { opid, .. }| waiting_for.contains(opid))
                        .cloned()
                        .collect();
                    self.pending_mint_locks.insert(
                        receive_dir.clone(),
                        PendingMintLocks {
                            consignment_digest: hex::encode(sha256_digest(&consignment_bytes)),
                            evm_chain_id: chain_id,
                            bridge_contract: address,
                            claims,
                        },
                    );
                    info!(
                        self.logger,
                        "{} mint lock(s) not found or not confirmed on the external chain yet, \
                         will retry",
                        unconfirmed.len()
                    );
                    return Ok(None);
                }
                // the bridge accounts all the confirmed mints
                bridge = Some((evm_client, address));
            }
        }
        let Some((valid_consignment, received)) = self
            ._check_received_consignment(
                pending,
                &consignment,
                witness_id,
                &receiving,
                asset_schema,
                !committed_mint,
            )
            .await?
        else {
            return self
                ._refuse_consignment_async(
                    mode,
                    transfer,
                    recipient_seed,
                    updated_batch_transfer,
                    mint_known,
                )
                .await;
        };
        let unsafe_txids: BTreeSet<String> = valid_consignment
            .validation_status()
            .warnings
            .iter()
            .filter_map(|w| match w {
                Warning::UnsafeHistory(h) => Some(h),
                _ => None,
            })
            .flat_map(|h| h.values().flatten())
            .map(|t| t.to_string())
            .filter(|t| *t != txid)
            .collect();
        let is_mint = received_mint.is_some();

        // add asset info to transfer if missing
        if asset_transfer.asset_id.is_none() {
            let exists_check = self.database.check_asset_exists(asset_id.clone());
            if exists_check.is_err() {
                // unknown asset
                debug!(self.logger, "Receiving unknown contract...");
                let valid_contract = valid_consignment.clone().into_valid_contract();

                if !self
                    ._contract_media_verified(
                        &runtime,
                        &valid_contract,
                        asset_schema,
                        mode,
                        recipient_seed,
                    )
                    .await?
                {
                    return self
                        ._refuse_consignment_async(
                            mode,
                            transfer,
                            recipient_seed,
                            updated_batch_transfer,
                            mint_known,
                        )
                        .await;
                }

                self.save_new_asset_internal(
                    &mut runtime,
                    asset_schema,
                    valid_contract,
                    Some(valid_consignment.clone()),
                )?;
                debug!(self.logger, "Contract registered");
            }

            let mut updated_asset_transfer: DbAssetTransferActMod = asset_transfer.clone().into();
            updated_asset_transfer.asset_id = ActiveValue::Set(Some(asset_id.clone()));
            self.database
                .update_asset_transfer(&mut updated_asset_transfer)?;
        }
        if let Some((evm_client, address)) = &bridge {
            self._update_bfa_known_circulating_supply(evm_client, address, asset_id.clone())
                .await?;
        }
        if let Some(mint) = received_mint {
            self.received_mints.insert(receive_dir.clone(), mint);
        }
        // keep the validated consignment for settlement
        self.received_valid_consignments
            .insert(receive_dir.clone(), valid_consignment);

        debug!(
            self.logger,
            "Consignment is valid. Received '{:?}' of contract '{}'", received, asset_id
        );

        updated_batch_transfer.txid = ActiveValue::Set(Some(txid.clone()));

        let utxo_idx = match transfer.recipient_type {
            Some(RecipientTypeFull::Blind { .. }) => {
                blinded_utxo_idx.expect("checked for blind receives")
            }
            Some(RecipientTypeFull::Witness { .. }) => {
                let mut updated_transfer: DbTransferActMod = transfer.clone().into();
                updated_transfer.recipient_type =
                    ActiveValue::Set(Some(RecipientTypeFull::Witness { vout }));
                self.database.update_transfer(&mut updated_transfer)?;
                let outpoint = Outpoint {
                    txid: txid.clone(),
                    vout: vout.unwrap(),
                };
                match self.database.get_txo(&outpoint)? {
                    Some(txo) => txo.idx,
                    None => {
                        let db_utxo = DbTxoActMod {
                            txid: ActiveValue::Set(txid.clone()),
                            vout: ActiveValue::Set(vout.unwrap()),
                            btc_amount: ActiveValue::Set(s!("0")),
                            spent: ActiveValue::Set(false),
                            exists: ActiveValue::Set(false),
                            pending_witness: ActiveValue::Set(true),
                            ..Default::default()
                        };
                        self.database.set_txo(db_utxo)?
                    }
                }
            }
            _ => return Err(InternalError::Unexpected.into()),
        };
        // a consignment can be processed again after its colorings are saved: replace them
        self.database.del_coloring(asset_transfer.idx)?;
        for assignment in received.into_values() {
            let db_coloring = DbColoringActMod {
                txo_idx: ActiveValue::Set(utxo_idx),
                asset_transfer_idx: ActiveValue::Set(asset_transfer.idx),
                r#type: ActiveValue::Set(ColoringType::Receive),
                assignment: ActiveValue::Set(assignment),
            };
            self.database.set_coloring(db_coloring)?;
        }

        // release the stock before awaiting the proxy
        drop(runtime);

        if !unsafe_txids.is_empty() {
            warn!(
                self.logger,
                "Unsafe history detected in consignment: {unsafe_txids:?}"
            );
            self.received_unsafe_txids
                .insert(self.get_receive_dir(transfer), unsafe_txids);
            updated_batch_transfer.status = ActiveValue::Set(TransferStatus::WaitingSafeHeight);
            return Ok(Some(
                self.database
                    .update_batch_transfer(updated_batch_transfer)?,
            ));
        }

        self._ack_received_consignment(
            batch_transfer,
            transfer,
            updated_batch_transfer,
            mode,
            recipient_seed,
            donation_tx,
            is_mint,
        )
        .await
    }

    async fn _wait_ack_async(
        &mut self,
        batch_transfer: &DbBatchTransfer,
        db_data: &mut DbData,
    ) -> Result<Option<DbBatchTransfer>, Error> {
        debug!(self.logger, "Waiting ACK...");

        let mut batch_transfer_data =
            batch_transfer.get_transfers(&db_data.asset_transfers, &db_data.transfers)?;

        // collect the (shared) sender proxy endpoint and the IDs of the transfers registered on it
        let mut transfer_ids: Vec<String> = vec![];
        let mut sender_proxy: Option<String> = None;
        for asset_transfer_data in &batch_transfer_data.asset_transfers_data {
            for transfer in &asset_transfer_data.transfers {
                let transfer_sender_proxy = self
                    .database
                    .get_transfer_transport_endpoints_data(transfer.idx)?
                    .into_iter()
                    .find(|(tte, _)| tte.kind == TransportEndpointKind::SenderProxy)
                    .map(|(_, ce)| ce.endpoint);
                let Some(transfer_sender_proxy) = transfer_sender_proxy else {
                    continue;
                };
                // a SenderProxy endpoint is only ever saved for a proxy recipient transfer, which
                // always has a transfer ID: a missing one is corrupted data
                let tid = transfer
                    .proxy_transfer_id
                    .clone()
                    .ok_or_else(|| Error::Internal {
                        details: format!(
                            "transfer {} has a sender proxy endpoint but no transfer ID",
                            transfer.idx
                        ),
                    })?;
                transfer_ids.push(tid);
                if sender_proxy.is_none() {
                    sender_proxy = Some(transfer_sender_proxy);
                }
            }
        }
        let Some(sender_proxy) = sender_proxy else {
            // no sender proxy registered (e.g. donation): nothing to wait for here
            return Ok(None);
        };

        // ack.get is authenticated: sign the request with the operation (sender) key
        let seed: [u8; 32] = batch_transfer
            .operation_secret_key
            .clone()
            .unwrap_or_default()
            .try_into()
            .map_err(|_| Error::Internal {
                details: s!("invalid operation secret key"),
            })?;
        let sk = ed25519_from_seed(&seed);
        let proxy_client = ProxyClient::new(&sender_proxy)?;
        let ack_res = get_ack_signed(&proxy_client, &transfer_ids, &sk).await?;
        debug!(self.logger, "ACK get response: {:?}", ack_res);
        if let Some(err) = ack_res.error {
            // the sender proxy no longer knows the operation: the ACKs cannot be retrieved anymore
            // and whether the TX was released cannot be known, so settle via the chain if a
            // recipient broadcast it, otherwise keep waiting until the broadcast deadline has
            // passed on the proxy's clock too
            check_get_ack_error(err)?;
            return self
                .settle_untrusted_batch(
                    batch_transfer,
                    "the sender proxy no longer knows the operation",
                    Error::OperationNotFound,
                )
                .await
                .map(Some);
        }
        let ack_data = ack_res.result.ok_or_else(|| Error::Proxy {
            details: s!("missing ack.get result"),
        })?;

        for asset_transfer_data in batch_transfer_data.asset_transfers_data.iter_mut() {
            for transfer in asset_transfer_data.transfers.iter_mut() {
                if transfer.ack.is_some() {
                    continue;
                }
                let tte_data = self
                    .database
                    .get_transfer_transport_endpoints_data(transfer.idx)?;
                // a transfer with no transport endpoints at all has nothing to poll
                if tte_data.is_empty() {
                    continue;
                }
                let transfer_id =
                    transfer
                        .proxy_transfer_id
                        .clone()
                        .ok_or_else(|| Error::Internal {
                            details: format!(
                                "transfer {} has transport endpoints but no transfer ID",
                                transfer.idx
                            ),
                        })?;
                debug!(self.logger, "Transfer ID: {transfer_id}");
                // a transfer absent from the response has not been responded to yet
                let Some(ack) = ack_data.acks.get(&transfer_id).copied() else {
                    continue;
                };

                // verify the recipient's ACK signature
                let pubkey = transfer
                    .recipient_pubkey
                    .as_ref()
                    .ok_or_else(|| Error::Internal {
                        details: s!("missing recipient pubkey"),
                    })?;
                let vk = verifying_key_from_bytes(pubkey)?;
                let consignment_hash =
                    transfer
                        .consignment_hash
                        .clone()
                        .ok_or_else(|| Error::Internal {
                            details: s!("missing consignment hash"),
                        })?;
                let digest = Self::ack_digest(&transfer_id, ack, &consignment_hash);
                // A missing or malformed signature counts as one that does not verify.
                let sig_bytes = ack_data
                    .signatures
                    .as_ref()
                    .and_then(|signatures| signatures.get(&transfer_id))
                    .and_then(|sig_hex| sig_hex.as_deref())
                    .and_then(|sig_hex| hex::decode(sig_hex).ok())
                    .filter(|sig_bytes| verify_ed25519(&vk, &digest, sig_bytes));
                let Some(sig_bytes) = sig_bytes else {
                    // the proxy served an ACK the recipient never signed, so it is corrupt or
                    // forging ACKs and nothing it says can be trusted. The batch cannot be failed
                    // right away either, as the proxy may have released the TX, so it is settled
                    // like one the proxy lost, surfacing the error while waiting
                    return self
                        .settle_untrusted_batch(
                            batch_transfer,
                            "the sender proxy serves an invalid ACK signature",
                            Error::InvalidContentSignature,
                        )
                        .await
                        .map(Some);
                };

                let mut updated_transfer: DbTransferActMod = transfer.clone().into();
                updated_transfer.ack = ActiveValue::Set(Some(ack));
                updated_transfer.ack_signature = ActiveValue::Set(Some(sig_bytes.clone()));
                self.database.update_transfer(&mut updated_transfer)?;
                transfer.ack = Some(ack);
                transfer.ack_signature = Some(sig_bytes);
            }
        }

        let mut batch_transfer_transfers: Vec<DbTransfer> = vec![];
        batch_transfer_data
            .asset_transfers_data
            .iter()
            .for_each(|atd| batch_transfer_transfers.extend(atd.transfers.clone()));
        self.try_complete_batch(batch_transfer, &batch_transfer_transfers)
            .await
    }

    /// Record the out-of-band ACK for an out-of-band recipient of an outgoing
    /// [`TransferStatus::WaitingCounterparty`] batch transfer, identified by its `recipient_id`,
    /// after the ACK has been received out-of-band.
    ///
    /// Incoming transfers and historical sends with the same recipient ID are ignored. If several
    /// pending outgoing out-of-band sends match, returns [`Error::CannotProvideOutOfBandAck`]
    /// without recording an ACK, since the recipient ID alone cannot identify the intended send.
    /// This happens e.g. when a batch still waiting for other recipients' ACKs and a later send
    /// both go to this recipient. Fail one of the sends with
    /// [`fail_transfers`](Wallet::fail_transfers), or wait for it to complete, then call this again.
    ///
    /// This is the out-of-band counterpart of the proxy ACK flow driven by
    /// [`refresh`](Wallet::refresh). The batch is broadcast only once every recipient has ACKed
    /// through this call. A batch waiting for ACKs cannot (temporarily, see
    /// [`send_begin`](Wallet::send_begin)) mix out-of-band and proxy recipients. Recipients that
    /// use a proxy are refused here, as `refresh` completes them.
    ///
    /// Returns the broadcast [`OperationResult`] (transfer moved to
    /// [`TransferStatus::WaitingConfirmations`]) when this ACK completed the batch, or `None` when
    /// the batch still has recipients waiting to ACK.
    ///
    /// The call takes no abort signal: its broadcast and save run to the end.
    pub async fn provide_out_of_band_ack(
        &mut self,
        online: Online,
        recipient_id: String,
    ) -> Result<Option<OperationResult>, Error> {
        info!(
            self.logger,
            "Providing out-of-band ACK for recipient {recipient_id}..."
        );
        self.check_online(online)?;
        let cp = self.checkpoint("provide_out_of_band_ack");
        let res = crate::abort::end(async {
            let res = self._provide_out_of_band_ack(recipient_id).await?;
            self.update_backup_info(false)?;
            Ok(res)
        })
        .await;
        let res = crate::abort::shield(self.commit(cp, res, |_| false)).await;
        info!(self.logger, "Provide out-of-band ACK completed");
        res
    }

    async fn _provide_out_of_band_ack(
        &mut self,
        recipient_id: String,
    ) -> Result<Option<OperationResult>, Error> {
        let db_data = self.database.get_db_data(false)?;
        let mut found = false;
        let mut outgoing = false;
        let mut pending = false;
        let mut candidate = None;
        // Several transfers can share a recipient ID. Only one pending send can take the ACK.
        for transfer in db_data
            .transfers
            .iter()
            .filter(|t| t.recipient_id.as_deref() == Some(recipient_id.as_str()))
        {
            found = true;
            let (_, batch_transfer) =
                transfer.related_transfers(&db_data.asset_transfers, &db_data.batch_transfers)?;
            if transfer.incoming {
                continue;
            }
            outgoing = true;
            if batch_transfer.status != TransferStatus::WaitingCounterparty {
                continue;
            }
            pending = true;
            // A sender proxy row alone does not make the recipient automated.
            let tte_data = self
                .database
                .get_transfer_transport_endpoints_data(transfer.idx)?;
            if tte_data
                .iter()
                .any(|(tte, _)| tte.kind == TransportEndpointKind::RecipientProxy)
            {
                continue;
            }
            if candidate.is_some() {
                return Err(Error::CannotProvideOutOfBandAck {
                    details: s!("recipient ID matches several pending sends"),
                });
            }
            candidate = Some((transfer.clone(), batch_transfer));
        }
        let (transfer, batch_transfer) =
            candidate.ok_or_else(|| Error::CannotProvideOutOfBandAck {
                details: if !found {
                    s!("no transfer found for the provided recipient ID")
                } else if !outgoing {
                    s!("only outgoing transfers can be ACKed")
                } else if !pending {
                    s!("only WaitingCounterparty transfers can be ACKed")
                } else {
                    s!(
                        "recipient uses an automated transport; use refresh() to complete it instead"
                    )
                },
            })?;
        // Read the entropy now: the broadcast drops the batch info.
        let txid = batch_transfer
            .txid
            .clone()
            .expect("outgoing batch transfer should have a TXID");
        let entropy = self
            .transfer_artifacts
            .get(&txid)
            .and_then(|a| a.batch_info.as_ref())
            .map(|i| i.entropy)
            .ok_or_else(|| Error::MissingTransferArtifacts { txid: txid.clone() })?;

        if transfer.ack != Some(true) {
            let mut updated_transfer: DbTransferActMod = transfer.clone().into();
            updated_transfer.ack = ActiveValue::Set(Some(true));
            self.database.update_transfer(&mut updated_transfer)?;
        }
        let batch_transfer_data =
            batch_transfer.get_transfers(&db_data.asset_transfers, &db_data.transfers)?;
        let mut transfers: Vec<DbTransfer> = batch_transfer_data
            .asset_transfers_data
            .into_iter()
            .flat_map(|atd| atd.transfers)
            .collect();
        // `db_data` predates the ACK.
        for t in transfers.iter_mut().filter(|t| t.idx == transfer.idx) {
            t.ack = Some(true);
        }
        let Some(updated) = self.try_complete_batch(&batch_transfer, &transfers).await? else {
            return Ok(None);
        };
        if updated.status != TransferStatus::WaitingConfirmations {
            return Err(Error::CannotProvideOutOfBandAck {
                details: s!("transfer could not be completed"),
            });
        }
        Ok(Some(OperationResult {
            txid,
            batch_transfer_idx: updated.idx,
            entropy,
        }))
    }

    async fn try_complete_batch(
        &mut self,
        batch_transfer: &DbBatchTransfer,
        transfers: &[DbTransfer],
    ) -> Result<Option<DbBatchTransfer>, Error> {
        if transfers.iter().any(|t| t.ack == Some(false)) {
            return Ok(Some(self._fail_batch_transfer(batch_transfer)?));
        }
        if !transfers.iter().all(|t| t.ack == Some(true)) {
            return Ok(None);
        }

        // a cancelled send is not broadcast: it completes only if its TX is on-chain
        if self.is_send_cancelled(batch_transfer, false) {
            debug!(
                self.logger,
                "Every recipient ACKed the cancelled send, not broadcasting it"
            );
            return self.complete_batch_if_tx_on_chain(batch_transfer).await;
        }

        // every recipient has ACKed: broadcast the transaction if transfer hasn't expired

        // don't broadcast a transfer that has expired: past its expiration the recipient is
        // allowed to fail it. When every ACK came (signed) from the sender proxy, the proxy
        // released the TX to the recipients, so the transfer cannot simply be failed anymore: the
        // TX is broadcast while no invoice has expired, while past that a recipient that didn't
        // obtain the TX may have failed the transfer, so the transfer only progresses if the TX is
        // found on-chain and can otherwise only be failed after spending one of its inputs
        let released = transfers.iter().all(|t| t.ack_signature.is_some());
        let now = now().unix_timestamp();
        if !released && batch_transfer.is_expired(now) {
            debug!(
                self.logger,
                "Transfer expired before broadcast, failing it instead of broadcasting"
            );
            return Ok(Some(self._fail_batch_transfer(batch_transfer)?));
        }
        if released && Self::any_invoice_expired(transfers, now) {
            if let Some(updated) = self.complete_batch_if_tx_on_chain(batch_transfer).await? {
                return Ok(Some(updated));
            }
            // the TX can never confirm once one of its inputs has been spent by another confirmed
            // transaction, which is the only way such an operation can fail
            if self.tx_inputs_spent_elsewhere(batch_transfer)? {
                info!(
                    self.logger,
                    "An input of the TX has been spent by another confirmed transaction, failing the transfer"
                );
                return Ok(Some(self._fail_batch_transfer(batch_transfer)?));
            }
            warn!(
                self.logger,
                "Every recipient ACKed but an invoice has expired: not broadcasting the TX"
            );
            return Ok(None);
        }
        Ok(Some(self.broadcast_batch(batch_transfer).await?))
    }

    /// Whether the invoice expiration of any recipient has passed, accounting for the clock skew
    /// with the recipient.
    fn any_invoice_expired(transfers: &[DbTransfer], now: i64) -> bool {
        transfers
            .iter()
            .filter_map(|t| t.invoice_expiration)
            .any(|exp| now + PROXY_CLOCK_SKEW_MARGIN_SECS as i64 >= exp)
    }

    /// Whether one of the inputs of the TX of an outgoing transfer has been spent by another
    /// confirmed transaction, so that the TX can never confirm.
    fn tx_inputs_spent_elsewhere(&self, batch_transfer: &DbBatchTransfer) -> Result<bool, Error> {
        let Some(txid) = &batch_transfer.txid else {
            return Ok(false);
        };
        let tx = self.signed_tx(txid)?;
        let inputs: HashSet<BdkOutPoint> = tx.input.iter().map(|i| i.previous_output).collect();
        Ok(self.bdk_wallet.transactions().any(|wallet_tx| {
            wallet_tx.chain_position.is_confirmed()
                && wallet_tx.tx_node.txid.to_string() != *txid
                && wallet_tx
                    .tx_node
                    .tx
                    .input
                    .iter()
                    .any(|i| inputs.contains(&i.previous_output))
        }))
    }

    /// The signed TX of an outgoing batch transfer.
    fn signed_tx(&self, txid: &str) -> Result<BdkTransaction, Error> {
        let Some(signed_tx) = self
            .transfer_artifacts
            .get(txid)
            .and_then(|a| a.signed_tx.as_ref())
        else {
            return Err(Error::MissingTransferArtifacts {
                txid: txid.to_string(),
            });
        };
        decode_signed_tx(signed_tx)
    }

    /// Broadcast the TX of an outgoing batch transfer (a no-op on the network if a recipient
    /// already did), update the RGB state and move the transfer to `WaitingConfirmations`.
    async fn broadcast_batch(
        &mut self,
        batch_transfer: &DbBatchTransfer,
    ) -> Result<DbBatchTransfer, Error> {
        let txid = batch_transfer
            .txid
            .as_ref()
            .expect("batch transfer should have a TXID");
        let signed_tx = self.signed_tx(txid)?;
        let fascia = self.transfer_artifacts[txid].fascia()?;
        let mut runtime = self.rgb_runtime()?;
        self._broadcast_signed_tx(signed_tx).await?;
        runtime.consume_fascia(fascia, None)?;
        drop(runtime);
        self.keep_only_consignments(txid);
        let mut updated_batch_transfer: DbBatchTransferActMod = batch_transfer.clone().into();
        updated_batch_transfer.status = ActiveValue::Set(TransferStatus::WaitingConfirmations);
        Ok(self
            .database
            .update_batch_transfer(&mut updated_batch_transfer)?)
    }

    /// Settle an outgoing batch transfer whose sender proxy can no longer be relied upon to tell
    /// whether the signed TX was released (it lost the operation, or serves an ACK with an invalid
    /// or missing signature): complete it if its TX is on-chain, otherwise fail it once its
    /// broadcast deadline (expiration plus the sender proxy retention grace) has passed on the
    /// proxy's clock too, accepting the residual risk of a TX broadcast later anyway.
    ///
    /// While the transfer has to keep waiting, `waiting_error` is returned, so that the refresh
    /// reports why the transfer cannot progress and a fail attempt is denied.
    async fn settle_untrusted_batch(
        &mut self,
        batch_transfer: &DbBatchTransfer,
        reason: &str,
        waiting_error: Error,
    ) -> Result<DbBatchTransfer, Error> {
        if let Some(updated) = self.complete_batch_if_tx_on_chain(batch_transfer).await? {
            return Ok(updated);
        }
        if !broadcast_deadline_passed_beyond_skew_margin(batch_transfer) {
            return Err(waiting_error);
        }
        warn!(
            self.logger,
            "Failing a transfer past its broadcast deadline as {reason}: its TX can still be broadcast if it was released"
        );
        self._fail_batch_transfer(batch_transfer)
    }

    /// Complete an outgoing batch transfer waiting for its counterparty if its TX is on-chain
    /// (mempool included), which happens when a recipient obtained the TX from the sender proxy
    /// and broadcast it without the sender learning about the ACKs.
    async fn complete_batch_if_tx_on_chain(
        &mut self,
        batch_transfer: &DbBatchTransfer,
    ) -> Result<Option<DbBatchTransfer>, Error> {
        let Some(txid) = &batch_transfer.txid else {
            return Ok(None);
        };
        if self.indexer().get_tx_confirmations(txid).await?.is_none() {
            return Ok(None);
        }
        info!(
            self.logger,
            "TX of a transfer waiting for the counterparty found on-chain"
        );
        Ok(Some(self.broadcast_batch(batch_transfer).await?))
    }

    async fn _wait_confirmations_async(
        &mut self,
        batch_transfer: &DbBatchTransfer,
        db_data: &DbData,
        incoming: bool,
        skip_sync: bool,
    ) -> Result<Option<DbBatchTransfer>, Error> {
        debug!(self.logger, "Waiting confirmations...");
        let txid = batch_transfer
            .txid
            .clone()
            .expect("batch transfer should have a TXID");
        debug!(
            self.logger,
            "Getting details of transaction with ID '{}'...", txid
        );
        let confirmations = self.indexer().get_tx_confirmations(&txid).await?;
        debug!(self.logger, "Confirmations: {:?}", confirmations);

        // an incoming transfer with a broadcast deadline (released via the sender proxy) whose TX
        // is not confirmed is failed once past the deadline plus the confirmation margin, while
        // until the deadline its TX is broadcast again if missing
        if incoming
            && batch_transfer.broadcast_deadline.is_some()
            && confirmations.unwrap_or(0) == 0
        {
            if confirmation_deadline_passed(batch_transfer) {
                info!(
                    self.logger,
                    "TX not confirmed past the broadcast deadline, failing the transfer"
                );
                return Ok(Some(self._fail_batch_transfer(batch_transfer)?));
            }
            if confirmations.is_none()
                && batch_transfer
                    .broadcast_deadline
                    .is_some_and(|deadline| now().unix_timestamp() <= deadline)
            {
                let batch_transfer_data =
                    batch_transfer.get_transfers(&db_data.asset_transfers, &db_data.transfers)?;
                let (_, transfer) = self.database.get_incoming_transfer(&batch_transfer_data)?;
                self.rebroadcast_received_tx(&transfer).await;
            }
        }

        let Some(confirmations) = confirmations else {
            return Ok(None);
        };

        if confirmations < batch_transfer.min_confirmations as u64 {
            if batch_transfer.status == TransferStatus::WaitingBroadcast {
                let mut updated_batch_transfer: DbBatchTransferActMod =
                    batch_transfer.clone().into();
                updated_batch_transfer.status =
                    ActiveValue::Set(TransferStatus::WaitingConfirmations);
                return Ok(Some(
                    self.database
                        .update_batch_transfer(&mut updated_batch_transfer)?,
                ));
            }
            return Ok(None);
        }

        if incoming {
            let batch_transfer_data =
                batch_transfer.get_transfers(&db_data.asset_transfers, &db_data.transfers)?;
            let (asset_transfer, transfer) =
                self.database.get_incoming_transfer(&batch_transfer_data)?;
            let recipient_id = transfer
                .clone()
                .recipient_id
                .expect("transfer should have a recipient ID");
            debug!(self.logger, "Recipient ID: {recipient_id}");

            if let Some(RecipientTypeFull::Witness { vout }) = transfer.recipient_type {
                if !skip_sync {
                    self.fast_sync(true).await?;
                }
                let outpoint = Outpoint {
                    txid: txid.clone(),
                    vout: vout.unwrap(),
                };
                let txo = self.database.get_txo(&outpoint)?.expect("txo must exist");
                let mut txo: DbTxoActMod = txo.into();
                txo.pending_witness = ActiveValue::Set(false);
                self.database.update_txo(txo)?;
            }

            let valid_consignment = self
                ._received_valid_transfer(batch_transfer, &transfer)
                .await?;
            let asset_schema: AssetSchema = valid_consignment.schema_id().try_into()?;
            let wasm_resolver = self
                .prefetch_consignment_witnesses(&valid_consignment, None)
                .await?;
            let mut runtime = self.rgb_runtime()?;
            runtime.accept_transfer(valid_consignment.clone(), &wasm_resolver)?;
            if asset_schema == AssetSchema::Ifa {
                let contract_id = valid_consignment.contract_id();
                let contract_wrapper =
                    runtime.contract_wrapper::<InflatableFungibleAsset>(contract_id)?;
                let known_circulating_supply = contract_wrapper.total_issued_supply().into();
                let asset_id = asset_transfer.asset_id.clone().unwrap();
                let db_asset = self.database.get_asset(asset_id).unwrap().unwrap();
                let db_known_circulating_supply = db_asset
                    .known_circulating_supply
                    .as_ref()
                    .unwrap()
                    .parse::<u64>()
                    .unwrap();
                if db_known_circulating_supply < known_circulating_supply {
                    let mut updated_asset: DbAssetActMod = db_asset.into();
                    updated_asset.known_circulating_supply =
                        ActiveValue::Set(Some(known_circulating_supply.to_string()));
                    self.database.update_asset(&mut updated_asset)?;
                }
            }
        }

        let mut updated_batch_transfer: DbBatchTransferActMod = batch_transfer.clone().into();
        updated_batch_transfer.status = ActiveValue::Set(TransferStatus::Settled);
        let updated = self
            .database
            .update_batch_transfer(&mut updated_batch_transfer)?;

        // a settled receive does not need the proxy data
        if incoming {
            let batch_transfer_data =
                batch_transfer.get_transfers(&db_data.asset_transfers, &db_data.transfers)?;
            if let Ok((_, transfer)) = self.database.get_incoming_transfer(&batch_transfer_data) {
                self.clear_received_data(&transfer);
            }
        }

        Ok(Some(updated))
    }

    async fn _wait_counterparty_async(
        &mut self,
        transfer: &DbBatchTransfer,
        db_data: &mut DbData,
        incoming: bool,
    ) -> Result<Option<DbBatchTransfer>, Error> {
        if incoming {
            self._wait_consignment_async(transfer, db_data).await
        } else {
            self._wait_ack_async(transfer, db_data).await
        }
    }

    pub(crate) async fn _wait_safe_height_async(
        &mut self,
        batch_transfer: &DbBatchTransfer,
        db_data: &DbData,
    ) -> Result<Option<DbBatchTransfer>, Error> {
        debug!(self.logger, "Waiting safe height...");

        let (_, transfer) = self.database.get_incoming_transfer(
            &batch_transfer.get_transfers(&db_data.asset_transfers, &db_data.transfers)?,
        )?;
        let txid = batch_transfer
            .txid
            .clone()
            .expect("batch_transfer in WaitingSafeHeight must have a txid");
        let unsafe_txids = self
            .received_unsafe_txids
            .get(&self.get_receive_dir(&transfer))
            .cloned()
            .ok_or_else(|| Error::Internal {
                details: s!("unsafe TXIDs not found in memory"),
            })?;

        let safe_height = self.safe_height(batch_transfer.min_confirmations).await?;
        for unsafe_txid in &unsafe_txids {
            let Some(tx_height) = self.indexer().get_tx_height(unsafe_txid).await? else {
                return Ok(None);
            };
            if tx_height > safe_height {
                return Ok(None);
            }
        }

        let consignment_bytes = self
            .received_consignments
            .get(&self.get_receive_dir(&transfer))
            .ok_or_else(|| Error::Internal {
                details: s!("consignment not found in memory"),
            })?;
        let consignment = RgbTransfer::load(&consignment_bytes[..]).map_err(InternalError::from)?;
        let donation_tx = consignment
            .bundles
            .iter()
            .find(|b| b.witness_id().to_string() == txid)
            .and_then(|b| Self::donation_signed_tx(&b.tx));
        let mint = self
            .received_mints
            .contains_key(&self.get_receive_dir(&transfer));
        let recipient_seed =
            batch_transfer
                .operation_secret_key
                .clone()
                .ok_or_else(|| Error::Internal {
                    details: s!("missing operation secret key"),
                })?;
        let data;
        let tte_data = self
            .database
            .get_transfer_transport_endpoints_data(transfer.idx)?;
        let mode = if tte_data.is_empty() {
            ReceiveMode::OutOfBand { media: &[] }
        } else {
            let meta = self
                .received_consignment_meta
                .get(&self.get_receive_dir(&transfer))
                .cloned()
                .ok_or_else(|| Error::Internal {
                    details: s!("consignment meta not found in memory"),
                })?;
            data = ProxyReceiveData {
                proxy_url: meta.proxy_url.clone().ok_or_else(|| Error::Internal {
                    details: s!("missing proxy URL"),
                })?,
                transfer_id: transfer
                    .proxy_transfer_id
                    .clone()
                    .or(meta.transfer_id.clone())
                    .ok_or_else(|| Error::Internal {
                        details: s!("missing transfer ID"),
                    })?,
                sender_proxy: meta.sender_transport_endpoint,
                sender_pubkey: meta.sender_pubkey,
                consignment_hash: meta.consignment_hash,
                recipient_encryption: transfer.recipient_encryption,
                batch: meta.batch,
            };
            ReceiveMode::Proxy(&data)
        };
        let mut updated: DbBatchTransferActMod = batch_transfer.clone().into();
        self._ack_received_consignment(
            batch_transfer,
            &transfer,
            &mut updated,
            &mode,
            &recipient_seed,
            donation_tx,
            mint,
        )
        .await
    }

    /// Whether another confirmed TX spends an input of the TX of the mint that the given transfer
    /// receives, so that the TX can never confirm.
    async fn _received_mint_tx_inputs_spent_elsewhere(
        &self,
        batch_transfer: &DbBatchTransfer,
        transfer: &DbTransfer,
    ) -> Result<bool, Error> {
        let txid = batch_transfer
            .txid
            .as_deref()
            .expect("an accepted receive has a TXID");
        let consignment = self
            ._received_valid_transfer(batch_transfer, transfer)
            .await?;
        let Some(witness_bundle) = consignment
            .bundles
            .iter()
            .find(|wb| wb.witness_id().to_string() == txid)
        else {
            return Ok(false);
        };
        for input in &witness_bundle.tx.input {
            if self
                .indexer()
                .output_spent_on_chain(&input.previous_output)
                .await?
            {
                // the mint TX itself spends it if it is confirmed meanwhile
                return Ok(self
                    .indexer()
                    .get_tx_confirmations(txid)
                    .await?
                    .is_none_or(|c| c == 0));
            }
        }
        Ok(false)
    }

    /// A proxy recipient that has ACKed polls the sender proxy until the signed TX is released,
    /// then decrypts and broadcasts it.
    async fn _wait_broadcast_async(
        &mut self,
        batch_transfer: &DbBatchTransfer,
        db_data: &DbData,
    ) -> Result<Option<DbBatchTransfer>, Error> {
        debug!(self.logger, "Waiting broadcast...");

        let batch_transfer_data =
            batch_transfer.get_transfers(&db_data.asset_transfers, &db_data.transfers)?;
        let (_, transfer) = self.database.get_incoming_transfer(&batch_transfer_data)?;

        if self._is_mint(batch_transfer, db_data)? {
            if self
                ._received_mint_tx_inputs_spent_elsewhere(batch_transfer, &transfer)
                .await?
            {
                info!(
                    self.logger,
                    "An input of the mint TX has been spent by another confirmed transaction, \
                     failing the transfer"
                );
                return Ok(Some(self._fail_batch_transfer(batch_transfer)?));
            }
            debug!(self.logger, "Waiting for the minter to broadcast");
            return Ok(None);
        }

        // sender proxy endpoint (where the signed TX is released); without one there is nothing
        // to ask for the TX, the sender broadcasts it and wait_confirmations detects it on-chain
        let mut sender_proxy = None;
        for (tte, ce) in self
            .database
            .get_transfer_transport_endpoints_data(transfer.idx)?
        {
            if tte.kind == TransportEndpointKind::SenderProxy {
                sender_proxy = Some(ce.endpoint);
                break;
            }
        }
        let Some(sender_proxy) = sender_proxy else {
            debug!(
                self.logger,
                "No sender proxy, waiting for the sender to broadcast"
            );
            return Ok(None);
        };

        let consignment_hash =
            transfer
                .consignment_hash
                .clone()
                .ok_or_else(|| Error::Internal {
                    details: s!("missing consignment hash"),
                })?;
        let recipient_seed = batch_transfer
            .operation_secret_key
            .clone()
            .unwrap_or_default();
        let transfer_id = transfer
            .proxy_transfer_id
            .clone()
            .ok_or_else(|| Error::Internal {
                details: s!("missing transfer ID"),
            })?;
        let res = match self
            .sign_and_post_ack(
                &sender_proxy,
                &transfer_id,
                true,
                &consignment_hash,
                &recipient_seed,
            )
            .await
        {
            Ok(r) => r,
            // the operation expired without releasing the TX, which never will be: fail the
            // transfer
            Err(Error::OperationExpired) => {
                return Ok(Some(self._fail_batch_transfer(batch_transfer)?));
            }
            // the sender proxy no longer knows the operation: a TX released before can still be
            // broadcast (and detected on-chain) until the broadcast deadline
            Err(Error::OperationNotFound) => return self.fail_if_past_deadline(batch_transfer),
            // no definite answer: fail the transfer once past the broadcast deadline
            Err(e) => {
                if let Some(updated) = self.fail_if_past_deadline(batch_transfer)? {
                    return Ok(Some(updated));
                }
                return Err(e);
            }
        };

        let mut updated_batch_transfer: DbBatchTransferActMod = batch_transfer.clone().into();
        // a transfer ACKed via a proxy not returning the operation expiration yet has no
        // broadcast deadline, set it as soon as it's known
        let mut deadline_changed = false;
        if batch_transfer.broadcast_deadline.is_none()
            && let Some(deadline) = broadcast_deadline(
                res.expires_at.as_deref(),
                sender_proxy_retention_grace(&sender_proxy).await?,
                batch_transfer.expiration,
            )
        {
            updated_batch_transfer.broadcast_deadline = ActiveValue::Set(Some(deadline));
            deadline_changed = true;
        }

        let released = match (res.signed_tx, res.signed_tx_hash) {
            (Some(signed_tx), Some(signed_tx_hash)) => {
                // Use the saved sender key, not the key from the ACK reply.
                let sender_pubkey = self
                    .received_consignment_meta
                    .get(&self.get_receive_dir(&transfer))
                    .map(|m| m.sender_pubkey.clone())
                    .ok_or_else(|| Error::Internal {
                        details: s!("consignment meta not found in memory"),
                    })?;
                let expected_txid = batch_transfer
                    .txid
                    .clone()
                    .ok_or(InternalError::Unexpected)?;
                self.broadcast_received_tx(
                    &transfer,
                    &expected_txid,
                    &signed_tx,
                    &signed_tx_hash,
                    &sender_pubkey,
                    &recipient_seed,
                    batch_transfer.broadcast_deadline.is_some() || deadline_changed,
                )
                .await?
            }
            _ => false,
        };
        if released {
            updated_batch_transfer.status = ActiveValue::Set(TransferStatus::WaitingConfirmations);
            return Ok(Some(
                self.database
                    .update_batch_transfer(&mut updated_batch_transfer)?,
            ));
        }
        // not released: other recipients are pending, or the proxy is not compliant
        if deadline_changed {
            // the status is unchanged, the deadline is checked on the next refresh
            self.database
                .update_batch_transfer(&mut updated_batch_transfer)?;
            return Ok(None);
        }
        self.fail_if_past_deadline(batch_transfer)
    }

    /// The TX is not on-chain (the confirmations are checked before this on every refresh): past
    /// the broadcast deadline plus the confirmation margin the transfer is failed.
    fn fail_if_past_deadline(
        &mut self,
        batch_transfer: &DbBatchTransfer,
    ) -> Result<Option<DbBatchTransfer>, Error> {
        if confirmation_deadline_passed(batch_transfer) {
            info!(
                self.logger,
                "TX not confirmed past the broadcast deadline, failing the transfer"
            );
            return Ok(Some(self._fail_batch_transfer(batch_transfer)?));
        }
        Ok(None)
    }

    async fn _refresh_transfer_async(
        &mut self,
        transfer: &DbBatchTransfer,
        db_data: &mut DbData,
        filter: &[RefreshFilter],
        skip_sync: bool,
    ) -> Result<Option<DbBatchTransfer>, Error> {
        debug!(self.logger, "Refreshing transfer: {:?}", transfer);
        let incoming = transfer.incoming(&db_data.asset_transfers, &db_data.transfers)?;
        if !filter.is_empty() {
            let requested = RefreshFilter {
                status: RefreshTransferStatus::try_from(transfer.status).expect("pending status"),
                incoming,
            };
            if !filter.contains(&requested) {
                return Ok(None);
            }
        }
        match transfer.status {
            TransferStatus::WaitingCounterparty => {
                self._wait_counterparty_async(transfer, db_data, incoming)
                    .await
            }
            TransferStatus::WaitingSafeHeight => {
                self._wait_safe_height_async(transfer, db_data).await
            }
            // A proxy receive asks the sender proxy when the chain has no TX.
            // An out-of-band receive has no sender proxy and only watches the chain.
            TransferStatus::WaitingBroadcast => {
                let (_, incoming_transfer) = self.database.get_incoming_transfer(
                    &transfer.get_transfers(&db_data.asset_transfers, &db_data.transfers)?,
                )?;
                match self
                    ._wait_confirmations_async(transfer, db_data, incoming, skip_sync)
                    .await?
                {
                    None if !incoming_transfer.uses_out_of_band_exchange() => {
                        self._wait_broadcast_async(transfer, db_data).await
                    }
                    updated => Ok(updated),
                }
            }
            TransferStatus::WaitingConfirmations => {
                self._wait_confirmations_async(transfer, db_data, incoming, skip_sync)
                    .await
            }
            _ => Ok(None),
        }
    }

    /// Import the asset of a transfer consignment, so the wallet can make invoices for it.
    ///
    /// `txid` is the ID of the witness TX of the consignment, which can be not broadcast yet. The
    /// checks are the ones applied to a received consignment. The asset gets zero balance. Its
    /// media file is not downloaded. An asset that is already known gives an error.
    pub async fn save_new_asset(
        &self,
        online: Online,
        consignment: RgbTransfer,
        offchain_txid: String,
    ) -> Result<(), Error> {
        let cp = self.shared_checkpoint("save_new_asset");
        let res = self
            ._save_new_asset(online, consignment, &offchain_txid)
            .await
            .and_then(|()| fault_point("save_new_asset"));
        if res.is_err() {
            self.rollback_shared(cp);
            return res;
        }
        self.flush().await
    }

    async fn _save_new_asset(
        &self,
        online: Online,
        consignment: RgbTransfer,
        txid: &str,
    ) -> Result<(), Error> {
        info!(self.logger, "Saving new asset...");
        self.check_online(online)?;
        let witness_id = RgbTxid::from_str(txid).map_err(|_| Error::InvalidTxid)?;
        let contract_id = consignment.contract_id();
        let asset_id = contract_id.to_string();
        let asset_schema: AssetSchema = consignment.schema_id().try_into()?;

        let validation_config = ValidationConfig {
            chain_net: self.chain_net(),
            build_ops_dag: asset_schema.supports_reject_list(),
            ..Default::default()
        };
        let (valid_consignment, _) = self
            ._validate_consignment(&consignment, witness_id, &validation_config)
            .await?;
        let mut runtime = self.rgb_runtime()?;
        let reject_list_source =
            genesis_reject_list_source_validated(asset_schema, &consignment.genesis)?;
        if let Some(source) = &reject_list_source {
            let (reject_opouts, allow_opouts) = self._get_reject_list_async(source).await?;
            check_terminal_opouts(&valid_consignment, &reject_opouts, &allow_opouts)?;
        }

        // rgb-lib fails on the unique asset ID after it validates
        if self.database.check_asset_exists(asset_id.clone()).is_ok() {
            return Err(Error::Database {
                details: format!("asset {asset_id} already exists"),
            });
        }
        let valid_contract = valid_consignment.clone().into_valid_contract();
        self.save_new_asset_internal(
            &mut runtime,
            asset_schema,
            valid_contract,
            Some(valid_consignment),
        )?;
        drop(runtime);
        self.update_backup_info(false)?;

        info!(self.logger, "Save new asset completed");
        Ok(())
    }

    /// Accept an RGB transfer from a consignment received out-of-band.
    ///
    /// Validate the consignment with its claims and check what it pays to `txid:vout` against
    /// the reject list. Then store the seal with `blinding` and the transfer in the RGB stock
    /// only. A failure leaves the stock as it was. Return the consignment, the received
    /// assignments and the hex digests of the media.
    ///
    /// <div class="warning">This method is meant for special usage and is normally not needed, use
    /// it only if you know what you're doing</div>
    pub async fn accept_transfer_consignment(
        &mut self,
        online: Online,
        consignment: &[u8],
        txid: String,
        vout: u32,
        blinding: u64,
    ) -> Result<(RgbTransfer, Vec<Assignment>, HashSet<String>), Error> {
        info!(self.logger, "Accepting transfer consignment...");
        self.check_online(online)?;
        let witness_id = RgbTxid::from_str(&txid).map_err(|_| Error::InvalidTxid)?;
        let consignment = RgbTransfer::load(consignment).map_err(|_| Error::InvalidConsignment)?;
        let asset_schema: AssetSchema = consignment.schema_id().try_into()?;
        self.check_schema_support(&asset_schema)?;
        let validation_config = ValidationConfig {
            chain_net: self.chain_net(),
            build_ops_dag: asset_schema.supports_reject_list(),
            safe_height: None,
        };
        let (valid_consignment, chain_resolver) = self
            ._validate_consignment(&consignment, witness_id, &validation_config)
            .await
            .map_err(|e| match e {
                Error::ConsignmentValidationFailed { details } => {
                    error!(self.logger, "Consignment is invalid: {details}");
                    Error::InvalidConsignment
                }
                e => e,
            })?;
        let received = consignment
            .bundles
            .iter()
            .find(|b| b.witness_id() == witness_id)
            .map(|b| self.assignments_for_bundle(b, Some(vout), None))
            .unwrap_or_default();
        self._check_reject_list(&valid_consignment, asset_schema, &received)
            .await?;

        let cp = self.shared_checkpoint("accept_transfer_consignment");
        let stored = (|| {
            let resolver = OffchainResolverWasm {
                witness_id: Some(witness_id),
                consignment: &consignment,
                fallback: &chain_resolver,
            };
            let mut runtime = self.rgb_runtime()?;
            runtime.store_secret_seal(GraphSeal::with_blinded_vout(vout, blinding))?;
            let valid_contract = valid_consignment.clone().into_valid_contract();
            let media_digests = self
                .extract_attachments(&runtime, &valid_contract, asset_schema)?
                .iter()
                .map(|a| hex::encode(a.digest))
                .collect::<HashSet<_>>();
            runtime.import_contract(valid_contract, &DumbResolver)?;
            runtime.accept_transfer(valid_consignment.clone(), &resolver)?;
            fault_point("accept_transfer_consignment")?;
            Ok::<_, Error>(media_digests)
        })();
        let media_digests = match stored {
            Ok(m) => m,
            Err(e) => {
                self.rollback_shared(cp);
                return Err(e);
            }
        };
        self.flush()
            .await
            .inspect_err(|_| self.rollback_shared(cp))?;
        info!(self.logger, "Accept transfer completed");
        Ok((consignment, received.into_values().collect(), media_digests))
    }

    /// Update pending RGB transfers (wasm32 async).
    ///
    /// See native [`refresh`](Wallet::refresh) for full documentation.
    pub async fn refresh(
        &mut self,
        online: Online,
        asset_id: Option<String>,
        filter: Vec<RefreshFilter>,
        skip_sync: bool,
    ) -> Result<RefreshResult, Error> {
        self.check_online(online)?;
        if let Some(aid) = asset_id.clone() {
            info!(self.logger, "Refreshing asset {}...", aid);
            self.database.check_asset_exists(aid)?;
        } else {
            info!(self.logger, "Refreshing assets...");
        }
        let cp = self.checkpoint("refresh");
        let res = self._refresh(asset_id, filter, skip_sync).await;
        // an aborted refresh keeps what its writes did
        self.commit(cp, res, |e| *e == Error::Aborted && crate::abort::wrote())
            .await
    }

    /// Receive an RGB transfer whose consignment was exchanged out-of-band, without a proxy.
    ///
    /// This is the out-of-band counterpart of [`refresh`](Wallet::refresh) for receives created
    /// with an empty transport endpoint list. The `consignment` bytes (received through any
    /// external channel) are matched against the pending incoming out-of-band transfers,
    /// validated, and an unknown asset is imported.
    ///
    /// A single consignment transfers a single asset but can pay more than one pending invoice of
    /// this wallet (e.g. a sender batched a send to several of them). Every matched receive is
    /// processed and the result is keyed by batch transfer idx, as in
    /// [`refresh`](Wallet::refresh). All of them are saved, or none.
    ///
    /// Media of an unknown asset come from the wallet, else from the `media` bytes (matched by
    /// content hash). A consignment that defines media that are neither known nor given fails
    /// locally.
    ///
    /// A consignment with unsafe history waits in [`TransferStatus::WaitingSafeHeight`] first.
    ///
    /// On success, a signed witness transaction in the consignment is broadcast and the transfer
    /// moves to [`TransferStatus::WaitingConfirmations`], otherwise it moves to
    /// [`TransferStatus::WaitingBroadcast`], and the ACK goes to the sender out-of-band. An invalid
    /// consignment fails the transfer locally, without any proxy NACK, and so does a mint, as mints
    /// are only received through proxies (see [`get_received_mint`](Wallet::get_received_mint)).
    pub async fn provide_out_of_band_consignment(
        &mut self,
        online: Online,
        consignment: &[u8],
        media: Vec<Vec<u8>>,
    ) -> Result<RefreshResult, Error> {
        info!(self.logger, "Providing out-of-band consignment...");
        self.check_online(online)?;
        let cp = self.checkpoint("provide_out_of_band_consignment");
        let writes = crate::abort::writes();
        let res = self
            ._provide_out_of_band_consignment(consignment, media)
            .await
            .and_then(|r| {
                self.update_backup_info(false)?;
                Ok(r)
            });
        let broadcast = res.is_ok() && crate::abort::writes() != writes;
        let commit = self.commit(cp, res, |_| false);
        // the signal cannot undo the record of a broadcast TX
        let res = if broadcast {
            crate::abort::finish(commit).await
        } else if crate::abort::writes() == writes {
            commit.await
        } else {
            crate::abort::shield(commit).await
        };
        info!(self.logger, "Provide out-of-band consignment completed");
        res
    }

    async fn _provide_out_of_band_consignment(
        &mut self,
        consignment_bytes: &[u8],
        media: Vec<Vec<u8>>,
    ) -> Result<RefreshResult, Error> {
        let consignment =
            RgbTransfer::load(consignment_bytes).map_err(|_| Error::InvalidConsignment)?;
        let db_data = self.database.get_db_data(false)?;
        let asset_id = consignment.contract_id().to_string();
        let spent = Self::known_spent_opouts(&consignment);
        let mut matches = vec![];
        for batch_transfer in &db_data.batch_transfers {
            if batch_transfer.status != TransferStatus::WaitingCounterparty
                || !batch_transfer.incoming(&db_data.asset_transfers, &db_data.transfers)?
            {
                continue;
            }
            let (asset_transfer, transfer) = self.database.get_incoming_transfer(
                &batch_transfer.get_transfers(&db_data.asset_transfers, &db_data.transfers)?,
            )?;
            if asset_transfer
                .asset_id
                .as_ref()
                .is_some_and(|aid| aid != &asset_id)
                || !transfer.uses_out_of_band_exchange()
            {
                continue;
            }
            // Any payment selects the receive. The processor then refuses it unless the
            // consignment pays it at exactly one destination.
            let matcher = transfer.receive_matcher(None)?;
            if self
                .find_payments(&consignment, &matcher, &spent)
                .next()
                .is_some()
            {
                matches.push((batch_transfer.clone(), asset_transfer, transfer));
            }
        }
        if matches.is_empty() {
            return Err(Error::CannotProvideOutOfBandConsignment {
                details: s!("no pending receive transfer matches the provided consignment"),
            });
        }

        let mode = ReceiveMode::OutOfBand { media: &media };
        let mut results: RefreshResult = HashMap::new();
        let writes = crate::abort::writes();
        for (batch_transfer, asset_transfer, transfer) in matches {
            debug!(
                self.logger,
                "Providing out-of-band consignment for recipient ID: {:?}", transfer.recipient_id
            );
            self.received_consignments
                .insert(self.get_receive_dir(&transfer), consignment_bytes.to_vec());
            let recipient_seed =
                batch_transfer
                    .operation_secret_key
                    .clone()
                    .ok_or_else(|| Error::Internal {
                        details: s!("missing operation secret key"),
                    })?;
            let mut updated_batch_transfer: DbBatchTransferActMod = batch_transfer.clone().into();
            let process = self._process_received_consignment_async(
                &batch_transfer,
                &asset_transfer,
                &transfer,
                &mode,
                &recipient_seed,
                &mut updated_batch_transfer,
            );
            // after a broadcast, the other receives run to the end
            let updated = if crate::abort::writes() == writes {
                process.await?
            } else {
                crate::abort::finish(process).await?
            };
            results.insert(
                batch_transfer.idx,
                RefreshedTransfer {
                    updated_status: updated.map(|t| t.status),
                    failure: None,
                },
            );
        }
        Ok(results)
    }

    async fn _refresh(
        &mut self,
        asset_id: Option<String>,
        filter: Vec<RefreshFilter>,
        skip_sync: bool,
    ) -> Result<RefreshResult, Error> {
        // Discovery finds reusable transfers as new incoming WaitingCounterparty transfers.
        if filter.is_empty()
            || filter.contains(&RefreshFilter {
                status: RefreshTransferStatus::WaitingCounterparty,
                incoming: true,
            })
        {
            self.discover_invoice_transfers(asset_id.as_deref()).await?;
        }
        let mut db_data = self.database.get_db_data(false)?;

        if asset_id.is_some() {
            let batch_transfers_ids: Vec<i32> = db_data
                .asset_transfers
                .iter()
                .filter(|t| t.asset_id == asset_id)
                .map(|t| t.batch_transfer_idx)
                .collect();
            db_data
                .batch_transfers
                .retain(|t| batch_transfers_ids.contains(&t.idx));
        };
        db_data.batch_transfers.retain(|t| t.waiting());

        let mut refresh_result = HashMap::new();
        for transfer in db_data.batch_transfers.clone().into_iter() {
            let mut failure = None;
            let mut updated_status = None;
            let savepoint = self._transfer_savepoint();
            let writes = crate::abort::writes();
            let res = self
                ._refresh_transfer_async(&transfer, &mut db_data, &filter, skip_sync)
                .await;
            // an aborted transfer that wrote nothing is restored
            let res = if crate::abort::fired() && crate::abort::writes() == writes {
                Err(Error::Aborted)
            } else {
                res
            };
            match res {
                Ok(Some(updated_transfer)) => updated_status = Some(updated_transfer.status),
                Err(e) => {
                    self._rollback_transfer(savepoint);
                    failure = Some(e);
                }
                _ => {}
            }
            refresh_result.insert(
                transfer.idx,
                RefreshedTransfer {
                    updated_status,
                    failure,
                },
            );
            if crate::abort::fired() {
                break;
            }
        }

        if refresh_result.transfers_changed() {
            self.update_backup_info(false)?;
        }
        info!(self.logger, "Refresh completed");
        Ok(refresh_result)
    }

    /// Revoke the stored signed TXs for an outgoing operation on the sender proxy (`ack.clean`).
    /// An operation with nothing registered on a sender proxy has nothing to revoke and is
    /// reported as [`CleanAckOutcome::Revoked`].
    async fn clean_sender_ack(
        &self,
        batch_transfer: &DbBatchTransfer,
        db_data: &DbData,
    ) -> Result<CleanAckOutcome, Error> {
        let Some(seed) = &batch_transfer.operation_secret_key else {
            return Ok(CleanAckOutcome::Revoked);
        };
        let bt_data = batch_transfer.get_transfers(&db_data.asset_transfers, &db_data.transfers)?;
        let mut transfer_ids: Vec<String> = vec![];
        let mut sender_proxy = None;
        for atd in &bt_data.asset_transfers_data {
            for t in &atd.transfers {
                let transfer_sender_proxy = self
                    .database
                    .get_transfer_transport_endpoints_data(t.idx)?
                    .into_iter()
                    .find(|(tte, _)| tte.kind == TransportEndpointKind::SenderProxy)
                    .map(|(_, ce)| ce.endpoint);
                let Some(transfer_sender_proxy) = transfer_sender_proxy else {
                    continue;
                };
                if let Some(tid) = &t.proxy_transfer_id {
                    transfer_ids.push(tid.clone());
                }
                if sender_proxy.is_none() {
                    sender_proxy = Some(transfer_sender_proxy);
                }
            }
        }
        let Some(sender_proxy) = sender_proxy else {
            // no sender proxy: nothing to clean
            return Ok(CleanAckOutcome::Revoked);
        };
        let seed: [u8; 32] = seed.clone().try_into().map_err(|_| Error::Internal {
            details: s!("invalid operation secret key"),
        })?;
        let sk = ed25519_from_seed(&seed);
        clean_ack_signed(&ProxyClient::new(&sender_proxy)?, &transfer_ids, &sk).await
    }

    /// Whether `send_end` cancelled this send: it revoked the signed TX after a post error.
    fn is_send_cancelled(&self, batch_transfer: &DbBatchTransfer, incoming: bool) -> bool {
        !incoming
            && batch_transfer.txid.as_ref().is_some_and(|txid| {
                self.transfer_artifacts
                    .get(txid)
                    .is_some_and(|a| a.send_cancelled)
            })
    }

    async fn _try_fail_batch_transfer_async(
        &mut self,
        batch_transfer: &DbBatchTransfer,
        db_data: &mut DbData,
        revoke_released: bool,
    ) -> Result<TryFailBatchTransferOutcome, Error> {
        let incoming = batch_transfer.incoming(&db_data.asset_transfers, &db_data.transfers)?;
        // an outgoing transfer is expired once its expiration has passed on the sender proxy's
        // clock too, as the proxy may release its TX until then
        let expired = if incoming {
            incoming_expired(batch_transfer, now().unix_timestamp())
        } else {
            expired_beyond_skew_margin(batch_transfer)
        };
        let savepoint = self._transfer_savepoint();
        let refreshed = self
            ._refresh_transfer_async(batch_transfer, db_data, &[], true)
            .await;
        let updated_batch_transfer = match refreshed {
            // our own broadcast of an outgoing TX was refused for its fee. An incoming TX may
            // still be broadcast by others (released by the sender proxy, or carried by a
            // donation's consignment): it's handled below, failing the transfer only once expired
            Err(Error::MinFeeNotMet { txid: _ }) | Err(Error::MaxFeeExceeded { txid: _ })
                if !incoming =>
            {
                Ok(None)
            }
            // the sender proxy lost the operation or serves an invalid ACK signature: the
            // refresh fails the transfer itself once its broadcast deadline has passed, until
            // then the signed TX may still be broadcast by a recipient, so the fail is denied
            Err(Error::OperationNotFound) | Err(Error::InvalidContentSignature) if !incoming => {
                info!(
                    self.logger,
                    "Sender proxy cannot be relied upon, fail denied until the broadcast deadline"
                );
                self._rollback_transfer(savepoint);
                return Ok(TryFailBatchTransferOutcome::Denied);
            }
            // a transfer that keeps failing to refresh would otherwise never be failed; once
            // expired its TX should no longer be broadcast by the sender, so it is safe to fail
            // it, while before that the error could be transient
            Err(e) if expired => {
                warn!(
                    self.logger,
                    "Failing expired transfer that failed to refresh: {e}"
                );
                // an outgoing transfer keeps the ACKs the refresh stored
                if incoming {
                    self._rollback_transfer(savepoint);
                }
                Ok(None)
            }
            // a failed receive lookup is no transfer, as in rgb-lib
            Err(e) if incoming && proxy_lookup_failed(&e) => {
                self._rollback_transfer(savepoint);
                Ok(None)
            }
            Err(e) => {
                self._rollback_transfer(savepoint);
                Err(e)
            }
            Ok(v) => Ok(v),
        }?;
        crate::abort::check()?;
        // if the status changed after the refresh, the transfer progressed
        if let Some(updated) = updated_batch_transfer {
            // the refresh may have failed the batch itself: that is exactly the outcome a
            // deliberate fail wanted
            if updated.status == TransferStatus::Failed {
                return Ok(TryFailBatchTransferOutcome::Failed);
            }
            return Ok(TryFailBatchTransferOutcome::Refreshed);
        }
        // the refresh above may have been the first to check a received mint: deny the fail, as
        // a mint expires only by its lock, which may already be made
        if incoming && self._is_mint(batch_transfer, db_data)? {
            return Ok(TryFailBatchTransferOutcome::Denied);
        }
        // the status didn't change: before failing an outgoing transfer make sure its TX is not
        // on-chain already (a recipient holding the TX may have broadcast it), in which case the
        // transfer progresses instead
        if !incoming
            && batch_transfer.status == TransferStatus::WaitingCounterparty
            && self
                .complete_batch_if_tx_on_chain(batch_transfer)
                .await?
                .is_some()
        {
            return Ok(TryFailBatchTransferOutcome::Refreshed);
        }
        // an outgoing transfer every recipient ACKed has had its TX released: if it's still
        // waiting for the counterparty it can only be failed once one of the TX inputs has been
        // spent by another confirmed transaction, which the refresh above detects. A cancelled
        // send is the exception: its TX was revoked before any recipient could get it
        let send_cancelled = self.is_send_cancelled(batch_transfer, incoming);
        if !incoming
            && batch_transfer.status == TransferStatus::WaitingCounterparty
            && !send_cancelled
        {
            // read from the DB, as the refresh above may have just stored the ACKs
            let batch_transfer_data = batch_transfer.get_transfers(
                &self.database.iter_asset_transfers()?,
                &self.database.iter_transfers()?,
            )?;
            let transfers: Vec<DbTransfer> = batch_transfer_data
                .asset_transfers_data
                .into_iter()
                .flat_map(|atd| atd.transfers)
                .collect();
            if !transfers.is_empty() && transfers.iter().all(|t| t.ack == Some(true)) {
                info!(
                    self.logger,
                    "Every recipient ACKed the transfer, fail denied"
                );
                return Ok(TryFailBatchTransferOutcome::Denied);
            }
        }
        // for a deliberate fail of an outgoing operation, revoke the released signed TXs on the
        // sender proxy first
        if revoke_released && !incoming {
            match self.clean_sender_ack(batch_transfer, db_data).await? {
                // the TX was already released to a recipient, who may still broadcast it: deny.
                // After every ACK, the proxy cannot tell a revoked TX from a released one. A
                // cancelled send revoked its TX before any recipient could get it
                CleanAckOutcome::Released if !send_cancelled => {
                    return Ok(TryFailBatchTransferOutcome::Denied);
                }
                CleanAckOutcome::Revoked | CleanAckOutcome::Released => {}
                // the proxy no longer knows the operation, so whether the TX was released cannot
                // be known. Only an operation that completed send_end had a signed TX registered:
                // it is failed only once its broadcast deadline has passed on the proxy's clock
                // too, since until then the proxy may recover the operation and hand out the TX,
                // while recipients that obtained the TX have time to broadcast it, which the chain
                // check above detects
                CleanAckOutcome::Unknown
                    if batch_transfer.status == TransferStatus::WaitingCounterparty =>
                {
                    if !broadcast_deadline_passed_beyond_skew_margin(batch_transfer) {
                        info!(
                            self.logger,
                            "Operation unknown to the sender proxy, fail denied until its broadcast deadline"
                        );
                        return Ok(TryFailBatchTransferOutcome::Denied);
                    }
                    warn!(
                        self.logger,
                        "Failing an operation unknown to the sender proxy past its broadcast deadline: its TX can still be broadcast if it was released before the proxy lost the operation"
                    );
                }
                // an operation that didn't complete send_end (still Initiated) never had a signed
                // TX registered, so nothing can have been released
                CleanAckOutcome::Unknown => {}
            }
        }
        // a blind receive keeps its blinded UTXO reserved while a transfer to the invoice can
        // still be downloaded
        if incoming
            && batch_transfer.status == TransferStatus::WaitingCounterparty
            && !self
                .blind_receive_may_be_failed(batch_transfer, db_data)
                .await?
        {
            info!(
                self.logger,
                "A transfer to the blind invoice may still be downloaded, fail denied"
            );
            return Ok(TryFailBatchTransferOutcome::Denied);
        }
        self._fail_batch_transfer(batch_transfer)?;
        Ok(TryFailBatchTransferOutcome::Failed)
    }

    /// Fail pending RGB transfers (wasm32 async).
    ///
    /// It never fails a begun vanilla operation: use
    /// [`abort_pending_vanilla_tx`](Wallet::abort_pending_vanilla_tx).
    ///
    /// See native [`fail_transfers`](Wallet::fail_transfers) for full documentation.
    ///
    /// A transfer in status [`TransferStatus::WaitingBroadcast`] can be failed only once expired:
    /// past its broadcast deadline plus the confirmation margin (sender-proxy ACK), else past its
    /// invoice expiration.
    ///
    /// If refreshing the transfer fails, the error is returned and the transfer is not failed
    /// until it has expired, as the error could be transient. This includes a receive whose TX the
    /// wallet's node refuses for its fee ([`Error::MinFeeNotMet`], [`Error::MaxFeeExceeded`]), as
    /// the TX may still be broadcast elsewhere. The same fee errors don't prevent failing an
    /// outgoing transfer.
    pub async fn fail_transfers(
        &mut self,
        online: Online,
        batch_transfer_idx: Option<i32>,
        no_asset_only: bool,
        skip_sync: bool,
    ) -> Result<bool, Error> {
        info!(
            self.logger,
            "Failing batch transfer with idx {:?}...", batch_transfer_idx
        );
        self.check_online(online)?;
        let cp = self.checkpoint("fail_transfers");
        let res = self
            ._fail_transfers(batch_transfer_idx, no_asset_only, skip_sync)
            .await;
        // rgb-lib saves what it changed before this error. An abort after a proxy write also keeps
        // the changes, as refresh does.
        self.commit(cp, res, |e| {
            matches!(e, Error::CannotFailBatchTransfer)
                || (*e == Error::Aborted && crate::abort::wrote())
        })
        .await
    }

    async fn _fail_transfers(
        &mut self,
        batch_transfer_idx: Option<i32>,
        no_asset_only: bool,
        skip_sync: bool,
    ) -> Result<bool, Error> {
        if !skip_sync {
            self.fast_sync(true).await?;
        }

        let mut db_data = self.database.get_db_data(false)?;
        let mut transfers_changed = false;
        let now = now().unix_timestamp();

        if let Some(batch_transfer_idx) = batch_transfer_idx {
            let batch_transfer = &self
                .database
                .get_batch_transfer_or_fail(batch_transfer_idx, &db_data.batch_transfers)?;

            if !batch_transfer.is_fallible() {
                return Err(Error::CannotFailBatchTransfer);
            }

            // a mint expires by its lock, not by a timestamp: a sent one can be failed once its
            // lock has expired, the refresh fails a received one
            if self._is_mint(batch_transfer, &db_data)? {
                if !batch_transfer.incoming(&db_data.asset_transfers, &db_data.transfers)?
                    && !no_asset_only
                    && self._fail_expired_mint(batch_transfer).await?
                {
                    self.update_backup_info(false)?;
                    info!(self.logger, "Fail transfers completed");
                    return Ok(true);
                }
                return Err(Error::CannotFailBatchTransfer);
            }

            // a transfer waiting for the counterparty's broadcast can only be failed once it has
            // expired, since the TX may still be broadcast before then
            if batch_transfer.status == TransferStatus::WaitingBroadcast
                && !incoming_expired(batch_transfer, now)
            {
                return Err(Error::CannotFailBatchTransfer);
            }

            if no_asset_only {
                let asset_transfers =
                    batch_transfer.get_asset_transfers(&db_data.asset_transfers)?;
                let connected_assets = asset_transfers.iter().any(|t| t.asset_id.is_some());
                if connected_assets {
                    return Err(Error::CannotFailBatchTransfer);
                }
            }

            transfers_changed = true;
            // a deliberate fail (explicit batch idx) revokes any released signed TXs first
            if !matches!(
                self._try_fail_batch_transfer_async(batch_transfer, &mut db_data, true)
                    .await?,
                TryFailBatchTransferOutcome::Failed
            ) {
                // rgb-lib marks a backup as required also when it cannot fail this transfer
                self.update_backup_info(false)?;
                return Err(Error::CannotFailBatchTransfer);
            }
        } else {
            // fail all expired transfers in a fallible status; an outgoing one is expired once
            // its expiration has passed on the sender proxy's clock too, as the proxy may release
            // its TX until then
            // a mint never expires by a timestamp: the refresh fails a received one, and a sent
            // one is failed below once its lock has expired
            let mut expired_batch_transfers: Vec<DbBatchTransfer> = vec![];
            let mut sent_mints = vec![];
            for t in db_data.batch_transfers.clone() {
                if !t.is_fallible() {
                    continue;
                }
                let incoming = t.incoming(&db_data.asset_transfers, &db_data.transfers)?;
                if self._is_mint(&t, &db_data)? {
                    if !incoming {
                        sent_mints.push(t);
                    }
                    continue;
                }
                let expired = if incoming {
                    incoming_expired(&t, now)
                } else {
                    expired_beyond_skew_margin(&t)
                };
                if expired {
                    expired_batch_transfers.push(t);
                }
            }
            for batch_transfer in expired_batch_transfers.iter_mut() {
                if no_asset_only {
                    let connected_assets = batch_transfer
                        .get_asset_transfers(&db_data.asset_transfers)?
                        .iter()
                        .any(|t| t.asset_id.is_some());
                    if connected_assets {
                        continue;
                    }
                }
                // expired transfers: the proxy operation has lapsed, no need to revoke released TXs
                if !matches!(
                    self._try_fail_batch_transfer_async(batch_transfer, &mut db_data, false)
                        .await?,
                    TryFailBatchTransferOutcome::Denied
                ) {
                    transfers_changed = true;
                }
            }
            // a mint is always of an asset. A mint whose lock cannot be checked now is left for a
            // later call
            if !no_asset_only {
                for batch_transfer in &sent_mints {
                    match self._fail_expired_mint(batch_transfer).await {
                        Ok(failed) => transfers_changed |= failed,
                        Err(e) => warn!(
                            self.logger,
                            "Cannot check the lock of mint {}: {e}", batch_transfer.idx
                        ),
                    }
                }
            }
        }

        if transfers_changed {
            self.update_backup_info(false)?;
        }
        info!(self.logger, "Fail transfers completed");
        Ok(transfers_changed)
    }

    /// Check a recipient and turn it into a local one. The caller checks if the transport
    /// endpoints are usable, as that contacts them (see check_recipients_transport_endpoints).
    #[allow(clippy::too_many_arguments)]
    fn _parse_recipient(
        &self,
        recipient: &Recipient,
        schema: AssetSchema,
        chainnet: ChainNet,
        operation_sk: &SigningKey,
        now_ts: i64,
        witness_recipients: &mut Vec<(ScriptBuf, u64)>,
        recipient_vout: &mut u32,
        mint: bool,
    ) -> Result<LocalRecipient, Error> {
        if !schema.supports_assignment(&recipient.assignment) {
            return Err(Error::InvalidAssignment);
        }
        if recipient.assignment.amount() == Some(0) {
            return Err(Error::InvalidAmountZero);
        }
        let xchainnet_beneficiary = XChainNet::<Beneficiary>::from_str(&recipient.recipient_id)
            .map_err(|_| Error::InvalidRecipientID)?;

        if xchainnet_beneficiary.chain_network() != chainnet {
            return Err(Error::InvalidRecipientNetwork);
        }

        // An out-of-band recipient needs no endpoint, key or invoice expiration.
        let (transport_endpoints, public_key, recipient_vk, invoice_expiration) =
            if recipient.transport_endpoints.is_empty() {
                (vec![], vec![], None, None)
            } else {
                self.check_transport_endpoints(&recipient.transport_endpoints)?;
                let mut transport_endpoints: Vec<LocalTransportEndpoint> = vec![];
                for endpoint_str in &recipient.transport_endpoints {
                    let transport_endpoint = TransportEndpoint::new(endpoint_str.clone())?;
                    transport_endpoints.push(LocalTransportEndpoint {
                        transport_type: transport_endpoint.transport_type,
                        endpoint: transport_endpoint.endpoint,
                        used: false,
                        usable: false,
                    });
                }

                let public_key_hex =
                    recipient
                        .public_key
                        .as_deref()
                        .ok_or_else(|| Error::InvalidPubkey {
                            details: s!("missing recipient public key"),
                        })?;
                let public_key = hex::decode(public_key_hex).map_err(|_| Error::InvalidPubkey {
                    details: s!("recipient public key is not valid hex"),
                })?;
                let recipient_vk = verifying_key_from_bytes(&public_key)?;

                // a mint expires by the external chain block its lock has to be included before, never
                // by a timestamp, so its recipient must have no expiration
                let invoice_expiration = if mint {
                    if recipient.expiration_timestamp.is_some() {
                        return Err(Error::InvalidRecipientData {
                            details: s!("a mint recipient cannot have an expiration"),
                        });
                    }
                    None
                } else {
                    // a transfer cannot be created after the invoice expiration
                    let invoice_expiration = recipient.expiration_timestamp.ok_or_else(|| {
                        Error::InvalidRecipientData {
                            details: s!("missing invoice expiration"),
                        }
                    })? as i64;
                    if invoice_expiration <= now_ts {
                        return Err(Error::InvoiceExpired);
                    }
                    // the counterparty sets the invoice expiration, so it has the same bound
                    if invoice_expiration > now_ts + i64::from(MAX_EXPIRATION_SECS) {
                        return Err(Error::InvalidExpiration);
                    }
                    Some(invoice_expiration)
                };

                (
                    transport_endpoints,
                    public_key,
                    Some(recipient_vk),
                    invoice_expiration,
                )
            };

        let local_recipient_data = match xchainnet_beneficiary.into_inner() {
            Beneficiary::BlindedSeal(secret_seal) => {
                if recipient.witness_data.is_some() {
                    return Err(Error::InvalidRecipientData {
                        details: s!("cannot provide witness data for a blinded recipient"),
                    });
                }
                LocalRecipientData::Blind(secret_seal)
            }
            Beneficiary::WitnessVout(pay_2_vout, _) => {
                if let Some(ref witness_data) = recipient.witness_data {
                    let script_buf = pay_2_vout.to_script();
                    witness_recipients.push((script_buf.clone(), witness_data.amount_sat));
                    // The blinding of a proxy recipient seal is derived from the keys of both
                    // parties, so the sender cannot choose it.
                    let blinding = match &recipient_vk {
                        None => witness_data.blinding,
                        Some(recipient_vk) => {
                            if witness_data.blinding.is_some() {
                                return Err(Error::InvalidRecipientData {
                                    details: s!(
                                        "cannot provide a blinding for a witness recipient with transport endpoints"
                                    ),
                                });
                            }
                            Some(derive_shared(operation_sk, recipient_vk)?.seal_blinding)
                        }
                    };
                    let local_witness_data = LocalWitnessData {
                        amount_sat: witness_data.amount_sat,
                        blinding,
                        vout: *recipient_vout,
                    };
                    *recipient_vout += 1;
                    LocalRecipientData::Witness(local_witness_data)
                } else {
                    return Err(Error::InvalidRecipientData {
                        details: s!("missing witness data for a witness recipient"),
                    });
                }
            }
        };

        Ok(LocalRecipient {
            recipient_id: recipient.recipient_id.clone(),
            local_recipient_data,
            assignment: recipient.assignment.clone(),
            transport_endpoints,
            public_key,
            encryption: recipient.encryption,
            invoice_expiration,
        })
    }

    /// Mark which transport endpoints of the recipients are usable. Contact each distinct
    /// endpoint once. Refuse a recipient with no usable endpoint.
    async fn check_recipients_transport_endpoints<'a>(
        recipients: impl IntoIterator<Item = &'a mut LocalRecipient>,
    ) -> Result<(), Error> {
        let mut usable_endpoints: HashMap<String, bool> = HashMap::new();
        for local_recipient in recipients {
            if local_recipient.transport_endpoints.is_empty() {
                continue;
            }
            for transport_endpoint in &mut local_recipient.transport_endpoints {
                let usable = match usable_endpoints.get(&transport_endpoint.endpoint) {
                    Some(usable) => *usable,
                    None => {
                        let usable = crate::utils::check_proxy(&transport_endpoint.endpoint)
                            .await
                            .is_ok();
                        usable_endpoints.insert(transport_endpoint.endpoint.clone(), usable);
                        usable
                    }
                };
                transport_endpoint.usable = usable;
            }
            if !local_recipient.transport_endpoints.iter().any(|t| t.usable) {
                return Err(Error::InvalidTransportEndpoints {
                    details: s!("no valid transport endpoints"),
                });
            }
        }
        Ok(())
    }

    /// Send RGB assets.
    ///
    /// This calls [`send_begin`](Wallet::send_begin), signs the resulting PSBT and finally calls
    /// [`send_end`](Wallet::send_end).
    ///
    /// A wallet with private keys is required.
    #[allow(clippy::too_many_arguments)]
    pub async fn send(
        &mut self,
        online: Online,
        recipient_map: HashMap<String, Vec<Recipient>>,
        donation: bool,
        fee_rate: u64,
        min_confirmations: u8,
        expiration_timestamp: u64,
        sender_transport_endpoint: Option<String>,
    ) -> Result<OperationResult, Error> {
        let cp = self.checkpoint("send");
        let res = self
            ._send(
                online,
                recipient_map,
                donation,
                fee_rate,
                min_confirmations,
                expiration_timestamp,
                sender_transport_endpoint,
            )
            .await;
        crate::abort::shield(self.commit(cp, res, |_| false)).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn _send(
        &mut self,
        online: Online,
        recipient_map: HashMap<String, Vec<Recipient>>,
        donation: bool,
        fee_rate: u64,
        min_confirmations: u8,
        expiration_timestamp: u64,
        sender_transport_endpoint: Option<String>,
    ) -> Result<OperationResult, Error> {
        info!(self.logger, "Sending to: {:?}...", recipient_map);
        self._check_xprv()?;
        self.check_online(online)?;
        let begin = self
            ._send_begin(
                online,
                recipient_map,
                donation,
                fee_rate,
                min_confirmations,
                expiration_timestamp,
                sender_transport_endpoint,
                None,
                true,
            )
            .await?;
        let signed_psbt = self.sign_psbt(begin.psbt, None)?;
        let mut data_txid = None;
        let res = crate::abort::end(self._send_end(online, signed_psbt, &mut data_txid)).await?;
        if donation && let Some(txid) = &data_txid {
            self.keep_only_consignments(txid);
        }
        info!(self.logger, "Send completed");
        Ok(res)
    }

    /// Prepare the PSBT to send RGB assets (wasm32 async).
    ///
    /// See native [`send_begin`](Wallet::send_begin) for full documentation.
    ///
    /// The wallet spends one mint right for any number of [`Assignment::MintRight`] recipients.
    ///
    /// Each mint right the spent UTXOs move goes to a UTXO that holds none. If no UTXO is free, the
    /// call returns [`Error::InsufficientAllocationSlots`].
    ///
    /// If `donation` is true, [`send_end`](Wallet::send_end) broadcasts the transaction as soon as
    /// it is ready, without an ACK from the recipients. If `donation` is false, all recipients must
    /// ACK the transfer before the broadcast.
    ///
    /// <div class="warning">Warning: donation transfers are less safe than standard transfers
    /// because the Bitcoin transaction is broadcast without confirmation that the recipients have
    /// successfully received and validated the consignment. This may result in irreversible asset
    /// loss. Standard transfers (<tt>donation</tt> set to false) are recommended for
    /// general-purpose payments.</div>
    ///
    /// An expiration UTC timestamp must be specified, which will set the expiration of the
    /// transfer. This should be set to the same value specified by the recipient's invoice. After it
    /// passes, the recipient can fail the transfer and the sender does not broadcast it, even when
    /// a late ACK arrives. In case of a batch transfer, set it to the minimum (earliest) expiration
    /// across the recipients' invoices. The expiration must be at least 5 minutes (the proxy
    /// clock-skew margin) and at most about 10 years in the future, else
    /// [`Error::InvalidExpiration`] is returned. A recipient whose invoice expiration is more than
    /// [`MAX_EXPIRATION_SECS`] in the future gets the same error.
    ///
    /// A recipient with an empty `transport_endpoints` list is out-of-band: the wallet does not
    /// contact a proxy for it. The sender hands over the consignment (see
    /// [`get_send_consignment`](Wallet::get_send_consignment)) and records its ACK with
    /// [`provide_out_of_band_ack`](Wallet::provide_out_of_band_ack). The
    /// `sender_transport_endpoint` is the sender's own proxy, where the proxy recipients post their
    /// ACK. Only a recipient with transport endpoints needs it. Temporarily, a send that is not a
    /// donation cannot mix proxy and out-of-band recipients.
    ///
    /// If `dry_run` is true, the wallet does not save the transfer in
    /// [`TransferStatus::Initiated`]. The returned `batch_transfer_idx` is then None.
    /// [`send_end`](Wallet::send_end) can still complete the operation and save the transfer. The
    /// wallet keeps the data that [`create_consignments`](Wallet::create_consignments) and
    /// [`get_send_consignment`](Wallet::get_send_consignment) read.
    pub async fn send_begin(
        &mut self,
        online: Online,
        recipient_map: HashMap<String, Vec<Recipient>>,
        donation: bool,
        fee_rate: u64,
        min_confirmations: u8,
        expiration_timestamp: u64,
        sender_transport_endpoint: Option<String>,
        lock_time: Option<u32>,
        dry_run: bool,
    ) -> Result<SendBeginResult, Error> {
        let cp = self.checkpoint("send_begin");
        let res = self
            ._send_begin(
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
            .await;
        self.commit(cp, res, |_| false).await
    }

    async fn _send_begin(
        &mut self,
        online: Online,
        recipient_map: HashMap<String, Vec<Recipient>>,
        donation: bool,
        fee_rate: u64,
        min_confirmations: u8,
        expiration_timestamp: u64,
        sender_transport_endpoint: Option<String>,
        lock_time: Option<u32>,
        dry_run: bool,
    ) -> Result<SendBeginResult, Error> {
        info!(self.logger, "Sending (begin) to: {:?}...", recipient_map);
        self.check_online(online)?;

        if recipient_map.is_empty() || recipient_map.values().any(|v| v.is_empty()) {
            return Err(Error::InvalidRecipientMap);
        }
        // The sender proxy releases the signed TX when all its registered recipients ACK.
        // It does not know the out-of-band recipients, so a mixed batch can broadcast before
        // they ACK. A donation waits for no ACK.
        // TEMPORARY: mixed batches are refused to allow releasing soon, until the release of the
        // TX can be made to wait for the out-of-band ACKs as well
        let uses_out_of_band = |r: &Recipient| r.transport_endpoints.is_empty();
        if !donation
            && recipient_map.values().flatten().any(uses_out_of_band)
            && !recipient_map.values().flatten().all(uses_out_of_band)
        {
            return Err(Error::InvalidTransportEndpoints {
                details: s!(
                    "proxy and out-of-band recipients cannot be mixed in the same transfer"
                ),
            });
        }
        // a sooner expiration can already be past on the sender proxy's clock
        let now_ts = now().unix_timestamp();
        if (expiration_timestamp as i64) < now_ts + i64::from(PROXY_CLOCK_SKEW_MARGIN_SECS)
            || expiration_timestamp as i64 > now_ts + i64::from(MAX_EXPIRATION_SECS)
        {
            return Err(Error::InvalidExpiration);
        }
        if let Some(endpoint) = &sender_transport_endpoint {
            self.convert_transport_endpoint_url(endpoint)?;
        }
        let operation_sk = crate::encryption::gen_ed25519();
        let operation_secret_key = operation_sk.to_bytes().to_vec();
        let now_ts = now().unix_timestamp();
        // earliest invoice expiration among the recipients, bounding the operation one
        let mut min_invoice_expiration: Option<i64> = None;

        let (fee_rate_checked, unspents, input_unspents, mut runtime) =
            self._get_transfer_begin_data(fee_rate)?;

        let chainnet: ChainNet = self.bitcoin_network().into();
        let mut witness_recipients: Vec<(ScriptBuf, u64)> = vec![];
        let mut recipient_vout = 1;
        let main_transition = TypeOfTransition::Transfer;
        let mut assets_data: BTreeMap<String, (AssetInfo, AssignmentsCollection)> = BTreeMap::new();
        let mut local_recipients: BTreeMap<String, Vec<LocalRecipient>> = BTreeMap::new();
        for (asset_id, recipients) in &recipient_map {
            let asset = self.database.check_asset_exists(asset_id.clone())?;
            let schema = asset.schema;
            self.check_schema_support(&schema)?;

            let mut original_assignments_needed = AssignmentsCollection::default();
            // Fungible and inflation amounts share the IFA max supply, so their total must fit in u64.
            let mut total_recipient_amount = 0u64;
            for recipient in recipients.clone() {
                // the recipients post their ACK to (and get the signed TX from) the sender proxy
                if !recipient.transport_endpoints.is_empty() && sender_transport_endpoint.is_none()
                {
                    return Err(Error::InvalidTransportEndpoint {
                        details: s!("missing sender transport endpoint"),
                    });
                }
                let local_recipient = self._parse_recipient(
                    &recipient,
                    schema,
                    chainnet,
                    &operation_sk,
                    now_ts,
                    &mut witness_recipients,
                    &mut recipient_vout,
                    false,
                )?;
                if let Some(invoice_expiration) = local_recipient.invoice_expiration {
                    min_invoice_expiration = Some(
                        min_invoice_expiration
                            .map_or(invoice_expiration, |m| std::cmp::min(m, invoice_expiration)),
                    );
                }
                local_recipients
                    .entry(asset_id.clone())
                    .or_default()
                    .push(local_recipient);

                if recipient.assignment == Assignment::LinkRight && original_assignments_needed.link
                {
                    return Err(Error::InvalidRecipientData {
                        details: s!("the link right can only be sent to a single recipient"),
                    });
                }
                if let Some(amount) = recipient.assignment.amount() {
                    total_recipient_amount = total_recipient_amount
                        .checked_add(amount)
                        .ok_or_else(|| Error::InvalidRecipientData {
                            details: s!("total recipient amount exceeds u64::MAX"),
                        })?;
                }
                recipient
                    .assignment
                    .add_to_assignments(&mut original_assignments_needed);
            }
            // One mint right can be duplicated to any number of recipients.
            original_assignments_needed.mint = std::cmp::min(original_assignments_needed.mint, 1);
            let contract_id = ContractId::from_str(asset_id).expect("invalid contract ID");
            assets_data.insert(
                asset_id.clone(),
                (
                    AssetInfo {
                        contract_id,
                        schema: asset.schema,
                    },
                    original_assignments_needed,
                ),
            );
        }

        // the operation must expire sufficiently before every invoice, so its TX can only be
        // released while the recipients are still waiting for it
        if !donation
            && let Some(min_invoice_expiration) = min_invoice_expiration
            && expiration_timestamp as i64
                > min_invoice_expiration - i64::from(INVOICE_EXPIRATION_MARGIN_SECS)
        {
            return Err(Error::InvalidExpiration);
        }

        // contact the endpoints only after the offline checks pass
        Self::check_recipients_transport_endpoints(local_recipients.values_mut().flatten()).await?;

        // Check for duplicate recipient IDs
        let receive_ids: Vec<String> = recipient_map
            .values()
            .flatten()
            .map(|r| r.recipient_id.clone())
            .collect();
        let mut receive_ids_dedup = receive_ids.clone();
        receive_ids_dedup.sort();
        receive_ids_dedup.dedup();
        if receive_ids.len() != receive_ids_dedup.len() {
            return Err(Error::RecipientIDDuplicated);
        }

        let mut rejected = HashSet::new();
        let mut reject_lists = RejectLists::new();
        let mut transfer_info_map: BTreeMap<String, InfoAssetTransfer> = BTreeMap::new();
        let mut invoices_checked = false;

        let begin_data = loop {
            // the inputs of all assets are spent together: select them per asset in asset ID order
            let mut selected = SelectedInputs::default();
            for asset_id in assets_data.keys() {
                let (asset_info, original_assignments_needed) =
                    assets_data.get(asset_id).unwrap().clone();
                let assignments_needed =
                    if let Some(existing_info) = transfer_info_map.get(asset_id) {
                        existing_info.assignments_needed.clone()
                    } else {
                        original_assignments_needed.clone()
                    };

                let asset_spend = self._select_rgb_inputs(
                    asset_id.clone(),
                    &assignments_needed,
                    input_unspents.clone(),
                    &mut selected,
                    Self::max_input_allocations(&TypeOfTransition::Transfer),
                )?;

                let transfer_info = InfoAssetTransfer {
                    asset_info,
                    recipients: local_recipients[asset_id].clone(),
                    asset_spend,
                    original_assignments_needed,
                    assignments_needed,
                    assignments_spent: HashMap::new(),
                    main_transition,
                    burn_reason: None,
                    before_block: None,
                    linked_to_contract: None,
                    beneficiaries_witness: vec![],
                    beneficiaries_blinded: vec![],
                    change_destinations: vec![],
                };
                transfer_info_map.insert(asset_id.clone(), transfer_info);
            }

            // now that the assignments are confirmed available, ensure each invoice can still
            // accept a transfer on (one of) its proxies, proceeding only if a proxy reports it as
            // available. Done here (not earlier) so an InsufficientAssignments error takes
            // precedence
            if !invoices_checked {
                invoices_checked = true;
                for recipients in local_recipients.values() {
                    for lr in recipients
                        .iter()
                        .filter(|lr| !lr.transport_endpoints.is_empty())
                    {
                        let (invoice_id, _) = lr.proxy_ids("");
                        let mut full = false;
                        let mut unknown = false;
                        let mut available = false;
                        for lte in lr.transport_endpoints.iter().filter(|e| e.usable) {
                            // a proxy that cannot be asked is skipped, as another one may still
                            // have the invoice available
                            let check = async {
                                ProxyClient::new(&lte.endpoint)?
                                    .check_invoices(std::slice::from_ref(&invoice_id))
                                    .await
                            };
                            let result = match check.await {
                                Ok(res) => res.result,
                                Err(e) => {
                                    debug!(self.logger, "Invoice check error: {e}");
                                    continue;
                                }
                            };
                            match result.and_then(|r| r.get(&invoice_id).map(|r| r.status)) {
                                Some(InvoiceStatus::Available) => {
                                    available = true;
                                    break;
                                }
                                Some(InvoiceStatus::Full) => full = true,
                                Some(InvoiceStatus::Unknown) => unknown = true,
                                None => {}
                            }
                        }
                        if !available {
                            return Err(if full {
                                Error::InvoiceQuotaExceeded
                            } else if unknown {
                                Error::InvoiceNotReserved
                            } else {
                                Error::NoValidTransportEndpoint
                            });
                        }
                    }
                }
            }

            match self
                ._prepare_transfer_psbt_wasm(
                    &mut transfer_info_map,
                    donation,
                    unspents.clone(),
                    &input_unspents,
                    &witness_recipients,
                    fee_rate_checked,
                    min_confirmations,
                    Some(expiration_timestamp as i64),
                    lock_time,
                    Some(operation_secret_key.clone()),
                    sender_transport_endpoint.clone(),
                    &mut runtime,
                    &mut rejected,
                    &mut reject_lists,
                    dry_run,
                )
                .await?
            {
                PrepareTransferPsbtResult::Retry => continue,
                PrepareTransferPsbtResult::Success(begin_data) => break begin_data,
            }
        };

        // release the RGB stock so the backup can snapshot it
        drop(runtime);
        if !dry_run {
            self.update_backup_info(false)?;
        }

        info!(self.logger, "Send (begin) completed");
        Ok(SendBeginResult {
            psbt: begin_data.psbt,
            batch_transfer_idx: begin_data.batch_transfer_idx,
            details: SendDetails {
                fascia: begin_data.fascia,
                min_confirmations,
                entropy: begin_data.entropy,
                is_donation: donation,
            },
        })
    }

    /// Post a consignment, computing the proof of work the recipient proxy requires: a proxy under
    /// attack can raise the difficulty at any time, in which case it reports the current one and
    /// the post is retried with a new proof of work, a limited number of times.
    ///
    /// The outer result is for errors that should stop the operation, the inner one for errors
    /// specific to the proxy, which allow trying another transport endpoint.
    ///
    /// Sets `maybe_delivered` if the proxy may have the post. No answer, not even a refusal,
    /// proves the proxy did not store it: the recipient chooses the proxy.
    async fn post_consignment_with_pow(
        &self,
        proxy_client: &ProxyClient,
        data: &PostConsignmentData,
        consignment: &[u8],
        maybe_delivered: &mut bool,
    ) -> Result<Result<(), Error>, Error> {
        const MAX_POW_ATTEMPTS: u8 = 3;
        let mut difficulty = 0;
        for _ in 0..MAX_POW_ATTEMPTS {
            let pow_timestamp = now().unix_timestamp().to_string();
            let pow_nonce = crate::abort::race(async {
                Ok::<_, Error>(solve_pow_nonce(&data.transfer_id, &pow_timestamp, difficulty).await)
            })
            .await?;
            let res = proxy_client
                .post_consignment(
                    data,
                    consignment,
                    &pow_timestamp,
                    &pow_nonce,
                    maybe_delivered,
                )
                .await?;
            debug!(self.logger, "Consignment POST response: {:?}", res);
            let Some(err) = res.error else {
                // skip proxies with a non-compliant API
                return Ok(match res.result {
                    Some(_) => Ok(()),
                    None => Err(Error::Proxy {
                        details: s!("missing consignment.post result"),
                    }),
                });
            };
            match pow_difficulty_required(&err) {
                Some(required) if required <= MAX_POW_DIFFICULTY => {
                    debug!(
                        self.logger,
                        "Proof of work difficulty {required} required, retrying"
                    );
                    difficulty = required;
                }
                Some(required) => {
                    warn!(
                        self.logger,
                        "Proof of work difficulty {required} exceeds the maximum accepted"
                    );
                    return Ok(Err(map_proxy_error(err)));
                }
                None => return Ok(Err(map_proxy_error(err))),
            }
        }
        Ok(Err(Error::Proxy {
            details: s!("proof of work not accepted"),
        }))
    }

    /// Post the consignment and the media of an asset to each recipient, on the first of its
    /// transport endpoints that accepts them, marking the endpoint as used.
    ///
    /// Sets `maybe_delivered` once a recipient proxy may have a consignment
    /// (see [`post_consignment_with_pow`](Self::post_consignment_with_pow)).
    #[allow(clippy::too_many_arguments)]
    async fn post_transfer_data(
        &self,
        recipients: &mut [LocalRecipient],
        consignment: &[u8],
        asset_id: &str,
        sender_sk: &SigningKey,
        sender_pubkey_hex: &str,
        sender_transport_endpoint: Option<&str>,
        consignment_hash: &str,
        batch: bool,
        maybe_delivered: &mut bool,
    ) -> Result<(), Error> {
        if recipients.iter().all(|r| r.transport_endpoints.is_empty()) {
            return Ok(());
        }
        let medias = self
            .list_asset_media(asset_id.to_string())?
            .into_iter()
            .map(|m| match self.media.borrow().get(&m.digest) {
                Some(bytes) => Ok((m.digest, bytes.clone())),
                None => Err(Error::IO {
                    details: format!("media {} not found", m.digest),
                }),
            })
            .collect::<Result<Vec<_>, Error>>()?;
        let media_count = medias.len();
        for recipient in recipients {
            let recipient_id = &recipient.recipient_id;
            // An out-of-band recipient gets the consignment from the sender directly.
            if recipient.transport_endpoints.is_empty() {
                continue;
            }
            let sender_transport_endpoint =
                sender_transport_endpoint.ok_or_else(|| Error::Internal {
                    details: s!("missing sender transport endpoint"),
                })?;
            let recipient_vk = verifying_key_from_bytes(&recipient.public_key)?;
            let derived = derive_shared(sender_sk, &recipient_vk)?;
            let encrypt = recipient.encryption != Encryption::Unsupported;
            let (invoice_id, transfer_id) = recipient.proxy_ids(sender_pubkey_hex);

            // the (optionally encrypted) consignment, signed along with the hash of the uploaded
            // bytes, is the same for every transport endpoint
            let posted = if encrypt {
                encrypt_blob(
                    consignment,
                    &derived.sym_key,
                    &decode_hash_hex(consignment_hash)?,
                )?
            } else {
                consignment.to_vec()
            };
            let blob_hash = hex::encode(sha256_digest(&posted));
            let consignment_data = PostConsignmentData {
                invoice_id,
                transfer_id: transfer_id.clone(),
                sender_transport_endpoint: sender_transport_endpoint.to_string(),
                sender_pk: sender_pubkey_hex.to_string(),
                consignment_hash: consignment_hash.to_string(),
                batch,
                signature: hex::encode(sign_ed25519(
                    sender_sk,
                    &sha256_digest(
                        post_consignment_message(&transfer_id, consignment_hash, &blob_hash)
                            .as_bytes(),
                    ),
                )),
            };
            let media_posts = medias
                .iter()
                .map(|(digest, bytes)| {
                    let media_id = derived.media_id(digest);
                    let payload = if encrypt {
                        encrypt_blob(bytes, &derived.sym_key, &decode_hash_hex(digest)?)?
                    } else {
                        bytes.clone()
                    };
                    let media_blob_hash = hex::encode(sha256_digest(&payload));
                    let signature = hex::encode(sign_ed25519(
                        sender_sk,
                        &sha256_digest(
                            post_media_message(&transfer_id, &media_id, &media_blob_hash)
                                .as_bytes(),
                        ),
                    ));
                    Ok((media_id, payload, signature))
                })
                .collect::<Result<Vec<_>, Error>>()?;

            let mut found_valid = false;
            // the error of the last endpoint that refused to create the transfer, if any
            let mut refusal = None;
            for transport_endpoint in recipient.transport_endpoints.iter_mut() {
                if transport_endpoint.used {
                    found_valid = true;
                    break;
                }
                if transport_endpoint.transport_type != TransportType::JsonRpc
                    || !transport_endpoint.usable
                {
                    debug!(
                        self.logger,
                        "Skipping transport endpoint {:?}", transport_endpoint
                    );
                    continue;
                }
                let proxy_url = transport_endpoint.endpoint.clone();
                debug!(
                    self.logger,
                    "Posting consignment for recipient ID: {recipient_id}"
                );
                let proxy_client = ProxyClient::new(&proxy_url)?;

                // skip a proxy that would refuse some of the media after the consignment is posted,
                // or that doesn't tell how many it accepts
                if media_count > 0 {
                    let max_media = proxy_client
                        .get_info()
                        .await
                        .ok()
                        .and_then(|res| res.result)
                        .as_ref()
                        .and_then(proxy_max_media);
                    let Some(max_media) = max_media else {
                        debug!(self.logger, "Proxy {proxy_url} doesn't report max media");
                        continue;
                    };
                    if media_count > max_media {
                        debug!(
                            self.logger,
                            "Proxy {proxy_url} accepts {max_media} media, {media_count} needed"
                        );
                        refusal = Some(Error::ProxyTooManyMedia);
                        continue;
                    }
                }

                match self
                    .post_consignment_with_pow(
                        &proxy_client,
                        &consignment_data,
                        &posted,
                        maybe_delivered,
                    )
                    .await?
                {
                    Ok(()) => {}
                    // the transfer cannot be created on this transport endpoint
                    Err(
                        e @ (Error::InvoiceNotReserved
                        | Error::InvoiceExpired
                        | Error::InvoiceQuotaExceeded
                        | Error::TransferIDDeleted
                        | Error::ProxyDraining),
                    ) => {
                        refusal = Some(e);
                        continue;
                    }
                    Err(e @ Error::ProxyCannotChange { .. }) => return Err(e),
                    Err(_) => continue,
                }

                for (media_id, payload, signature) in &media_posts {
                    let media_res = proxy_client
                        .post_media(&transfer_id, media_id, payload, signature)
                        .await?;
                    debug!(self.logger, "Attachment POST response: {:?}", media_res);
                    if let Some(err) = media_res.error {
                        return Err(map_proxy_error(err));
                    }
                }

                transport_endpoint.used = true;
                found_valid = true;
                break;
            }
            if !found_valid {
                return Err(refusal.unwrap_or(Error::NoValidTransportEndpoint));
            }
        }

        Ok(())
    }

    /// Complete the send operation (wasm32 async).
    ///
    /// See native [`send_end`](Wallet::send_end) for full documentation.
    ///
    /// After a post error in a non-donation send, the wallet asks the sender proxy to revoke the
    /// signed TX. A revoke cancels the send: a later end returns [`Error::SendCancelled`], unless
    /// the send has failed since. If the revoke fails and a recipient may have the consignment, the
    /// wallet saves the send.
    ///
    /// A send that already ended or failed returns [`Error::CannotEndTransfer`].
    ///
    /// The wallet applies the broadcast TX locally. It syncs only after a dry-run begin, to find an
    /// input it does not know.
    pub async fn send_end(
        &mut self,
        online: Online,
        signed_psbt: String,
    ) -> Result<OperationResult, Error> {
        let cp = self.checkpoint("send_end");
        let mut data_txid = None;
        let res = self._send_end(online, signed_psbt, &mut data_txid).await;
        // keep the posted consignments and used flags when the call or its commit fails. A retry
        // posts the same bytes and skips used endpoints.
        let kept = data_txid.and_then(|txid| {
            let a = self.transfer_artifacts.get(&txid)?;
            let donation = a.batch_info.as_ref().is_some_and(|info| info.donation);
            Some((
                txid,
                a.consignment_bytes.borrow().clone(),
                a.asset_infos.clone(),
                donation,
                a.send_cancelled,
            ))
        });
        let (e, bdk_changed) = match self.commit_in_memory(cp, res, |_| false) {
            (Ok(op), _) => {
                // drop donation data only after the commit: a rollback must keep the used flags
                if let Some((txid, _, _, true, _)) = &kept {
                    self.keep_only_consignments(txid);
                }
                self.flush().await?;
                return Ok(op);
            }
            (Err(e), bdk_changed) => (e, bdk_changed),
        };
        let used = |infos: &BTreeMap<String, InfoAssetTransfer>| {
            infos
                .values()
                .flat_map(|i| &i.recipients)
                .flat_map(|r| &r.transport_endpoints)
                .filter(|e| e.used)
                .count()
        };
        // save the BDK changes that rollback keeps
        let mut save = bdk_changed;
        if let Some((txid, consignment_bytes, asset_infos, _, send_cancelled)) = kept
            && let Some(artifacts) = self.transfer_artifacts.get_mut(&txid)
            && (consignment_bytes != *artifacts.consignment_bytes.get_mut()
                || used(&asset_infos) > used(&artifacts.asset_infos)
                || send_cancelled != artifacts.send_cancelled)
        {
            *artifacts.consignment_bytes.get_mut() = consignment_bytes;
            artifacts.asset_infos = asset_infos;
            artifacts.send_cancelled = send_cancelled;
            self.update_backup_info(false)?;
            save = true;
        }
        if save && let Err(f) = self.flush().await {
            return Err(match e {
                e @ Error::Database { .. } => e,
                e => Error::Database {
                    details: format!("{f}; {e}"),
                },
            });
        }
        Err(e)
    }

    async fn _send_end(
        &mut self,
        online: Online,
        signed_psbt: String,
        data_txid: &mut Option<String>,
    ) -> Result<OperationResult, Error> {
        info!(self.logger, "Sending (end)...");
        self.check_online(online)?;

        let psbt = Psbt::from_str(&signed_psbt)?;
        let txid = psbt.unsigned_tx.compute_txid().to_string();

        // a send can end again, e.g. after a crash, only while it is initiated
        // a failed send must not go back to waiting for the counterparty
        self._check_end_initiated(&txid)?;

        // extract the signed transaction (needed for its hash and, for donations, to embed it)
        let tx = psbt.clone().extract_tx().map_err(InternalError::from)?;
        // the transfer data uses the signed TXID, the DB rows use the unsigned one
        let signed_txid = tx.compute_txid().to_string();
        *data_txid = Some(signed_txid.clone());
        let artifacts =
            self.transfer_artifacts
                .get(&signed_txid)
                .ok_or_else(|| Error::UnknownTransfer {
                    txid: signed_txid.clone(),
                })?;
        if !artifacts.is_operation(|t| *t == TypeOfTransition::Transfer) {
            return Err(Error::WrongOperation { txid });
        }
        // the proxy forgets a revocation after expiry, so the wallet keeps its own mark
        if artifacts.send_cancelled {
            return Err(Error::SendCancelled);
        }
        let info_contents = artifacts.batch_info.clone().ok_or(Error::Internal {
            details: s!("missing batch info in transfer artifacts"),
        })?;
        let mut asset_infos = artifacts.asset_infos.clone();

        let tx_bytes = bdk_wallet::bitcoin::consensus::encode::serialize(&tx);
        let signed_tx_hash_raw = sha256_digest(&tx_bytes);
        let signed_tx_hash = hex::encode(signed_tx_hash_raw);

        let (fascia, consignment_bytes) = self
            ._build_send_consignments(&signed_txid, Some(&tx))
            .await?;

        // sender operation key (one per operation, shared across all recipients)
        let seed: [u8; 32] = info_contents
            .operation_secret_key
            .clone()
            .and_then(|s| s.try_into().ok())
            .ok_or_else(|| Error::Internal {
                details: s!("missing operation secret key"),
            })?;
        let sender_sk = ed25519_from_seed(&seed);
        let sender_pubkey_hex = hex::encode(sender_sk.verifying_key().to_bytes());
        // Only proxy recipients need it.
        let sender_transport_endpoint = info_contents.sender_transport_endpoint.clone();

        let total_recipients: usize = asset_infos.values().map(|t| t.recipients.len()).sum();
        let batch = total_recipients > 1;

        let mut consignment_hashes: HashMap<String, String> = HashMap::new();
        for asset_id in asset_infos.keys() {
            let bytes = consignment_bytes.get(asset_id).ok_or(Error::Internal {
                details: s!("missing consignment bytes"),
            })?;
            consignment_hashes.insert(asset_id.clone(), hex::encode(sha256_digest(bytes)));
        }

        // expiration plus the sender proxy retention grace, until which recipients may still
        // obtain and broadcast the signed TX
        let mut broadcast_deadline = None;
        // whether the operation was registered earlier and has expired since, so there is nothing
        // left to post
        let mut operation_expired = false;
        let has_proxy_recipients = asset_infos.values().any(|t| {
            t.recipients
                .iter()
                .any(|r| !r.transport_endpoints.is_empty())
        });
        // the sender proxy and the transfer IDs, once registered there; from then on, a recipient
        // with its consignment can get the signed TX
        let mut registration = None;
        // an earlier end may have posted the consignments, then lost its state before a save
        let mut maybe_delivered = false;
        // ACK preparation on the sender's own proxy (non-donation only), before posting
        // consignments
        if !info_contents.donation && has_proxy_recipients {
            let mut transfer_data: HashMap<String, AckTransferData> = HashMap::new();
            for (asset_id, info_asset) in &asset_infos {
                let consignment_hash = consignment_hashes[asset_id].clone();
                for recipient in &info_asset.recipients {
                    // An out-of-band recipient does not contact the sender proxy.
                    if recipient.transport_endpoints.is_empty() {
                        continue;
                    }
                    let vk = verifying_key_from_bytes(&recipient.public_key)?;
                    let derived = derive_shared(&sender_sk, &vk)?;
                    let enc_tx = encrypt_blob(&tx_bytes, &derived.sym_key, &signed_tx_hash_raw)?;
                    let (_, transfer_id) = recipient.proxy_ids(&sender_pubkey_hex);
                    transfer_data.insert(
                        transfer_id,
                        AckTransferData {
                            recipient_pk: hex::encode(&recipient.public_key),
                            consignment_hash: consignment_hash.clone(),
                            signed_tx: general_purpose::STANDARD.encode(&enc_tx),
                        },
                    );
                }
            }
            // a send with a counterparty always has an expiration (required by the public API)
            let expiration = info_contents
                .expiration_timestamp
                .ok_or_else(|| Error::Internal {
                    details: s!("missing expiration"),
                })?;
            let sender_transport_endpoint =
                sender_transport_endpoint
                    .as_deref()
                    .ok_or_else(|| Error::Internal {
                        details: s!("missing sender transport endpoint"),
                    })?;
            let sender_proxy_url =
                self.convert_transport_endpoint_url(sender_transport_endpoint)?;
            let retention_grace = sender_proxy_retention_grace(&sender_proxy_url).await?;
            broadcast_deadline = Some(expiration.saturating_add(i64::from(retention_grace)));
            let proxy_client = ProxyClient::new(&sender_proxy_url)?;
            let transfer_ids: Vec<String> = transfer_data.keys().cloned().collect();
            let expiration = expiration.to_string();
            // only needed by proxies with proxy-level authentication enabled
            let signature = self.online_data.as_ref().and_then(|online_data| {
                online_data.proxy_auth_signature(
                    &sender_proxy_url,
                    &prepare_ack_auth_message(
                        &sender_pubkey_hex,
                        &expiration,
                        &signed_tx_hash,
                        &transfer_data,
                    ),
                )
            });
            let res = proxy_client
                .prepare_ack(
                    transfer_data,
                    &expiration,
                    &signed_tx_hash,
                    &sender_pubkey_hex,
                    signature,
                )
                .await?;
            if let Some(err) = res.error {
                match map_proxy_error(err) {
                    // this wallet revoked the signed TX after a post error at an earlier end, and
                    // the mark is missing (its save failed, or a backup from before it was
                    // restored)
                    Error::SignedTxCleared => {
                        self.transfer_artifacts
                            .get_mut(&signed_txid)
                            .expect("artifacts checked above")
                            .send_cancelled = true;
                        return Err(Error::SendCancelled);
                    }
                    // the operation has expired: if it was registered earlier (by this wallet
                    // before a crash) only the local state is left to update, from which the
                    // refresh settles or fails the operation, otherwise it can no longer be
                    // started
                    e @ Error::ExpirationInvalid => {
                        if !sender_proxy_knows_operation(&proxy_client, &transfer_ids, &sender_sk)
                            .await?
                        {
                            return Err(e);
                        }
                        operation_expired = true;
                    }
                    e => return Err(e),
                }
            } else {
                // the sender proxy tells whether it has just registered the operation
                maybe_delivered = res.result != Some(true);
            }
            registration = Some((proxy_client, transfer_ids));
        }

        // an expired operation can no longer progress, so its consignments are not posted
        let mut post_result = Ok(());
        if !operation_expired {
            for (asset_id, info_contents_asset) in asset_infos.iter_mut() {
                post_result = self
                    .post_transfer_data(
                        &mut info_contents_asset.recipients,
                        &consignment_bytes[asset_id],
                        asset_id,
                        &sender_sk,
                        &sender_pubkey_hex,
                        sender_transport_endpoint.as_deref(),
                        &consignment_hashes[asset_id],
                        batch,
                        &mut maybe_delivered,
                    )
                    .await;
                if post_result.is_err() {
                    break;
                }
            }
        }

        // keep the used flags, so a retry doesn't post to the same endpoints again
        let artifacts = self
            .transfer_artifacts
            .get_mut(&signed_txid)
            .expect("artifacts checked above");
        artifacts.asset_infos = asset_infos.clone();
        if let Err(e) = post_result {
            // a recipient may have the signed TX: keep the send unless the sender proxy revokes
            // it. Ask for the revocation after any post error of a registered send
            if let Some((proxy_client, transfer_ids)) = &registration {
                match clean_ack_signed(proxy_client, transfer_ids, &sender_sk).await {
                    Ok(CleanAckOutcome::Revoked) => {
                        info!(
                            self.logger,
                            "Signed TX revoked after a failed post, dropping the send: {e}"
                        );
                        artifacts.send_cancelled = true;
                        return Err(e);
                    }
                    Ok(CleanAckOutcome::Released) => {
                        warn!(
                            self.logger,
                            "Signed TX not revoked after a failed post, as it's been released"
                        );
                        maybe_delivered = true;
                    }
                    other => warn!(
                        self.logger,
                        "Signed TX not revoked after a failed post: {other:?}"
                    ),
                }
            }
            // no recipient can have the consignment or the signed TX: nothing happened
            if !maybe_delivered {
                return Err(e);
            }
            warn!(
                self.logger,
                "Saving the operation, as a recipient may have its consignment: {e}"
            );
        }
        artifacts.signed_tx = Some(tx_bytes.clone());

        let batch_transfer_idx = if info_contents.donation {
            // Broadcast immediately for donations
            let mut runtime = self.rgb_runtime()?;
            // Save before broadcast: the outputs are then the wallet's own.
            let idx = self
                ._update_or_save_transfers(
                    txid.clone(),
                    &asset_infos,
                    &info_contents,
                    TransferStatus::WaitingConfirmations,
                    &consignment_hashes,
                    &[],
                    true,
                )
                .await?;
            self._broadcast_psbt(psbt).await?;
            runtime.consume_fascia(fascia, None)?;
            idx
        } else {
            let idx = self
                ._update_or_save_transfers(
                    txid.clone(),
                    &asset_infos,
                    &info_contents,
                    TransferStatus::WaitingCounterparty,
                    &consignment_hashes,
                    &tx_inputs(&psbt.unsigned_tx),
                    true,
                )
                .await?;
            if broadcast_deadline.is_some() {
                let batch_transfer = self
                    .database
                    .iter_batch_transfers()?
                    .into_iter()
                    .find(|bt| bt.idx == idx)
                    .expect("batch transfer has just been saved");
                let mut updated: DbBatchTransferActMod = batch_transfer.into();
                updated.broadcast_deadline = ActiveValue::Set(broadcast_deadline);
                self.database.update_batch_transfer(&mut updated)?;
            }
            idx
        };

        self.update_backup_info(false)?;

        info!(self.logger, "Send (end) completed");
        Ok(OperationResult {
            txid,
            batch_transfer_idx,
            entropy: info_contents.entropy,
        })
    }

    pub(crate) async fn _send_end_db_update_only(
        &mut self,
        online: Online,
        signed_psbt: String,
    ) -> Result<OperationResult, Error> {
        info!(self.logger, "Sending (end) db update only...");
        self.check_online(online)?;
        let psbt = Psbt::from_str(&signed_psbt)?;
        let unsigned = psbt.unsigned_tx.compute_txid().to_string();
        self._check_end_initiated(&unsigned)?;
        let tx = psbt.extract_tx().map_err(InternalError::from)?;
        let txid = tx.compute_txid().to_string();
        let artifacts = self
            .transfer_artifacts
            .get(&txid)
            .ok_or_else(|| Error::UnknownTransfer { txid: txid.clone() })?;
        // another operation (including a non-donation send) would skip its checks and steps
        let info_contents = artifacts
            .batch_info
            .clone()
            .filter(|b| b.donation && artifacts.is_operation(|t| *t == TypeOfTransition::Transfer))
            .ok_or_else(|| Error::WrongOperation { txid: txid.clone() })?;
        let asset_infos = artifacts.asset_infos.clone();

        // this also updates BDK and the UTXOs in the DB
        self._broadcast_signed_tx(tx).await?;

        let mut consignment_hashes = HashMap::new();
        {
            let bytes = self.transfer_artifacts[&txid].consignment_bytes.borrow();
            for asset_id in asset_infos.keys() {
                let consignment = bytes.get(asset_id).ok_or_else(|| Error::IO {
                    details: format!("consignment for asset {asset_id} not found"),
                })?;
                consignment_hashes
                    .insert(asset_id.clone(), hex::encode(sha256_digest(consignment)));
            }
        }
        let batch_transfer_idx = self
            ._update_or_save_transfers(
                txid.clone(),
                &asset_infos,
                &info_contents,
                TransferStatus::WaitingConfirmations,
                &consignment_hashes,
                &[],
                true,
            )
            .await?;
        self.keep_only_consignments(&txid);
        self.update_backup_info(false)?;

        info!(self.logger, "Send (end) db update only completed");
        Ok(OperationResult {
            txid,
            batch_transfer_idx,
            entropy: info_contents.entropy,
        })
    }

    /// Send bitcoins using the vanilla wallet.
    ///
    /// This calls [`send_btc_begin`](Wallet::send_btc_begin), signs the resulting PSBT and finally
    /// calls [`send_btc_end`](Wallet::send_btc_end).
    ///
    /// A wallet with private keys and [`Online`] data are required.
    pub async fn send_btc(
        &mut self,
        online: Online,
        address: String,
        amount: u64,
        fee_rate: u64,
        skip_sync: bool,
    ) -> Result<String, Error> {
        let cp = self.checkpoint("send_btc");
        let on_drop = self.rollback_on_drop(cp);
        let res = self
            ._send_btc(online, address, amount, fee_rate, skip_sync)
            .await;
        let cp = on_drop.disarm();
        crate::abort::shield(self.commit(cp, res, |_| false)).await
    }

    async fn _send_btc(
        &mut self,
        online: Online,
        address: String,
        amount: u64,
        fee_rate: u64,
        skip_sync: bool,
    ) -> Result<String, Error> {
        info!(self.logger, "Sending BTC...");
        self._check_xprv()?;
        let psbt = self
            ._send_btc_begin(online, address, amount, fee_rate, skip_sync, false)
            .await?;
        let signed_psbt = self.sign_psbt(psbt, None)?;
        let res = crate::abort::end(self._send_btc_end(online, signed_psbt)).await?;
        info!(self.logger, "Send BTC completed");
        Ok(res)
    }

    /// Prepare the PSBT to send bitcoins (wasm32 async).
    ///
    /// See native [`send_btc_begin`](Wallet::send_btc_begin) for full documentation.
    ///
    /// If `dry_run` is true, the wallet records no pending operation and reserves no inputs.
    /// It does not change its backup info.
    /// [`send_btc_end`](Wallet::send_btc_end) refuses the PSBT with [`Error::UnknownTransfer`].
    pub async fn send_btc_begin(
        &mut self,
        online: Online,
        address: String,
        amount: u64,
        fee_rate: u64,
        skip_sync: bool,
        dry_run: bool,
    ) -> Result<String, Error> {
        let cp = self.checkpoint("send_btc_begin");
        let res = self
            ._send_btc_begin(online, address, amount, fee_rate, skip_sync, dry_run)
            .await;
        self.commit(cp, res, |_| false).await
    }

    async fn _send_btc_begin(
        &mut self,
        online: Online,
        address: String,
        amount: u64,
        fee_rate: u64,
        skip_sync: bool,
        dry_run: bool,
    ) -> Result<String, Error> {
        info!(self.logger, "Sending BTC (begin)...");
        self.check_online(online)?;
        let fee_rate_checked = self._check_fee_rate(fee_rate)?;

        if !skip_sync {
            self.fast_sync(false).await?;
        }

        let script_pubkey = self.get_script_pubkey(&address)?;

        let mut unspendable = self._get_unspendable_bdk_outpoints()?;
        unspendable.extend(self.get_reserved_vanilla_outpoints()?);

        let change = self.vanilla_change()?;
        let mut tx_builder = self.bdk_wallet.build_tx();
        tx_builder
            .unspendable(unspendable)
            .add_recipient(script_pubkey, BdkAmount::from_sat(amount))
            .fee_rate(fee_rate_checked);
        if let Some(change) = change {
            tx_builder.drain_to(change);
        }

        let mut psbt = tx_builder.finish().map_err(|e| match e {
            bdk_wallet::error::CreateTxError::CoinSelection(InsufficientFunds {
                needed,
                available,
            }) => Error::InsufficientBitcoins {
                needed: needed.to_sat(),
                available: available.to_sat(),
            },
            bdk_wallet::error::CreateTxError::OutputBelowDustLimit(_) => {
                Error::OutputBelowDustLimit
            }
            _ => Error::Internal {
                details: e.to_string(),
            },
        })?;
        self.add_non_witness_utxos(&mut psbt);

        if !dry_run {
            self._record_vanilla_begin(&psbt, WalletTransactionType::SendBtc)?;
        }

        info!(self.logger, "Send BTC (begin) completed");
        Ok(psbt.to_string())
    }

    /// Broadcast the PSBT to send bitcoins (wasm32 async).
    ///
    /// See native [`send_btc_end`](Wallet::send_btc_end) for full documentation.
    ///
    /// The wallet does not sync: it applies the broadcast TX locally.
    pub async fn send_btc_end(
        &mut self,
        online: Online,
        signed_psbt: String,
    ) -> Result<String, Error> {
        let cp = self.checkpoint("send_btc_end");
        let res = self._send_btc_end(online, signed_psbt).await;
        self.commit(cp, res, |_| false).await
    }

    async fn _send_btc_end(
        &mut self,
        online: Online,
        signed_psbt: String,
    ) -> Result<String, Error> {
        info!(self.logger, "Sending BTC (end)...");
        self.check_online(online)?;

        let tx = self
            ._end_vanilla(signed_psbt, WalletTransactionType::SendBtc)
            .await?;

        info!(self.logger, "Send BTC (end) completed");
        Ok(tx.compute_txid().to_string())
    }

    /// Get a fee estimation for the given number of blocks.
    pub async fn get_fee_estimation(&self, online: Online, blocks: u16) -> Result<f64, Error> {
        info!(self.logger, "Getting fee estimation...");
        self.check_online(online)?;

        if !(MIN_BLOCK_ESTIMATION..=MAX_BLOCK_ESTIMATION).contains(&blocks) {
            return Err(Error::InvalidEstimationBlocks);
        }

        let estimation = self.indexer().fee_estimation(blocks).await?;

        info!(self.logger, "Get fee estimation completed");
        Ok(estimation)
    }

    /// Send all bitcoin funds to the provided address.
    ///
    /// <div class="warning">Warning: draining all funds is a destructive and irreversible
    /// operation, only do this if you know what you're doing! It spends the colored UTXOs too
    /// and destroys their assets. After draining the wallet will not be usable anymore.</div>
    ///
    /// This calls [`drain_to_begin`](Wallet::drain_to_begin), signs the resulting PSBT and finally
    /// calls [`drain_to_end`](Wallet::drain_to_end).
    ///
    /// A wallet with private keys is required.
    pub async fn drain_to(
        &mut self,
        online: Online,
        address: String,
        fee_rate: u64,
    ) -> Result<String, Error> {
        let cp = self.checkpoint("drain_to");
        let on_drop = self.rollback_on_drop(cp);
        let res = self._drain_to(online, address, fee_rate).await;
        let cp = on_drop.disarm();
        crate::abort::shield(self.commit(cp, res, |_| false)).await
    }

    async fn _drain_to(
        &mut self,
        online: Online,
        address: String,
        fee_rate: u64,
    ) -> Result<String, Error> {
        info!(self.logger, "Draining to '{}'...", address);
        self._check_xprv()?;
        let psbt = self
            ._drain_to_begin(online, address, fee_rate, false)
            .await?;
        let signed_psbt = self.sign_psbt(psbt, None)?;
        let res = crate::abort::end(self._drain_to_end(online, signed_psbt)).await?;
        info!(self.logger, "Drain completed");
        Ok(res)
    }

    /// Prepare the PSBT to drain all wallet funds.
    ///
    /// <div class="warning">Warning: draining all funds is a destructive and irreversible
    /// operation, only do this if you know what you're doing! It spends the colored UTXOs too
    /// and destroys their assets. After draining the wallet will not be usable anymore.</div>
    ///
    /// If `dry_run` is true, the wallet records no pending operation and reserves no inputs.
    /// It does not change its backup info.
    /// [`drain_to_end`](Wallet::drain_to_end) refuses the PSBT with [`Error::UnknownTransfer`].
    pub async fn drain_to_begin(
        &mut self,
        online: Online,
        address: String,
        fee_rate: u64,
        dry_run: bool,
    ) -> Result<String, Error> {
        let cp = self.checkpoint("drain_to_begin");
        let res = self
            ._drain_to_begin(online, address, fee_rate, dry_run)
            .await;
        self.commit(cp, res, |_| false).await
    }

    async fn _drain_to_begin(
        &mut self,
        online: Online,
        address: String,
        fee_rate: u64,
        dry_run: bool,
    ) -> Result<String, Error> {
        info!(self.logger, "Draining (begin) to '{}'...", address);
        self.check_online(online)?;
        let fee_rate_checked = self._check_fee_rate(fee_rate)?;

        self.fast_sync(true).await?;
        self.fast_sync(false).await?;

        let script_pubkey = self.get_script_pubkey(&address)?;

        let mut tx_builder = self.bdk_wallet.build_tx();
        tx_builder
            .drain_wallet()
            .drain_to(script_pubkey)
            .fee_rate(fee_rate_checked);

        let mut psbt = tx_builder.finish().map_err(|e| match e {
            bdk_wallet::error::CreateTxError::CoinSelection(InsufficientFunds {
                needed,
                available,
            }) => Error::InsufficientBitcoins {
                needed: needed.to_sat(),
                available: available.to_sat(),
            },
            bdk_wallet::error::CreateTxError::OutputBelowDustLimit(_) => {
                Error::OutputBelowDustLimit
            }
            _ => Error::Internal {
                details: e.to_string(),
            },
        })?;
        self.add_non_witness_utxos(&mut psbt);

        if !dry_run {
            self._record_vanilla_begin(&psbt, WalletTransactionType::Drain)?;
        }

        info!(self.logger, "Drain (begin) completed");
        Ok(psbt.to_string())
    }

    /// Broadcast the PSBT to drain wallet funds.
    ///
    /// The wallet does not sync: it applies the broadcast TX locally.
    pub async fn drain_to_end(
        &mut self,
        online: Online,
        signed_psbt: String,
    ) -> Result<String, Error> {
        let cp = self.checkpoint("drain_to_end");
        let res = self._drain_to_end(online, signed_psbt).await;
        self.commit(cp, res, |_| false).await
    }

    async fn _drain_to_end(
        &mut self,
        online: Online,
        signed_psbt: String,
    ) -> Result<String, Error> {
        info!(self.logger, "Draining (end)...");
        self.check_online(online)?;

        let tx = self
            ._end_vanilla(signed_psbt, WalletTransactionType::Drain)
            .await?;

        info!(self.logger, "Drain (end) completed");
        Ok(tx.compute_txid().to_string())
    }

    /// Inflate RGB assets.
    ///
    /// This calls [`inflate_begin`](Wallet::inflate_begin), signs the resulting PSBT and finally
    /// calls [`inflate_end`](Wallet::inflate_end).
    ///
    /// A wallet with private keys is required.
    pub async fn inflate(
        &mut self,
        online: Online,
        asset_id: String,
        inflation_amounts: Vec<u64>,
        fee_rate: u64,
        min_confirmations: u8,
    ) -> Result<OperationResult, Error> {
        let cp = self.checkpoint("inflate");
        let res = self
            ._inflate(
                online,
                asset_id,
                inflation_amounts,
                fee_rate,
                min_confirmations,
            )
            .await;
        crate::abort::shield(self.commit(cp, res, |_| false)).await
    }

    async fn _inflate(
        &mut self,
        online: Online,
        asset_id: String,
        inflation_amounts: Vec<u64>,
        fee_rate: u64,
        min_confirmations: u8,
    ) -> Result<OperationResult, Error> {
        info!(self.logger, "Inflating amounts: {:?}...", inflation_amounts);
        self._check_xprv()?;
        self.check_online(online)?;
        let begin = self
            ._inflate_begin(
                online,
                asset_id,
                inflation_amounts,
                fee_rate,
                min_confirmations,
                true,
            )
            .await?;
        let signed_psbt = self.sign_psbt(begin.psbt, None)?;
        let res = crate::abort::end(self._inflate_end(online, signed_psbt)).await?;
        info!(self.logger, "Inflate completed");
        Ok(res)
    }

    /// Prepare the PSBT to inflate an IFA asset, one new UTXO per amount in `inflation_amounts`.
    ///
    /// If `dry_run` is false, the wallet saves the transfer as [`TransferStatus::Initiated`] and
    /// returns its batch transfer idx. If true, it saves and reserves nothing.
    /// Sign the PSBT and give it to [`inflate_end`](Wallet::inflate_end).
    pub async fn inflate_begin(
        &mut self,
        online: Online,
        asset_id: String,
        inflation_amounts: Vec<u64>,
        fee_rate: u64,
        min_confirmations: u8,
        dry_run: bool,
    ) -> Result<InflateBeginResult, Error> {
        let cp = self.checkpoint("inflate_begin");
        let res = self
            ._inflate_begin(
                online,
                asset_id,
                inflation_amounts,
                fee_rate,
                min_confirmations,
                dry_run,
            )
            .await;
        self.commit(cp, res, |_| false).await
    }

    async fn _inflate_begin(
        &mut self,
        online: Online,
        asset_id: String,
        inflation_amounts: Vec<u64>,
        fee_rate: u64,
        min_confirmations: u8,
        dry_run: bool,
    ) -> Result<InflateBeginResult, Error> {
        info!(
            self.logger,
            "Inflating (begin) amounts: {:?}...", inflation_amounts
        );
        self.check_online(online)?;

        let asset = self.database.check_asset_exists(asset_id.clone())?;
        let schema = asset.schema;
        self.check_schema_support(&schema)?;
        if !SCHEMAS_SUPPORTING_INFLATION.contains(&schema) {
            return Err(Error::UnsupportedInflation {
                asset_schema: schema,
            });
        }

        let known_circulating_supply = asset
            .known_circulating_supply
            .unwrap()
            .parse::<u64>()
            .unwrap();
        let inflation =
            self.get_total_inflation_amount(&inflation_amounts, known_circulating_supply)?;
        if inflation == 0 {
            return Err(Error::NoInflationAmounts);
        }

        let (fee_rate_checked, unspents, input_unspents, mut runtime) =
            self._get_transfer_begin_data(fee_rate)?;

        let assignments_needed = AssignmentsCollection {
            inflation,
            ..Default::default()
        };
        let asset_spend = self._select_rgb_inputs(
            asset_id.clone(),
            &assignments_needed,
            input_unspents.clone(),
            &mut SelectedInputs::default(),
            Self::max_input_allocations(&TypeOfTransition::Inflate),
        )?;

        let network: ChainNet = self.bitcoin_network().into();
        let amount_sat = asset_spend.input_btc_amt / inflation_amounts.len() as u64;
        let dust = self
            .bdk_wallet
            .public_descriptor(KeychainKind::External)
            .dust_value()
            .to_sat();
        let amount_sat = max(amount_sat, dust);
        let mut local_recipients = vec![];
        let mut witness_recipients: Vec<(ScriptBuf, u64)> = vec![];
        for (idx, amt) in inflation_amounts.iter().enumerate() {
            let script_pubkey = self
                ._get_new_address(KeychainKind::External)?
                .script_pubkey();
            let beneficiary = beneficiary_from_script_buf(script_pubkey.clone());
            let beneficiary = XChainNet::with(network, beneficiary);
            let recipient_id = beneficiary.to_string();
            witness_recipients.push((script_pubkey, amount_sat));
            let vout = idx as u32 + 1;
            local_recipients.push(LocalRecipient {
                recipient_id,
                local_recipient_data: LocalRecipientData::Witness(LocalWitnessData {
                    amount_sat,
                    blinding: None,
                    vout,
                }),
                assignment: Assignment::Fungible(*amt),
                transport_endpoints: vec![],
                public_key: vec![],
                encryption: Encryption::Unsupported,
                invoice_expiration: None,
            })
        }

        let contract_id = ContractId::from_str(&asset_id).expect("invalid contract ID");
        let asset_info = AssetInfo {
            contract_id,
            schema: asset.schema,
        };
        let transfer_info = InfoAssetTransfer {
            asset_info,
            recipients: local_recipients,
            asset_spend,
            original_assignments_needed: assignments_needed.clone(),
            assignments_needed,
            assignments_spent: HashMap::new(),
            main_transition: TypeOfTransition::Inflate,
            burn_reason: None,
            before_block: None,
            linked_to_contract: None,
            beneficiaries_witness: vec![],
            beneficiaries_blinded: vec![],
            change_destinations: vec![],
        };
        let begin_data = self
            ._prepare_single_asset_psbt(
                transfer_info,
                unspents,
                &input_unspents,
                &witness_recipients,
                fee_rate_checked,
                min_confirmations,
                None,
                None,
                &mut runtime,
                dry_run,
            )
            .await?;

        // release the RGB stock so the wallet state can be saved
        drop(runtime);

        if !dry_run {
            self.update_backup_info(false)?;
        }

        info!(self.logger, "Inflation (begin) completed");
        Ok(InflateBeginResult {
            psbt: begin_data.psbt,
            batch_transfer_idx: begin_data.batch_transfer_idx,
            details: InflateDetails {
                fascia: begin_data.fascia,
                min_confirmations,
                entropy: begin_data.entropy,
            },
        })
    }

    /// Complete the inflate operation: broadcast the PSBT and save the transfer. An inflation that
    /// begin saved is ended only while it is Initiated.
    pub async fn inflate_end(
        &mut self,
        online: Online,
        signed_psbt: String,
    ) -> Result<OperationResult, Error> {
        let cp = self.checkpoint("inflate_end");
        let res = self._inflate_end(online, signed_psbt).await;
        self.commit(cp, res, |_| false).await
    }

    async fn _inflate_end(
        &mut self,
        online: Online,
        signed_psbt: String,
    ) -> Result<OperationResult, Error> {
        info!(self.logger, "Inflating (end)...");
        self.check_online(online)?;

        let psbt = Psbt::from_str(&signed_psbt)?;
        self._check_end_initiated(&psbt.unsigned_tx.compute_txid().to_string())?;
        let txid = psbt
            .clone()
            .extract_tx()
            .map_err(InternalError::from)?
            .compute_txid()
            .to_string();

        let artifacts = self
            .transfer_artifacts
            .get(&txid)
            .ok_or(Error::UnknownTransfer { txid: txid.clone() })?;
        if !artifacts.is_operation(|t| match t {
            TypeOfTransition::Inflate => true,
            #[cfg(test)]
            TypeOfTransition::Mint => true,
            _ => false,
        }) {
            return Err(Error::WrongOperation { txid });
        }
        let fascia = artifacts.fascia()?;
        let info_contents = artifacts.batch_info.clone().ok_or(Error::Internal {
            details: s!("missing batch info in transfer artifacts"),
        })?;
        let transfer_info_map = artifacts.asset_infos.clone();

        // Save before broadcast: the outputs are then the wallet's own.
        let batch_transfer_idx = self
            ._update_or_save_transfers(
                txid.clone(),
                &transfer_info_map,
                &info_contents,
                TransferStatus::WaitingConfirmations,
                &HashMap::new(),
                &[],
                false,
            )
            .await?;

        // the artifacts stay until the stock has the fascia, so a failed sync can be retried
        let mut runtime = self.rgb_runtime()?;
        let tx = self._broadcast_psbt(psbt).await?;
        runtime.consume_fascia(fascia, None)?;
        // Drop runtime so Stock returns to RefCell before auto-save
        drop(runtime);

        self.transfer_artifacts.insert(
            txid.clone(),
            TransferArtifacts {
                signed_tx: Some(bdk_wallet::bitcoin::consensus::encode::serialize(&tx)),
                ..Default::default()
            },
        );

        let (asset_id, transfer_info) = transfer_info_map.into_iter().next().unwrap();
        // a test BFA mint has no known circulating supply
        if transfer_info.main_transition == TypeOfTransition::Inflate {
            let inflation = transfer_info.original_assignments_needed.inflation;
            let db_asset = self.database.get_asset(asset_id).unwrap().unwrap();
            let updated_known_circulating_supply = add_inflation(
                db_asset.known_circulating_supply.as_ref().unwrap(),
                inflation,
            );
            let mut updated_asset: DbAssetActMod = db_asset.into();
            updated_asset.known_circulating_supply =
                ActiveValue::Set(Some(updated_known_circulating_supply.to_string()));
            self.database.update_asset(&mut updated_asset)?;
        }

        self.update_backup_info(false)?;

        info!(self.logger, "Inflate (end) completed");
        Ok(OperationResult {
            txid,
            batch_transfer_idx,
            entropy: info_contents.entropy,
        })
    }

    /// Burn RGB assets.
    ///
    /// This calls [`burn_begin`](Wallet::burn_begin), signs the resulting PSBT and finally
    /// calls [`burn_end`](Wallet::burn_end).
    ///
    /// A wallet with private keys is required.
    pub async fn burn(
        &mut self,
        online: Online,
        asset_id: String,
        amount: u64,
        burn_reason: Option<String>,
        fee_rate: u64,
        min_confirmations: u8,
    ) -> Result<OperationResult, Error> {
        let cp = self.checkpoint("burn");
        let res = self
            ._burn(
                online,
                asset_id,
                amount,
                burn_reason,
                fee_rate,
                min_confirmations,
            )
            .await;
        crate::abort::shield(self.commit(cp, res, |_| false)).await
    }

    async fn _burn(
        &mut self,
        online: Online,
        asset_id: String,
        amount: u64,
        burn_reason: Option<String>,
        fee_rate: u64,
        min_confirmations: u8,
    ) -> Result<OperationResult, Error> {
        info!(self.logger, "Burning amount: {}...", amount);
        self._check_xprv()?;
        let begin = self
            ._burn_begin(
                online,
                asset_id,
                amount,
                burn_reason,
                fee_rate,
                min_confirmations,
                true,
            )
            .await?;
        let signed_psbt = self.sign_psbt(begin.psbt, None)?;
        let res = crate::abort::end(self._burn_end(online, signed_psbt)).await?;
        info!(self.logger, "Burn completed");
        Ok(res)
    }

    /// Prepare the PSBT to burn `amount` of an RGB asset, with the provided `fee_rate` (in
    /// sat/vB).
    ///
    /// The optional `burn_reason` is a hex-encoded 32-byte value committed in the burn
    /// transition.
    ///
    /// If `dry_run` is false, the wallet saves the transfer in [`TransferStatus::Initiated`] and
    /// returns its batch transfer idx.
    ///
    /// Sign the returned PSBT and give it to [`burn_end`](Wallet::burn_end).
    ///
    /// This doesn't require the wallet to have private keys.
    pub async fn burn_begin(
        &mut self,
        online: Online,
        asset_id: String,
        amount: u64,
        burn_reason: Option<String>,
        fee_rate: u64,
        min_confirmations: u8,
        dry_run: bool,
    ) -> Result<BurnBeginResult, Error> {
        let cp = self.checkpoint("burn_begin");
        let res = self
            ._burn_begin(
                online,
                asset_id,
                amount,
                burn_reason,
                fee_rate,
                min_confirmations,
                dry_run,
            )
            .await;
        self.commit(cp, res, |_| false).await
    }

    async fn _burn_begin(
        &mut self,
        online: Online,
        asset_id: String,
        amount: u64,
        burn_reason: Option<String>,
        fee_rate: u64,
        min_confirmations: u8,
        dry_run: bool,
    ) -> Result<BurnBeginResult, Error> {
        info!(self.logger, "Burning (begin) amount: {}...", amount);
        self.check_online(online)?;

        let asset = self.database.check_asset_exists(asset_id)?;
        let schema = asset.schema;
        self.check_schema_support(&schema)?;
        if !SCHEMAS_SUPPORTING_BURN.contains(&schema) {
            return Err(Error::UnsupportedBurn {
                asset_schema: schema,
            });
        }
        if amount == 0 {
            return Err(Error::NoBurnAmount);
        }
        let burn_reason = burn_reason
            .map(|reason| self.check_burn_reason(reason))
            .transpose()?;

        let assignments_needed = AssignmentsCollection {
            fungible: amount,
            ..Default::default()
        };
        let begin_data = self
            ._begin_without_recipient(
                online,
                asset,
                assignments_needed,
                TypeOfTransition::Burn,
                burn_reason,
                None,
                fee_rate,
                min_confirmations,
                dry_run,
            )
            .await?;

        info!(self.logger, "Burn (begin) completed");
        Ok(BurnBeginResult {
            psbt: begin_data.psbt,
            batch_transfer_idx: begin_data.batch_transfer_idx,
            details: BurnDetails {
                fascia: begin_data.fascia,
                min_confirmations,
                entropy: begin_data.entropy,
                burn_reason: burn_reason.map(|r| r.to_string()),
            },
        })
    }

    /// Complete the burn operation by broadcasting the provided PSBT and saving the transfer.
    ///
    /// The provided PSBT, prepared with the [`burn_begin`](Wallet::burn_begin) function, needs to
    /// have already been signed.
    ///
    /// The wallet keeps a consignment that proves the burn, with its full history.
    /// [`get_consignment`](Wallet::get_consignment) returns it.
    ///
    /// This doesn't require the wallet to have private keys.
    pub async fn burn_end(
        &mut self,
        online: Online,
        signed_psbt: String,
    ) -> Result<OperationResult, Error> {
        let cp = self.checkpoint("burn_end");
        let res = self._burn_end(online, signed_psbt).await;
        self.commit(cp, res, |_| false).await
    }

    async fn _burn_end(
        &mut self,
        online: Online,
        signed_psbt: String,
    ) -> Result<OperationResult, Error> {
        info!(self.logger, "Burning (end)...");
        self.check_online(online)?;

        let (res, _) = self
            ._end_without_recipient(signed_psbt, TypeOfTransition::Burn)
            .await?;

        self.update_backup_info(false)?;

        info!(self.logger, "Burn (end) completed");
        Ok(res)
    }

    /// Prepare the PSBT of an operation that pays no one (a burn or a link), spending the
    /// `assignments_needed` of `asset` with the `main_transition`.
    ///
    /// The operation assigns nothing, so it has no recipient and no recipient output.
    #[allow(clippy::too_many_arguments)]
    async fn _begin_without_recipient(
        &mut self,
        online: Online,
        asset: DbAsset,
        assignments_needed: AssignmentsCollection,
        main_transition: TypeOfTransition,
        burn_reason: Option<BurnReason>,
        linked_to_contract: Option<ContractId>,
        fee_rate: u64,
        min_confirmations: u8,
        dry_run: bool,
    ) -> Result<BeginOperationData, Error> {
        self.check_online(online)?;
        let (fee_rate_checked, unspents, input_unspents, mut runtime) =
            self._get_transfer_begin_data(fee_rate)?;

        let asset_id = asset.id;
        let asset_spend = self._select_rgb_inputs(
            asset_id.clone(),
            &assignments_needed,
            input_unspents.clone(),
            &mut SelectedInputs::default(),
            Self::max_input_allocations(&main_transition),
        )?;

        let contract_id = ContractId::from_str(&asset_id).expect("invalid contract ID");
        let transfer_info = InfoAssetTransfer {
            asset_info: AssetInfo {
                contract_id,
                schema: asset.schema,
            },
            recipients: vec![],
            asset_spend,
            original_assignments_needed: assignments_needed.clone(),
            assignments_needed,
            assignments_spent: HashMap::new(),
            main_transition,
            burn_reason,
            before_block: None,
            linked_to_contract,
            beneficiaries_witness: vec![],
            beneficiaries_blinded: vec![],
            change_destinations: vec![],
        };
        let begin_data = self
            ._prepare_single_asset_psbt(
                transfer_info,
                unspents,
                &input_unspents,
                &vec![],
                fee_rate_checked,
                min_confirmations,
                None,
                None,
                &mut runtime,
                dry_run,
            )
            .await?;
        drop(runtime);

        if !dry_run {
            self.update_backup_info(false)?;
        }

        Ok(begin_data)
    }

    /// Complete an operation that pays no one (a burn or a link) with the `main_transition`,
    /// broadcasting the `signed_psbt`. Return the result and the asset transfers of the
    /// operation.
    async fn _end_without_recipient(
        &mut self,
        signed_psbt: String,
        main_transition: TypeOfTransition,
    ) -> Result<(OperationResult, BTreeMap<String, InfoAssetTransfer>), Error> {
        let psbt = Psbt::from_str(&signed_psbt)?;
        let unsigned = psbt.unsigned_tx.compute_txid().to_string();
        self._check_end_initiated(&unsigned)?;
        let tx = psbt.clone().extract_tx().map_err(InternalError::from)?;
        let txid = tx.compute_txid().to_string();

        let artifacts = self
            .transfer_artifacts
            .get(&txid)
            .ok_or(Error::UnknownTransfer { txid: txid.clone() })?;
        if !artifacts.is_operation(|t| *t == main_transition) {
            return Err(Error::WrongOperation { txid });
        }
        let info_contents = artifacts.batch_info.clone().ok_or(Error::Internal {
            details: s!("missing batch info in transfer artifacts"),
        })?;
        let transfer_info_map = artifacts.asset_infos.clone();
        let fascia_bytes = artifacts.fascia.clone().ok_or(Error::Internal {
            details: s!("missing fascia in transfer artifacts"),
        })?;
        let mut fascia = fascia_from_bytes(fascia_bytes)?;

        // the consignment carries the signed transaction
        fascia.update_witness_tx(tx);
        let mut runtime = self.rgb_runtime()?;
        let mut consignment_bytes = HashMap::new();
        for (asset_id, transfer_info) in &transfer_info_map {
            let contract_id = transfer_info.asset_info.contract_id;
            let mut consignment = runtime.transfer_from_fascia(
                contract_id,
                [],
                [],
                transfer_info.requested_opids(&fascia),
                &fascia,
            )?;
            self.attach_spv_proofs(
                &mut runtime,
                &mut consignment,
                RgbTxid::from_str(&txid).unwrap(),
            )
            .await?;
            let mut bytes = Vec::new();
            consignment.save(&mut bytes)?;
            consignment_bytes.insert(asset_id.clone(), bytes);
        }

        let consignment_hashes: HashMap<String, String> = consignment_bytes
            .iter()
            .map(|(asset_id, bytes)| (asset_id.clone(), hex::encode(sha256_digest(bytes))))
            .collect();

        // Save before broadcast: the outputs are then the wallet's own.
        let batch_transfer_idx = self
            ._update_or_save_transfers(
                txid.clone(),
                &transfer_info_map,
                &info_contents,
                TransferStatus::WaitingConfirmations,
                &consignment_hashes,
                &[],
                false,
            )
            .await?;
        let tx = self._broadcast_psbt(psbt).await?;
        runtime.consume_fascia(fascia, None)?;
        // Drop runtime so Stock returns to RefCell before auto-save
        drop(runtime);
        self.transfer_artifacts.insert(
            txid.clone(),
            TransferArtifacts {
                signed_tx: Some(bdk_wallet::bitcoin::consensus::encode::serialize(&tx)),
                consignment_bytes: consignment_bytes.into(),
                ..Default::default()
            },
        );

        Ok((
            OperationResult {
                txid,
                batch_transfer_idx,
                entropy: info_contents.entropy,
            },
            transfer_info_map,
        ))
    }

    /// Link an RGB asset to the contract with ID `linked_to_contract` (e.g. one replacing it),
    /// spending its link right.
    ///
    /// This calls [`link_begin`](Wallet::link_begin), signs the resulting PSBT and finally
    /// calls [`link_end`](Wallet::link_end).
    ///
    /// The contract to link to is checked as in [`link_begin`](Wallet::link_begin), unless
    /// `skip_contract_checks` is true.
    ///
    /// A wallet with private keys is required.
    pub async fn link(
        &mut self,
        online: Online,
        asset_id: String,
        linked_to_contract: String,
        fee_rate: u64,
        min_confirmations: u8,
        skip_contract_checks: bool,
    ) -> Result<OperationResult, Error> {
        let cp = self.checkpoint("link");
        let res = self
            ._link(
                online,
                asset_id,
                linked_to_contract,
                fee_rate,
                min_confirmations,
                skip_contract_checks,
            )
            .await;
        crate::abort::shield(self.commit(cp, res, |_| false)).await
    }

    async fn _link(
        &mut self,
        online: Online,
        asset_id: String,
        linked_to_contract: String,
        fee_rate: u64,
        min_confirmations: u8,
        skip_contract_checks: bool,
    ) -> Result<OperationResult, Error> {
        info!(
            self.logger,
            "Linking to contract: {}...", linked_to_contract
        );
        self._check_xprv()?;
        let begin = self
            ._link_begin(
                online,
                asset_id,
                linked_to_contract,
                fee_rate,
                min_confirmations,
                skip_contract_checks,
                true,
            )
            .await?;
        let signed_psbt = self.sign_psbt(begin.psbt, None)?;
        let res = crate::abort::end(self._link_end(online, signed_psbt)).await?;
        info!(self.logger, "Link completed");
        Ok(res)
    }

    /// Prepare the PSBT to link an RGB asset to the contract with ID `linked_to_contract` (e.g. one
    /// replacing it), with the provided `fee_rate` (in sat/vB).
    ///
    /// The link spends the link right of the asset, which the wallet needs to hold, and commits the
    /// contract it links to (`linkedToContract`), which can't be the asset's own one. As the asset
    /// has at most one link right, an asset can be linked only once. The contract to link to needs
    /// to be known to the wallet, which checks it has been issued linked from the linking one
    /// (`linkedFromContract`). Set `skip_contract_checks` to skip these checks and link to a
    /// contract the wallet cannot check, e.g. one it doesn't know.
    ///
    /// If `dry_run` is false, the wallet saves the transfer in [`TransferStatus::Initiated`] and
    /// returns its batch transfer idx.
    ///
    /// Sign the returned PSBT and give it to [`link_end`](Wallet::link_end).
    ///
    /// This doesn't require the wallet to have private keys.
    pub async fn link_begin(
        &mut self,
        online: Online,
        asset_id: String,
        linked_to_contract: String,
        fee_rate: u64,
        min_confirmations: u8,
        skip_contract_checks: bool,
        dry_run: bool,
    ) -> Result<LinkBeginResult, Error> {
        let cp = self.checkpoint("link_begin");
        let res = self
            ._link_begin(
                online,
                asset_id,
                linked_to_contract,
                fee_rate,
                min_confirmations,
                skip_contract_checks,
                dry_run,
            )
            .await;
        self.commit(cp, res, |_| false).await
    }

    async fn _link_begin(
        &mut self,
        online: Online,
        asset_id: String,
        linked_to_contract: String,
        fee_rate: u64,
        min_confirmations: u8,
        skip_contract_checks: bool,
        dry_run: bool,
    ) -> Result<LinkBeginResult, Error> {
        info!(
            self.logger,
            "Linking (begin) to contract: {}...", linked_to_contract
        );
        self.check_online(online)?;

        let asset = self.database.check_asset_exists(asset_id)?;
        let schema = asset.schema;
        self.check_schema_support(&schema)?;
        if !schema.supports_link() {
            return Err(Error::UnsupportedLink {
                asset_schema: schema,
            });
        }
        let linked_to_contract =
            ContractId::from_str(&linked_to_contract).map_err(|_| Error::InvalidContractId {
                contract_id: linked_to_contract,
            })?;
        // the link right can be spent only once, linking the asset to itself would waste it
        if linked_to_contract.to_string() == asset.id {
            return Err(Error::CannotLinkToItself);
        }
        if !skip_contract_checks {
            let linked_to = self.check_linked_contract_known(&linked_to_contract)?;
            if linked_to.linked_from_contract.as_deref() != Some(asset.id.as_str()) {
                return Err(Error::InvalidLinkedContract {
                    contract_id: linked_to.id,
                    details: format!("it has not been issued linked from contract {}", asset.id),
                });
            }
        }

        let assignments_needed = AssignmentsCollection {
            link: true,
            ..Default::default()
        };
        let begin_data = self
            ._begin_without_recipient(
                online,
                asset,
                assignments_needed,
                TypeOfTransition::Link,
                None,
                Some(linked_to_contract),
                fee_rate,
                min_confirmations,
                dry_run,
            )
            .await?;

        info!(self.logger, "Link (begin) completed");
        Ok(LinkBeginResult {
            psbt: begin_data.psbt,
            batch_transfer_idx: begin_data.batch_transfer_idx,
            details: LinkDetails {
                fascia: begin_data.fascia,
                min_confirmations,
                entropy: begin_data.entropy,
            },
        })
    }

    /// Complete the link operation by broadcasting the provided PSBT and saving the transfer.
    ///
    /// The provided PSBT, prepared with the [`link_begin`](Wallet::link_begin) function, needs to
    /// have already been signed.
    ///
    /// The wallet keeps a consignment that proves the link, with its full history.
    ///
    /// This doesn't require the wallet to have private keys.
    pub async fn link_end(
        &mut self,
        online: Online,
        signed_psbt: String,
    ) -> Result<OperationResult, Error> {
        let cp = self.checkpoint("link_end");
        let res = self._link_end(online, signed_psbt).await;
        self.commit(cp, res, |_| false).await
    }

    async fn _link_end(
        &mut self,
        online: Online,
        signed_psbt: String,
    ) -> Result<OperationResult, Error> {
        info!(self.logger, "Linking (end)...");
        self.check_online(online)?;

        let (res, transfer_info_map) = self
            ._end_without_recipient(signed_psbt, TypeOfTransition::Link)
            .await?;

        // the link transition assigns nothing, so no consignment of a later operation carries
        // it: the link is known only to this wallet, which records it once broadcast
        for (asset_id, transfer_info) in transfer_info_map {
            if let Some(linked_to_contract) = transfer_info.linked_to_contract {
                let mut asset: DbAssetActMod = self.database.check_asset_exists(asset_id)?.into();
                asset.linked_to_contract = ActiveValue::Set(Some(linked_to_contract.to_string()));
                self.database.update_asset(&mut asset)?;
            }
        }

        self.update_backup_info(false)?;

        info!(self.logger, "Link (end) completed");
        Ok(res)
    }

    /// The outgoing batch transfer of `txid`, if any. Fail with [`Error::CannotEndTransfer`] if
    /// it is no longer initiated.
    fn _check_end_initiated(&self, txid: &str) -> Result<Option<DbBatchTransfer>, Error> {
        let batch_transfer = self._get_outgoing_batch_transfer(txid)?;
        if batch_transfer
            .as_ref()
            .is_some_and(|bt| !bt.status.initiated())
        {
            return Err(Error::CannotEndTransfer {
                txid: txid.to_string(),
            });
        }
        Ok(batch_transfer)
    }

    /// The mint the artifacts of an outgoing mint carry: what its lock has to match.
    fn _sent_mint(&self, artifacts: &TransferArtifacts) -> Result<ReceivedMint, Error> {
        let transfer_info = artifacts
            .asset_infos
            .values()
            .find(|t| t.main_transition == TypeOfTransition::Mint)
            .ok_or(Error::Internal {
                details: s!("not a mint transfer"),
            })?;
        let before_block = transfer_info.before_block.ok_or(Error::Internal {
            details: s!("mint transfer is missing the external chain block"),
        })?;
        let contract_id = transfer_info.asset_info.contract_id;
        let fascia = fascia_from_bytes(artifacts.fascia.clone().ok_or(Error::Internal {
            details: s!("missing fascia in transfer artifacts"),
        })?)?;
        let opid = mint_opid(&fascia, contract_id).ok_or(Error::Internal {
            details: s!("mint transition missing from fascia"),
        })?;
        let BridgeLocation::Evm(EvmContract { chain_id, address }) = self
            .rgb_runtime()?
            .contract_wrapper::<BridgedFungibleAsset>(contract_id)?
            .bridge_location();
        Ok(ReceivedMint {
            opid: opid.to_string(),
            lock_id: LockId::with(opid, fascia.witness_id()).to_string(),
            amount: transfer_info
                .recipients
                .iter()
                .map(|r| r.assignment.main_amount())
                .sum(),
            before_block,
            evm_chain_id: chain_id,
            bridge_contract: address.to_string(),
        })
    }

    /// Check that the bridge records a finalized lock for `mint`, included before the block the
    /// mint commits to. Give [`Error::MintLockNotFound`] if there is none yet and
    /// [`Error::MintLockExpired`] if there never will be. Return the EVM client and the bridge
    /// address.
    async fn _check_mint_lock(
        &self,
        mint: &ReceivedMint,
    ) -> Result<(EvmClient, EvmAddress), Error> {
        let evm_client = self
            ._evm_client(mint.evm_chain_id)
            .ok_or(Error::NoEvmRpcUrl {
                chain_id: mint.evm_chain_id,
            })?;
        let address = EvmAddress::from_str(&mint.bridge_contract).map_err(|e| Error::Internal {
            details: format!("invalid bridge contract address: {e}"),
        })?;
        let lock_id = LockId::from_str(&mint.lock_id).map_err(|e| Error::Internal {
            details: format!("invalid lock ID: {e}"),
        })?;
        let finalized_block = evm_client.finalized_block_number().await?;
        match evm_client
            .mint_lock_status(
                &address,
                &lock_id,
                mint.amount,
                mint.before_block,
                finalized_block,
            )
            .await?
        {
            MintLockStatus::Confirmed => Ok((evm_client, address)),
            MintLockStatus::Pending => Err(Error::MintLockNotFound {
                opid: mint.opid.clone(),
            }),
            MintLockStatus::Expired => Err(Error::MintLockExpired {
                opid: mint.opid.clone(),
                before_block: mint.before_block,
            }),
        }
    }

    /// Set the known circulating supply of the BFA asset `asset_id` to the amount the bridge at
    /// `contract` holds locked (see [`EvmClient::circulating_supply`]). The supply is only
    /// informative: a failure to read it is logged.
    async fn _update_bfa_known_circulating_supply(
        &self,
        evm_client: &EvmClient,
        contract: &EvmAddress,
        asset_id: String,
    ) -> Result<(), Error> {
        let supply = match evm_client.circulating_supply(contract).await {
            Ok(Some(supply)) => supply,
            Ok(None) => {
                debug!(
                    self.logger,
                    "The bridge does not count the circulating supply"
                );
                return Ok(());
            }
            Err(e) => {
                warn!(
                    self.logger,
                    "Cannot read the circulating supply of the bridge: {e}"
                );
                return Ok(());
            }
        };
        let mut updated_asset: DbAssetActMod = self.database.check_asset_exists(asset_id)?.into();
        updated_asset.known_circulating_supply = ActiveValue::Set(Some(supply.to_string()));
        self.database.update_asset(&mut updated_asset)?;
        Ok(())
    }

    /// Fail a sent mint, not ended yet, if its lock has expired. Return whether it was failed.
    async fn _fail_expired_mint(
        &mut self,
        batch_transfer: &DbBatchTransfer,
    ) -> Result<bool, Error> {
        let txid = batch_transfer
            .txid
            .as_ref()
            .expect("a pending mint has a TXID");
        let artifacts = self.transfer_artifacts.get(txid).ok_or(Error::Internal {
            details: s!("missing transfer artifacts of a pending mint"),
        })?;
        let mint = self._sent_mint(artifacts)?;
        match self._check_mint_lock(&mint).await {
            Err(Error::MintLockExpired { .. }) => {
                info!(self.logger, "Mint lock expired, failing the transfer");
                self._fail_batch_transfer(batch_transfer)?;
                Ok(true)
            }
            // a confirmed lock completes the mint at mint_end, a pending one may still
            Ok(_) | Err(Error::MintLockNotFound { .. }) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Whether the batch transfer is an outgoing mint that has not reached `mint_end` yet.
    fn _is_pending_mint(batch_transfer: &DbBatchTransfer, db_data: &DbData) -> bool {
        batch_transfer.status == TransferStatus::Initiated
            && batch_transfer.txid.is_some()
            && db_data.asset_transfers.iter().any(|at| {
                at.batch_transfer_idx == batch_transfer.idx
                    && at.transition_type == Some(TypeOfTransition::Mint)
            })
    }

    /// Whether the batch transfer is a mint: a sent one before `mint_end`, or a received one
    /// that the wallet has checked. `fail_transfers` never fails a mint because of its expiration.
    fn _is_mint(&self, batch_transfer: &DbBatchTransfer, db_data: &DbData) -> Result<bool, Error> {
        if !batch_transfer.incoming(&db_data.asset_transfers, &db_data.transfers)? {
            return Ok(Self::_is_pending_mint(batch_transfer, db_data));
        }
        let (_, transfer) = self.database.get_incoming_transfer(
            &batch_transfer.get_transfers(&db_data.asset_transfers, &db_data.transfers)?,
        )?;
        Ok(transfer.recipient_id.is_some()
            && self
                .received_mints
                .contains_key(&self.get_receive_dir(&transfer)))
    }

    /// Begin a BFA mint: spend one mint right to mint `recipient`'s amount, backed by a lock of
    /// tokens on the external chain.
    ///
    /// The consignment is posted before the PSBT is signed, so the recipient can check the mint
    /// before the lock is made. The last mint right of the wallet is never spent.
    ///
    /// The lock has to be included before `before_block`. A lock at or after it never confirms the
    /// mint. The block must be at least [`EvmChain::min_mint_lock_blocks`] and at most
    /// [`EvmChain::max_mint_lock_blocks`] after the latest block, and leave a block for the lock.
    /// Else [`Error::InvalidBeforeBlock`] is returned.
    ///
    /// `before_block` is the only expiration of the mint. The `recipient` must have none, else
    /// [`Error::InvalidRecipientData`] is returned. The mint expires once its lock can no longer
    /// be included before `before_block`, as of the latest finalized block.
    ///
    /// Complete the mint with [`mint_end`](Wallet::mint_end) once the lock is finalized.
    #[allow(clippy::too_many_arguments)]
    pub async fn mint_begin(
        &mut self,
        online: Online,
        asset_id: String,
        recipient: Recipient,
        before_block: u64,
        fee_rate: u64,
        min_confirmations: u8,
        sender_transport_endpoint: String,
    ) -> Result<MintBeginResult, Error> {
        let cp = self.checkpoint("mint_begin");
        let res = self
            ._mint_begin(
                online,
                asset_id,
                recipient,
                before_block,
                fee_rate,
                min_confirmations,
                sender_transport_endpoint,
            )
            .await;
        self.commit(cp, res, |_| false).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn _mint_begin(
        &mut self,
        online: Online,
        asset_id: String,
        recipient: Recipient,
        before_block: u64,
        fee_rate: u64,
        min_confirmations: u8,
        sender_transport_endpoint: String,
    ) -> Result<MintBeginResult, Error> {
        info!(self.logger, "Minting (begin) to: {:?}...", recipient);
        self.check_online(online)?;

        let asset = self.database.check_asset_exists(asset_id.clone())?;
        let schema = asset.schema;
        self.check_schema_support(&schema)?;
        if schema != AssetSchema::Bfa {
            return Err(Error::UnsupportedMint {
                asset_schema: schema,
            });
        }
        match recipient.assignment {
            Assignment::Fungible(_) => {}
            _ => return Err(Error::InvalidAssignment),
        }
        let operation_sk = crate::encryption::gen_ed25519();

        let (fee_rate_checked, unspents, input_unspents, mut runtime) =
            self._get_transfer_begin_data(fee_rate)?;

        // refuse to spend the last mint right, so the wallet can still mint
        let mint_rights = input_unspents
            .iter()
            .flat_map(|u| &u.rgb_allocations)
            .filter(|a| {
                a.asset_id.as_ref() == Some(&asset_id)
                    && a.status.settled()
                    && a.assignment == Assignment::MintRight
            })
            .count();
        if mint_rights == 1 {
            return Err(Error::LastMintRight);
        }

        let assignments_needed = AssignmentsCollection {
            mint: 1,
            ..Default::default()
        };
        let asset_spend = self._select_rgb_inputs(
            asset_id.clone(),
            &assignments_needed,
            input_unspents.clone(),
            &mut SelectedInputs::default(),
            Self::max_input_allocations(&TypeOfTransition::Mint),
        )?;

        // a mint recipient always uses a proxy
        if recipient.transport_endpoints.is_empty() {
            return Err(Error::InvalidTransportEndpoints {
                details: s!("no valid transport endpoints"),
            });
        }
        let now_ts = now().unix_timestamp();
        let mut witness_recipients: Vec<(ScriptBuf, u64)> = vec![];
        let mut local_recipient = self._parse_recipient(
            &recipient,
            schema,
            self.bitcoin_network().into(),
            &operation_sk,
            now_ts,
            &mut witness_recipients,
            &mut 1,
            true,
        )?;
        Self::check_recipients_transport_endpoints(std::iter::once(&mut local_recipient)).await?;

        // the lock can only be included after the latest block: refuse a block that leaves no
        // block for it, or one closer or further than configured. This block is the only
        // expiration of the mint
        let contract_id = ContractId::from_str(&asset_id).expect("invalid contract ID");
        let BridgeLocation::Evm(EvmContract { chain_id, .. }) = runtime
            .contract_wrapper::<BridgedFungibleAsset>(contract_id)?
            .bridge_location();
        let EvmChain {
            rpc_url,
            min_mint_lock_blocks,
            max_mint_lock_blocks,
        } = self
            ._evm_chain(chain_id)
            .ok_or(Error::NoEvmRpcUrl { chain_id })?
            .clone();
        let evm_client = EvmClient::new(&rpc_url);
        let latest_block = evm_client.block_number().await?;
        if before_block <= latest_block.saturating_add(1) {
            return Err(Error::InvalidBeforeBlock {
                details: format!(
                    "the lock cannot be included before block {before_block}, the latest \
                     external chain block being {latest_block}"
                ),
            });
        }
        if before_block < latest_block.saturating_add(min_mint_lock_blocks) {
            return Err(Error::InvalidBeforeBlock {
                details: format!(
                    "block {before_block} is less than {min_mint_lock_blocks} blocks after the \
                     latest external chain block {latest_block}"
                ),
            });
        }
        if before_block > latest_block.saturating_add(max_mint_lock_blocks) {
            return Err(Error::InvalidBeforeBlock {
                details: format!(
                    "block {before_block} is more than {max_mint_lock_blocks} blocks after the \
                     latest external chain block {latest_block}"
                ),
            });
        }

        let transfer_info = InfoAssetTransfer {
            asset_info: AssetInfo {
                contract_id,
                schema: asset.schema,
            },
            recipients: vec![local_recipient],
            asset_spend,
            original_assignments_needed: assignments_needed.clone(),
            assignments_needed,
            assignments_spent: HashMap::new(),
            main_transition: TypeOfTransition::Mint,
            burn_reason: None,
            before_block: Some(before_block),
            linked_to_contract: None,
            beneficiaries_witness: vec![],
            beneficiaries_blinded: vec![],
            change_destinations: vec![],
        };
        let begin_data = self
            ._prepare_single_asset_psbt(
                transfer_info,
                unspents,
                &input_unspents,
                &witness_recipients,
                fee_rate_checked,
                min_confirmations,
                Some(operation_sk.to_bytes().to_vec()),
                Some(sender_transport_endpoint.clone()),
                &mut runtime,
                false,
            )
            .await?;
        let txid = Psbt::from_str(&begin_data.psbt)?
            .unsigned_tx
            .compute_txid()
            .to_string();
        let fascia = fascia_from_bytes(begin_data.fascia.clone())?;
        let asset_infos = self.transfer_artifacts[&txid].asset_infos.clone();
        let built = self
            ._consignments_from_fascia(&mut runtime, &fascia, &asset_infos)
            .await?;
        self.transfer_artifacts
            .get_mut(&txid)
            .expect("prepared above")
            .consignment_bytes = built.into();
        drop(runtime);

        let artifacts = &self.transfer_artifacts[&txid];
        let mut asset_infos = artifacts.asset_infos.clone();
        let consignment = artifacts.consignment_bytes.borrow()[&asset_id].clone();
        let consignment_hash = hex::encode(sha256_digest(&consignment));
        let sender_pubkey_hex = hex::encode(operation_sk.verifying_key().to_bytes());

        // post the consignment now, so the recipient can check the mint before the lock. No ACK
        // follows, as the TX is signed only after the lock
        let post_result = self
            .post_transfer_data(
                &mut asset_infos
                    .get_mut(&asset_id)
                    .expect("saved by _prepare_transfer_psbt_wasm")
                    .recipients,
                &consignment,
                &asset_id,
                &operation_sk,
                &sender_pubkey_hex,
                Some(&sender_transport_endpoint),
                &consignment_hash,
                false,
                // the TX is not signed yet, so delivery does not let a recipient complete the mint
                &mut false,
            )
            .await;
        post_result?;
        self.transfer_artifacts
            .get_mut(&txid)
            .expect("artifacts read above")
            .asset_infos = asset_infos;
        let batch_transfer_idx = begin_data
            .batch_transfer_idx
            .expect("a mint begin saves its transfers");
        self.update_backup_info(false)?;

        let opid = mint_opid(&fascia_from_bytes(begin_data.fascia.clone())?, contract_id).ok_or(
            Error::Internal {
                details: s!("mint transition missing from fascia"),
            },
        )?;
        info!(self.logger, "Mint (begin) completed");
        Ok(MintBeginResult {
            psbt: begin_data.psbt,
            batch_transfer_idx,
            details: MintDetails {
                fascia: begin_data.fascia,
                min_confirmations,
                entropy: begin_data.entropy,
                opid: opid.to_string(),
            },
        })
    }

    /// Complete the mint operation by broadcasting the provided PSBT and saving the transfer.
    ///
    /// The provided PSBT, prepared with the [`mint_begin`](Wallet::mint_begin) function, needs to
    /// have already been signed. The bridge must record a finalized lock for the mint, included
    /// before the block the mint commits to (see [`mint_begin`](Wallet::mint_begin)). Else
    /// [`Error::MintLockNotFound`] is returned, or [`Error::MintLockExpired`] if there never will
    /// be one. An expired mint is failed, which releases its inputs, before the error is returned.
    ///
    /// Once the lock is confirmed, the known circulating supply of the asset (see
    /// [`AssetBFA::known_circulating_supply`](crate::wallet::AssetBFA::known_circulating_supply))
    /// is updated to the one accounted by the bridge contract, if it can be read.
    ///
    /// This doesn't require the wallet to have private keys.
    pub async fn mint_end(
        &mut self,
        online: Online,
        signed_psbt: String,
    ) -> Result<OperationResult, Error> {
        let cp = self.checkpoint("mint_end");
        let res = self._mint_end(online, signed_psbt).await;
        self.commit(cp, res, |e| matches!(e, Error::MintLockExpired { .. }))
            .await
    }

    async fn _mint_end(
        &mut self,
        online: Online,
        signed_psbt: String,
    ) -> Result<OperationResult, Error> {
        info!(self.logger, "Minting (end)...");
        self.check_online(online)?;

        let psbt = Psbt::from_str(&signed_psbt)?;
        let unsigned = psbt.unsigned_tx.compute_txid().to_string();
        self._check_end_initiated(&unsigned)?;
        let tx = psbt.extract_tx().map_err(InternalError::from)?;
        let txid = tx.compute_txid().to_string();
        let artifacts = self
            .transfer_artifacts
            .get(&txid)
            .ok_or(Error::UnknownTransfer { txid: txid.clone() })?;
        if !artifacts.is_operation(|t| *t == TypeOfTransition::Mint) {
            return Err(Error::WrongOperation { txid });
        }
        let batch_transfer = self._get_outgoing_batch_transfer(&txid)?;
        let asset_infos = artifacts.asset_infos.clone();
        let batch_info = artifacts.batch_info.clone().ok_or(Error::Internal {
            details: s!("missing batch info in transfer artifacts"),
        })?;
        let entropy = batch_info.entropy;
        let consignment_bytes = artifacts.consignment_bytes.clone();
        let fascia = artifacts.fascia()?;
        let mint = self._sent_mint(artifacts)?;
        let asset_id = artifacts
            .asset_infos
            .iter()
            .find(|(_, t)| t.main_transition == TypeOfTransition::Mint)
            .map(|(asset_id, _)| asset_id.clone())
            .expect("a mint transfer");
        let consignment_hash = hex::encode(sha256_digest(&consignment_bytes.borrow()[&asset_id]));

        let (evm_client, address) = match self._check_mint_lock(&mint).await {
            Ok(checked) => checked,
            Err(e @ Error::MintLockExpired { .. }) => {
                if let Some(batch_transfer) = &batch_transfer {
                    self._fail_batch_transfer(batch_transfer)?;
                    self.update_backup_info(false)?;
                }
                return Err(e);
            }
            Err(e) => return Err(e),
        };
        self._update_bfa_known_circulating_supply(&evm_client, &address, asset_id.clone())
            .await?;

        // Save before broadcast: the outputs are then the wallet's own.
        let batch_transfer_idx = self
            ._update_or_save_transfers(
                txid.clone(),
                &asset_infos,
                &batch_info,
                TransferStatus::WaitingConfirmations,
                &HashMap::from([(asset_id, consignment_hash)]),
                &[],
                false,
            )
            .await?;
        let mut runtime = self.rgb_runtime()?;
        let tx = self._broadcast_signed_tx(tx).await?;
        runtime.consume_fascia(fascia, None)?;
        drop(runtime);

        self.transfer_artifacts.insert(
            txid.clone(),
            TransferArtifacts {
                signed_tx: Some(bdk_wallet::bitcoin::consensus::encode::serialize(&tx)),
                consignment_bytes,
                ..Default::default()
            },
        );
        self.update_backup_info(false)?;

        info!(self.logger, "Mint (end) completed");
        Ok(OperationResult {
            txid,
            batch_transfer_idx,
            entropy,
        })
    }

    /// Begin a BFA mint of `amount` on one new UTXO, with one mint right as input, for tests only.
    ///
    /// Return the unsigned PSBT and the mint opid. Complete it with `inflate_end`.
    #[cfg(all(test, target_arch = "wasm32"))]
    pub(crate) async fn test_mint_begin(
        &mut self,
        online: Online,
        asset_id: String,
        amount: u64,
        before_block: u64,
    ) -> Result<(String, OpId), Error> {
        let asset = self.database.check_asset_exists(asset_id.clone())?;
        self.check_online(online)?;
        let (fee_rate_checked, unspents, input_unspents, mut runtime) =
            self._get_transfer_begin_data(1)?;
        let assignments_needed = AssignmentsCollection {
            mint: 1,
            ..Default::default()
        };
        let asset_spend = self._select_rgb_inputs(
            asset_id.clone(),
            &assignments_needed,
            input_unspents.clone(),
            &mut SelectedInputs::default(),
            Self::max_input_allocations(&TypeOfTransition::Mint),
        )?;
        let network: ChainNet = self.bitcoin_network().into();
        let script_pubkey = self
            ._get_new_address(KeychainKind::External)?
            .script_pubkey();
        let beneficiary = beneficiary_from_script_buf(script_pubkey.clone());
        let witness_recipients: Vec<(ScriptBuf, u64)> = vec![(script_pubkey, 1000)];
        let local_recipients = vec![LocalRecipient {
            recipient_id: XChainNet::with(network, beneficiary).to_string(),
            local_recipient_data: LocalRecipientData::Witness(LocalWitnessData {
                amount_sat: 1000,
                blinding: None,
                vout: 1,
            }),
            assignment: Assignment::Fungible(amount),
            transport_endpoints: vec![],
            public_key: vec![],
            encryption: Encryption::Required,
            invoice_expiration: None,
        }];
        let contract_id = ContractId::from_str(&asset_id).expect("invalid contract ID");
        let transfer_info = InfoAssetTransfer {
            asset_info: AssetInfo {
                contract_id,
                schema: asset.schema,
            },
            recipients: local_recipients,
            asset_spend,
            original_assignments_needed: assignments_needed.clone(),
            assignments_needed,
            assignments_spent: HashMap::new(),
            main_transition: TypeOfTransition::Mint,
            burn_reason: None,
            before_block: Some(before_block),
            linked_to_contract: None,
            beneficiaries_witness: vec![],
            beneficiaries_blinded: vec![],
            change_destinations: vec![],
        };
        let mut transfer_info_map = BTreeMap::from([(asset_id, transfer_info)]);
        let PrepareTransferPsbtResult::Success(begin_data) = self
            ._prepare_transfer_psbt_wasm(
                &mut transfer_info_map,
                false,
                unspents,
                &input_unspents,
                &witness_recipients,
                fee_rate_checked,
                1,
                None,
                None,
                None,
                None,
                &mut runtime,
                &mut HashSet::new(),
                &mut RejectLists::new(),
                true,
            )
            .await?
        else {
            unreachable!("a mint has no retry")
        };
        let opid = mint_opid(&fascia_from_bytes(begin_data.fascia.clone())?, contract_id)
            .expect("a mint has a mint transition");
        let psbt_string = begin_data.psbt;
        Ok((psbt_string, opid))
    }

    /// List vanilla (non-colored) unspent outputs.
    pub async fn list_unspents_vanilla(
        &mut self,
        online: Online,
        min_confirmations: u8,
        skip_sync: bool,
    ) -> Result<Vec<LocalOutput>, Error> {
        info!(self.logger, "Listing unspents vanilla...");

        if !skip_sync {
            self.check_online(online)?;
            let cp = self.checkpoint("list_unspents_vanilla");
            let res = self.fast_sync(false).await;
            self.commit(cp, res, |_| false).await?;
        }

        let all_unspents: Vec<LocalOutput> = self.internal_unspents().collect();

        let res = if min_confirmations > 0 {
            let mut filtered = Vec::new();
            for u in all_unspents {
                let confirmations = self
                    .online_data
                    .as_ref()
                    .ok_or(Error::Offline)?
                    .indexer
                    .get_tx_confirmations(&u.outpoint.txid.to_string())
                    .await?;
                if let Some(confs) = confirmations
                    && confs >= min_confirmations as u64
                {
                    filtered.push(u);
                }
            }
            filtered
        } else {
            all_unspents
        };

        info!(self.logger, "List unspents vanilla completed");
        Ok(res)
    }
}

fn add_inflation(known_circulating_supply: &str, inflation: u64) -> u64 {
    known_circulating_supply
        .parse::<u64>()
        .expect("DB should contain a valid known circulating supply")
        .checked_add(inflation)
        .expect("known circulating supply plus inflation cannot exceed u64::MAX")
}

// The tip list of an esplora that has only the regtest genesis block.
#[cfg(test)]
const REGTEST_GENESIS_INFO: &[u8] = br#"[{"id":"0f9188f13cb7b2c71f2a335e3a4fc328bf5beb436012afca590b1a11466e2206","height":0,"version":1,"timestamp":1296688602,"tx_count":1,"size":285,"weight":1140,"merkle_root":"4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b","previousblockhash":null,"mediantime":1296688602,"nonce":2,"bits":545259519,"difficulty":0}]"#;

// The regtest genesis hash.
#[cfg(test)]
const GENESIS_HASH: &[u8] = b"0f9188f13cb7b2c71f2a335e3a4fc328bf5beb436012afca590b1a11466e2206";

// Serve an esplora: `route` maps a request path to a status line and a body.
#[cfg(test)]
pub(crate) fn fake_esplora(
    route: impl Fn(&str) -> (&'static str, Vec<u8>) + Send + 'static,
) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut buf = [0u8; 1024];
            let n = std::io::Read::read(&mut stream, &mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let (code, body) = route(req.split_whitespace().nth(1).unwrap_or_default());
            let head = format!(
                "HTTP/1.1 {code}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = std::io::Write::write_all(&mut stream, &[head.as_bytes(), &body].concat());
        }
    });
    url
}

#[cfg(test)]
mod go_online_tests {
    use super::*;
    use crate::wallet::offline::test_wallet::make_test_wallet;

    const INDEXER_URL: &str = "http://127.0.0.1:1";
    const PROXY_ENDPOINT: &str = "rpc://127.0.0.1:3000/json-rpc";
    const PROXY_URL: &str = "http://127.0.0.1:3000/json-rpc";

    pub(super) fn options(url: &str, keys: &[(&str, &str)]) -> OnlineOptions {
        OnlineOptions {
            indexer_config: IndexerConfig::Esplora {
                url: url.to_string(),
            },
            skip_consistency_check: true,
            failed_witness_receive_grace_secs: 604_800,
            proxy_auth_keys: keys
                .iter()
                .map(|(e, k)| (e.to_string(), k.to_string()))
                .collect(),
            evm_chains: HashMap::new(),
            vanilla_sync_lookback: 20,
        }
    }

    #[test]
    fn debug_hides_proxy_auth_keys() {
        let seed = "11".repeat(32);
        let opts = options(INDEXER_URL, &[(PROXY_ENDPOINT, &seed)]);
        assert!(!format!("{opts:?}").contains(&seed));
    }

    fn go_online(wallet: &mut Wallet, options: OnlineOptions) -> Result<Online, Error> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(wallet.go_online(options))
    }

    fn stored_keys(wallet: &Wallet) -> HashMap<String, [u8; 32]> {
        wallet.online_data.as_ref().unwrap().proxy_auth_keys.clone()
    }

    fn stored_grace(wallet: &Wallet) -> u32 {
        wallet
            .online_data
            .as_ref()
            .unwrap()
            .failed_witness_receive_grace_secs
    }

    #[test]
    fn go_online_replaces_proxy_auth_keys() {
        let mut wallet = make_test_wallet();
        wallet.online_data = Some(OnlineData::for_test(INDEXER_URL));
        let online = Online { id: 1 };
        let seed1 = "11".repeat(32);
        let seed2 = "22".repeat(32);

        let res = go_online(
            &mut wallet,
            options(INDEXER_URL, &[(PROXY_ENDPOINT, &seed1)]),
        );
        assert_eq!(res, Ok(online.clone()));
        assert_eq!(
            stored_keys(&wallet),
            HashMap::from([(PROXY_URL.to_string(), [0x11; 32])])
        );

        let res = go_online(
            &mut wallet,
            options(INDEXER_URL, &[(PROXY_ENDPOINT, &seed2)]),
        );
        assert_eq!(res, Ok(online.clone()));
        assert_eq!(
            stored_keys(&wallet),
            HashMap::from([(PROXY_URL.to_string(), [0x22; 32])])
        );

        let res = go_online(
            &mut wallet,
            OnlineOptions {
                failed_witness_receive_grace_secs: 0,
                vanilla_sync_lookback: 7,
                ..options(INDEXER_URL, &[])
            },
        );
        assert_eq!(res, Ok(online));
        assert!(stored_keys(&wallet).is_empty());
        assert_eq!(stored_grace(&wallet), 0);
        assert_eq!(wallet.vanilla_sync_lookback(), 7);
    }

    #[test]
    fn new_indexer_invalidates_old_online() {
        // both wallets start from the same last ID
        let (mut a, mut b) = (make_test_wallet(), make_test_wallet());
        for wallet in [&mut a, &mut b] {
            wallet.online_data = Some(OnlineData {
                id: u64::MAX - 1,
                ..OnlineData::for_test(INDEXER_URL)
            });
        }
        let old = Online { id: u64::MAX - 1 };
        // the regtest genesis hash, so the network check passes
        let url = fake_esplora(|_: &str| {
            (
                "200 OK",
                b"0f9188f13cb7b2c71f2a335e3a4fc328bf5beb436012afca590b1a11466e2206".to_vec(),
            )
        });
        let new_a = go_online(&mut a, options(&url, &[])).unwrap();
        let new_b = go_online(&mut b, options(&url, &[])).unwrap();
        assert_eq!(a.check_online(old), Err(Error::CannotChangeOnline));
        assert_eq!(a.check_online(new_b), Err(Error::CannotChangeOnline));
        assert_eq!(b.check_online(new_a), Err(Error::CannotChangeOnline));
        assert!(a.check_online(new_a).is_ok());
        assert_eq!(go_online(&mut a, options(&url, &[])), Ok(new_a));
    }

    #[test]
    fn go_online_checks_db_assets_in_stock() {
        use crate::database::memory_db::{ActiveValue, DbAssetActMod};

        let mut wallet = make_test_wallet();
        wallet
            .database
            .set_asset(DbAssetActMod {
                id: ActiveValue::Set(ContractId::copy_from_slice([9; 32]).unwrap().to_string()),
                schema: ActiveValue::Set(AssetSchema::Nia),
                ..Default::default()
            })
            .unwrap();
        // the regtest genesis hash, so the network check passes
        let url = fake_esplora(|_: &str| {
            (
                "200 OK",
                b"0f9188f13cb7b2c71f2a335e3a4fc328bf5beb436012afca590b1a11466e2206".to_vec(),
            )
        });
        let checked = OnlineOptions {
            skip_consistency_check: false,
            ..options(&url, &[])
        };
        let err = Error::Inconsistency {
            details: s!("DB assets do not match with ones stored in RGB"),
        };
        assert_eq!(go_online(&mut wallet, checked.clone()), Err(err.clone()));
        assert_eq!(go_online(&mut wallet, checked), Err(err));
        assert!(go_online(&mut wallet, options(&url, &[])).is_ok());
    }

    #[test]
    fn go_online_detects_missing_media() {
        use crate::database::memory_db::{ActiveValue, DbMediaActMod};

        let mut wallet = make_test_wallet();
        let digest = hex::encode(sha256_digest(b"media"));
        wallet
            .database
            .set_media(DbMediaActMod {
                digest: ActiveValue::Set(digest.clone()),
                mime: ActiveValue::Set(s!("text/plain")),
                ..Default::default()
            })
            .unwrap();
        wallet.media.borrow_mut().insert(digest, b"media".to_vec());
        let url = fake_esplora(|path: &str| match path {
            "/blocks" => ("200 OK", REGTEST_GENESIS_INFO.to_vec()),
            p if p.starts_with("/scripthash/") => ("200 OK", b"[]".to_vec()),
            _ => (
                "200 OK",
                b"0f9188f13cb7b2c71f2a335e3a4fc328bf5beb436012afca590b1a11466e2206".to_vec(),
            ),
        });
        let checked = OnlineOptions {
            skip_consistency_check: false,
            ..options(&url, &[])
        };
        let res = go_online(&mut wallet, checked.clone());
        assert!(res.is_ok(), "{res:?}");

        wallet.media.get_mut().clear();
        let err = Error::Inconsistency {
            details: s!("DB media do not match with the ones stored in media directory"),
        };
        assert_eq!(go_online(&mut wallet, checked.clone()), Err(err.clone()));
        assert_eq!(go_online(&mut wallet, checked), Err(err));
    }

    #[test]
    fn abort_stops_the_genesis_request_in_flight() {
        let mut wallet = make_test_wallet();
        let c = Arc::new(crate::AbortController::new());
        let fire = c.clone();
        let url = fake_esplora(move |_: &str| {
            fire.abort();
            std::thread::sleep(Duration::from_secs(5));
            ("200 OK", GENESIS_HASH.to_vec())
        });
        let start = std::time::Instant::now();
        let res = block_on(wallet.with_abort(Some(c.signal()), async |w| {
            w.go_online(options(&url, &[])).await
        }));
        assert_eq!(res, Err(Error::Aborted));
        assert!(start.elapsed() < Duration::from_secs(3));
        assert!(wallet.online_data.is_none());

        let url = fake_esplora(|_: &str| ("200 OK", GENESIS_HASH.to_vec()));
        assert!(go_online(&mut wallet, options(&url, &[])).is_ok());
    }

    #[test]
    fn abort_in_the_consistency_scan_restores_state() {
        use crate::wallet::offline::test_wallet::state;
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

        let mut wallet = make_test_wallet();
        let c = Arc::new(crate::AbortController::new());
        let fire = c.clone();
        let scans = AtomicUsize::new(0);
        let url = fake_esplora(move |path: &str| match path {
            "/blocks" => ("200 OK", REGTEST_GENESIS_INFO.to_vec()),
            p if p.starts_with("/scripthash/") => {
                if scans.fetch_add(1, SeqCst) == 3 {
                    fire.abort();
                }
                ("200 OK", b"[]".to_vec())
            }
            _ => ("200 OK", GENESIS_HASH.to_vec()),
        });
        let checked = OnlineOptions {
            skip_consistency_check: false,
            ..options(&url, &[])
        };
        let before = state(&wallet);
        let res = block_on(wallet.with_abort(Some(c.signal()), async |w| {
            w.go_online(checked.clone()).await
        }));
        assert_eq!(res, Err(Error::Aborted));
        assert_eq!(state(&wallet), before);
        let res = go_online(&mut wallet, checked);
        assert!(res.is_ok(), "{res:?}");
    }

    #[test]
    fn go_online_stores_proxy_auth_keys() {
        let mut wallet = make_test_wallet();
        // the regtest genesis hash, so the network check passes
        let block_hash = |_: &str| {
            (
                "200 OK",
                b"0f9188f13cb7b2c71f2a335e3a4fc328bf5beb436012afca590b1a11466e2206".to_vec(),
            )
        };
        let url = fake_esplora(block_hash);
        let other_url = fake_esplora(block_hash);
        let seed1 = "11".repeat(32);
        let seed2 = "22".repeat(32);

        let res = go_online(
            &mut wallet,
            OnlineOptions {
                failed_witness_receive_grace_secs: 3600,
                ..options(&url, &[(PROXY_ENDPOINT, &seed1)])
            },
        );
        assert!(res.is_ok());
        assert_eq!(
            stored_keys(&wallet),
            HashMap::from([(PROXY_URL.to_string(), [0x11; 32])])
        );
        assert_eq!(stored_grace(&wallet), 3600);

        let res = go_online(
            &mut wallet,
            OnlineOptions {
                failed_witness_receive_grace_secs: 7200,
                ..options(&other_url, &[(PROXY_ENDPOINT, &seed2)])
            },
        );
        assert!(res.is_ok());
        assert_eq!(
            stored_keys(&wallet),
            HashMap::from([(PROXY_URL.to_string(), [0x22; 32])])
        );
        assert_eq!(stored_grace(&wallet), 7200);
    }

    #[test]
    fn go_online_rejects_invalid_proxy_auth_keys() {
        let mut wallet = make_test_wallet();
        let seed1 = "11".repeat(32);
        // go_online checks the EVM chains after the proxy keys and the indexer
        wallet.wallet_data.supported_schemas = vec![AssetSchema::Nia, AssetSchema::Bfa];
        let bad_evm = |url: &str, keys: &[(&str, &str)]| OnlineOptions {
            evm_chains: HashMap::from([(
                31337,
                EvmChain {
                    rpc_url: s!("http://127.0.0.1:9"),
                    min_mint_lock_blocks: 11,
                    max_mint_lock_blocks: 10,
                },
            )]),
            ..options(url, keys)
        };

        let res = go_online(
            &mut wallet,
            options(INDEXER_URL, &[("127.0.0.1:3000/json-rpc", &seed1)]),
        );
        assert!(matches!(res, Err(Error::InvalidTransportEndpoint { .. })));
        let res = go_online(
            &mut wallet,
            options(INDEXER_URL, &[("ws://127.0.0.1:3000/json-rpc", &seed1)]),
        );
        assert_eq!(res, Err(Error::UnsupportedTransportType));
        for seed in ["not hex", &seed1[..62], &format!("{seed1}00")] {
            let res = go_online(&mut wallet, bad_evm(INDEXER_URL, &[(PROXY_ENDPOINT, seed)]));
            assert!(matches!(res, Err(Error::InvalidProxyAuthKey { .. })));
        }
        let res = go_online(&mut wallet, bad_evm(INDEXER_URL, &[]));
        assert!(matches!(res, Err(Error::InvalidIndexer { .. })), "{res:?}");
        assert!(wallet.online_data.is_none());

        wallet.online_data = Some(OnlineData::for_test(INDEXER_URL));
        let res = go_online(
            &mut wallet,
            options(INDEXER_URL, &[(PROXY_ENDPOINT, &seed1)]),
        );
        assert!(res.is_ok());
        let keys = HashMap::from([(PROXY_URL.to_string(), [0x11; 32])]);
        for url in [INDEXER_URL, "http://127.0.0.1:2"] {
            let res = go_online(&mut wallet, bad_evm(url, &[(PROXY_ENDPOINT, "not hex")]));
            assert!(matches!(res, Err(Error::InvalidProxyAuthKey { .. })));
            let online_data = wallet.online_data.as_ref().unwrap();
            assert_eq!(online_data.id, 1);
            assert_eq!(online_data.indexer_config.url(), INDEXER_URL);
            assert_eq!(online_data.proxy_auth_keys, keys);
        }
    }

    fn regtest_esplora() -> String {
        fake_esplora(|_| {
            (
                "200 OK",
                b"0f9188f13cb7b2c71f2a335e3a4fc328bf5beb436012afca590b1a11466e2206".to_vec(),
            )
        })
    }

    #[test]
    fn check_indexer_url_success() {
        let url = regtest_esplora();
        assert_eq!(
            crate::block_on(check_indexer_url(&url, BitcoinNetwork::Regtest)),
            Ok(IndexerProtocol::Esplora)
        );
        assert_eq!(
            IndexerConfig::Esplora { url }.protocol(),
            IndexerProtocol::Esplora
        );
    }

    #[test]
    fn check_indexer_url_fail() {
        let url = regtest_esplora();
        assert_eq!(
            crate::block_on(check_indexer_url(&url, BitcoinNetwork::Testnet)),
            Err(Error::InvalidIndexer {
                details: s!("resolver is for another chain-network pair")
            })
        );
        let url = fake_esplora(|_| ("404 Not Found", vec![]));
        assert_eq!(
            crate::block_on(check_indexer_url(&url, BitcoinNetwork::Regtest)),
            Err(Error::InvalidIndexer {
                details: s!("not a valid electrum nor esplora server")
            })
        );
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod separate_signer_tests {
    use bdk_wallet::bitcoin::{Transaction, TxIn, transaction::Version};

    use super::*;
    use crate::keys::generate_keys;
    use crate::wallet::offline::test_wallet::make_test_wallet_with_keys;

    fn funded_wallet_and_signer() -> (Wallet, Wallet, OutPoint) {
        let keys = generate_keys(BitcoinNetwork::Regtest, WitnessVersion::Taproot);
        let mut wallet = make_test_wallet_with_keys(keys.clone());
        let signer = make_test_wallet_with_keys(keys);

        let funding_tx = Transaction {
            version: Version::TWO,
            lock_time: bdk_wallet::bitcoin::absolute::LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(Txid::from_byte_array([1; 32]), 0),
                ..Default::default()
            }],
            output: vec![TxOut {
                value: BdkAmount::from_sat(100_000),
                script_pubkey: wallet
                    ._get_new_address(KeychainKind::External)
                    .unwrap()
                    .script_pubkey(),
            }],
        };
        let outpoint = OutPoint::new(funding_tx.compute_txid(), 0);
        wallet.bdk_wallet.apply_unconfirmed_txs([(funding_tx, 1)]);
        (wallet, signer, outpoint)
    }

    fn assert_signed(signer: &Wallet, psbt: &Psbt) {
        let signed_str = signer.sign_psbt(psbt.to_string(), None).unwrap();
        let signed = Psbt::from_str(&signed_str).unwrap();
        assert!(signed.inputs[0].final_script_witness.is_some());
        assert!(signer.finalize_psbt(signed_str, None).is_ok());
    }

    #[test]
    fn signer_without_chain_data_signs_split_tx() {
        let (mut wallet, signer, outpoint) = funded_wallet_and_signer();
        let recipient = wallet
            ._get_new_address(KeychainKind::External)
            .unwrap()
            .script_pubkey();
        let psbt = wallet
            ._create_split_tx(
                &[outpoint],
                &vec![recipient],
                1000,
                FeeRate::from_sat_per_vb(1).unwrap(),
                None,
            )
            .unwrap();
        assert_signed(&signer, &psbt);
    }

    // A recipient that pays the change script is not taken for the bitcoin change.
    #[test]
    fn change_found_by_position() {
        let (mut wallet, _, outpoint) = funded_wallet_and_signer();
        wallet.wallet_data.address_reuse_colored_auto = true;
        let script = wallet
            .get_first_address(KeychainKind::External)
            .unwrap()
            .script_pubkey();
        let (psbt, btc_change) = wallet
            ._prepare_psbt(
                HashSet::from([outpoint]),
                &vec![(script.clone(), 1000)],
                FeeRate::from_sat_per_vb(1).unwrap(),
                None,
            )
            .unwrap();
        let outputs = &psbt.unsigned_tx.output;
        assert_eq!(outputs[1].script_pubkey, script);
        assert_eq!(outputs[2].script_pubkey, script);
        assert_eq!(btc_change.unwrap().vout, 2);
    }

    #[test]
    fn try_prepare_psbt_without_free_utxo_needs_slots() {
        let (mut wallet, _, outpoint) = funded_wallet_and_signer();
        let script = wallet
            ._get_new_address(KeychainKind::External)
            .unwrap()
            .script_pubkey();
        let res = wallet._try_prepare_psbt(
            &[],
            &mut HashSet::from([outpoint]),
            &vec![(script, 200_000)],
            FeeRate::from_sat_per_vb(1).unwrap(),
            None,
        );
        assert!(
            matches!(res, Err(Error::InsufficientAllocationSlots)),
            "{res:?}"
        );
    }

    #[test]
    fn signer_without_chain_data_signs_rgb_psbt() {
        let (mut wallet, signer, outpoint) = funded_wallet_and_signer();
        let recipient = wallet
            ._get_new_address(KeychainKind::External)
            .unwrap()
            .script_pubkey();
        let (psbt, _) = wallet
            ._prepare_psbt(
                HashSet::from([outpoint]),
                &vec![(recipient, 1000)],
                FeeRate::from_sat_per_vb(1).unwrap(),
                None,
            )
            .unwrap();
        assert_signed(&signer, &psbt);
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) mod send_end_tests {
    use super::*;
    use crate::no_wallet::recipient_id_from_script_buf;
    use crate::utils::BROADCAST_TXIDS;
    use crate::wallet::offline::export_contract_tests::asset_colorings;
    use crate::wallet::offline::test_wallet::{
        add_fake_txos, assert_no_partial_change, make_test_wallet, pending_mint_locks,
        sign_own_inputs, sign_tx, state, state_but_bdk,
    };
    use crate::wallet::rust_only::{AssetColoringInfo, ColoringInfo};
    use std::sync::OnceLock;
    use strict_encoding::StrictDumb;

    const INDEXER_URL: &str = "http://127.0.0.1:1";
    const ENDPOINT: &str = "http://127.0.0.1:1/json-rpc";

    fn setup() -> (Wallet, Online) {
        setup_at(INDEXER_URL)
    }

    #[test]
    fn broadcast_fee_errors_need_an_http_response() {
        let http = |m: &str| esplora_client::Error::HttpResponse {
            status: 400,
            message: m.into(),
        };
        let txid = "11".repeat(32);
        assert_eq!(
            broadcast_fee_error(
                &http("sendrawtransaction RPC error: min relay fee not met"),
                &txid
            ),
            Some(Error::MinFeeNotMet { txid: txid.clone() })
        );
        assert_eq!(
            broadcast_fee_error(
                &http("Fee exceeds maximum configured by user (maxfeerate)"),
                &txid
            ),
            Some(Error::MaxFeeExceeded { txid: txid.clone() })
        );
        assert_eq!(
            broadcast_fee_error(
                &esplora_client::Error::InvalidHttpHeaderValue(s!("min relay fee not met")),
                &txid
            ),
            None
        );
    }

    pub(super) fn setup_at(url: &str) -> (Wallet, Online) {
        let mut wallet = make_test_wallet();
        wallet.online_data = Some(OnlineData::for_test(url));
        let online = Online { id: 1 };
        (wallet, online)
    }

    // The TX is unconfirmed when `raw_tx` is given, unknown otherwise.
    fn esplora_route(raw_tx: Option<Vec<u8>>) -> impl Fn(&str) -> (&'static str, Vec<u8>) {
        move |path| match (&raw_tx, path) {
            (_, p) if p.ends_with("/status") => ("200 OK", b"{\"confirmed\":false}".to_vec()),
            (Some(raw), p) if p.ends_with("/raw") => ("200 OK", raw.clone()),
            _ => ("404 Not Found", vec![]),
        }
    }

    fn raw_tx(psbt: &str) -> Vec<u8> {
        bdk_wallet::bitcoin::consensus::serialize(&Psbt::from_str(psbt).unwrap().unsigned_tx)
    }

    pub(super) fn dummy_psbt() -> (String, String) {
        dummy_psbt_to(ScriptBuf::new())
    }

    fn dummy_psbt_to(script_pubkey: ScriptBuf) -> (String, String) {
        use bdk_wallet::bitcoin::{Transaction, TxIn, TxOut};
        let tx = Transaction {
            version: bdk_wallet::bitcoin::transaction::Version::TWO,
            lock_time: bdk_wallet::bitcoin::absolute::LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(Txid::from_byte_array([1; 32]), 0),
                ..Default::default()
            }],
            output: vec![TxOut {
                value: BdkAmount::from_sat(1000),
                script_pubkey,
            }],
        };
        let txid = tx.compute_txid().to_string();
        let mut psbt = Psbt::from_unsigned_tx(tx).unwrap();
        psbt.inputs[0].witness_utxo = Some(TxOut {
            value: BdkAmount::from_sat(2000),
            script_pubkey: ScriptBuf::new(),
        });
        (psbt.to_string(), txid)
    }

    // A wallet that holds `amount` of a NIA asset. Return the asset ID and the issuance outpoint.
    fn issued_wallet(amount: u64) -> (Wallet, String, BdkOutPoint) {
        let test_wallet = make_test_wallet();
        let wallet = Wallet::build(test_wallet.get_wallet_data(), test_wallet.get_keys()).unwrap();
        add_fake_txos(&wallet);
        let asset_id = wallet
            .issue_asset_nia(s!("NIA"), s!("Nia"), 0, vec![amount])
            .unwrap()
            .asset_id;
        let idx = wallet.database.iter_colorings().unwrap()[0].txo_idx;
        let txos = wallet.database.iter_txos().unwrap();
        let issued = txos.into_iter().find(|t| t.idx == idx).unwrap();
        (wallet, asset_id, issued.outpoint().into())
    }

    // A PSBT that spends `inputs` into two P2TR outputs. The OP_RETURN of a coloring goes first.
    fn coloring_psbt(wallet: &Wallet, inputs: &[BdkOutPoint]) -> Psbt {
        use bdk_wallet::bitcoin::{Transaction, TxIn, TxOut};
        let output = TxOut {
            value: BdkAmount::from_sat(1000),
            script_pubkey: wallet
                .bdk_wallet
                .peek_address(KeychainKind::External, 0)
                .script_pubkey(),
        };
        Psbt::from_unsigned_tx(Transaction {
            version: bdk_wallet::bitcoin::transaction::Version::TWO,
            lock_time: bdk_wallet::bitcoin::absolute::LockTime::ZERO,
            input: inputs
                .iter()
                .map(|&previous_output| TxIn {
                    previous_output,
                    ..Default::default()
                })
                .collect(),
            output: vec![output.clone(), output],
        })
        .unwrap()
    }

    fn info(asset_id: &str, output_map: HashMap<u32, u64>) -> ColoringInfo {
        ColoringInfo {
            asset_info_map: HashMap::from([(
                ContractId::from_str(asset_id).unwrap(),
                AssetColoringInfo {
                    output_map,
                    static_blinding: None,
                },
            )]),
            static_blinding: None,
            nonce: None,
        }
    }

    pub(crate) fn seed_batch(
        wallet: &Wallet,
        txid: &str,
        status: TransferStatus,
        incoming: bool,
        expiration: Option<i64>,
    ) -> i32 {
        let batch_idx = wallet
            .database
            .set_batch_transfer(DbBatchTransferActMod {
                txid: ActiveValue::Set(Some(txid.to_string())),
                status: ActiveValue::Set(status),
                expiration: ActiveValue::Set(expiration),
                min_confirmations: ActiveValue::Set(1),
                ..Default::default()
            })
            .unwrap();
        let asset_transfer_idx = wallet
            .database
            .set_asset_transfer(DbAssetTransferActMod {
                user_driven: ActiveValue::Set(true),
                batch_transfer_idx: ActiveValue::Set(batch_idx),
                asset_id: ActiveValue::Set(Some(s!("asset"))),
                transition_type: ActiveValue::Set(
                    (!incoming).then_some(TypeOfTransition::Transfer),
                ),
                ..Default::default()
            })
            .unwrap();
        wallet
            .database
            .set_transfer(DbTransferActMod {
                asset_transfer_idx: ActiveValue::Set(asset_transfer_idx),
                incoming: ActiveValue::Set(incoming),
                recipient_id: ActiveValue::Set(Some(s!("recipient"))),
                ..Default::default()
            })
            .unwrap();
        batch_idx
    }

    #[test]
    fn tx_inputs_spent_elsewhere_without_a_txid() {
        let (wallet, _) = setup();
        let batch = DbBatchTransfer {
            idx: 1,
            txid: None,
            status: TransferStatus::WaitingCounterparty,
            created_at: 0,
            updated_at: 0,
            expiration: None,
            min_confirmations: 1,
            operation_secret_key: None,
            broadcast_deadline: None,
            retention_deadline: None,
            unsigned_psbt: None,
        };
        assert_eq!(wallet.tx_inputs_spent_elsewhere(&batch), Ok(false));
    }

    // A pending send that spends the given assignments.
    pub(crate) fn pending_send_on(w: &Wallet, inputs: &[(i32, Assignment)]) -> i32 {
        let batch = seed_batch(w, "p", TransferStatus::WaitingCounterparty, false, None);
        let asset_transfer_idx = batch_transfer_row(w, batch).asset_transfer_idx;
        for (txo_idx, assignment) in inputs {
            w.database
                .set_coloring(DbColoringActMod {
                    txo_idx: ActiveValue::Set(*txo_idx),
                    asset_transfer_idx: ActiveValue::Set(asset_transfer_idx),
                    r#type: ActiveValue::Set(ColoringType::Input),
                    assignment: ActiveValue::Set(assignment.clone()),
                    ..Default::default()
                })
                .unwrap();
        }
        batch
    }

    // The send is in the chain and its inputs are spent.
    pub(crate) fn confirm(w: &Wallet, batch: i32, txos: &[i32]) {
        let mut bt = DbBatchTransferActMod {
            idx: ActiveValue::Set(batch),
            status: ActiveValue::Set(TransferStatus::WaitingConfirmations),
            ..Default::default()
        };
        w.database.update_batch_transfer(&mut bt).unwrap();
        for txo in txos {
            w.database
                .update_txo(DbTxoActMod {
                    idx: ActiveValue::Set(*txo),
                    spent: ActiveValue::Set(true),
                    ..Default::default()
                })
                .unwrap();
        }
    }

    // An outgoing batch of one proxy recipient (`recipient_pubkey()`), registered on the sender
    // proxy `sender_proxy` with the operation key `OPERATION_SEED`.
    fn seed_outgoing(
        wallet: &Wallet,
        txid: &str,
        status: TransferStatus,
        expiration: Option<i64>,
        broadcast_deadline: Option<i64>,
        sender_proxy: &str,
        ack: Option<bool>,
    ) -> i32 {
        let batch_idx = seed_batch(wallet, txid, status, false, expiration);
        let mut batch: DbBatchTransferActMod = wallet
            .database
            .iter_batch_transfers()
            .unwrap()
            .into_iter()
            .find(|bt| bt.idx == batch_idx)
            .unwrap()
            .into();
        batch.operation_secret_key = ActiveValue::Set(Some(OPERATION_SEED.to_vec()));
        batch.broadcast_deadline = ActiveValue::Set(broadcast_deadline);
        wallet.database.update_batch_transfer(&mut batch).unwrap();
        let transfer = wallet.database.iter_transfers().unwrap().pop().unwrap();
        let mut updated: DbTransferActMod = transfer.clone().into();
        updated.ack = ActiveValue::Set(ack);
        updated.proxy_transfer_id = ActiveValue::Set(Some(s!("transfer")));
        updated.consignment_hash = ActiveValue::Set(Some("00".repeat(32)));
        updated.recipient_pubkey = ActiveValue::Set(Some(recipient_pubkey()));
        wallet.database.update_transfer(&mut updated).unwrap();
        wallet
            .save_sender_transport_endpoint(transfer.idx, sender_proxy)
            .unwrap();
        batch_idx
    }

    fn batch_row(wallet: &Wallet, idx: i32) -> DbBatchTransfer {
        wallet
            .database
            .iter_batch_transfers()
            .unwrap()
            .into_iter()
            .find(|bt| bt.idx == idx)
            .unwrap()
    }

    fn status(wallet: &Wallet, idx: i32) -> TransferStatus {
        batch_row(wallet, idx).status
    }

    // the keys of the recipient and of the operation
    const RECIPIENT_SEED: [u8; 32] = [8; 32];
    const OPERATION_SEED: [u8; 32] = [7; 32];

    #[test]
    fn debug_hides_witness_blinding() {
        let data = LocalRecipientData::Witness(LocalWitnessData {
            amount_sat: 1000,
            blinding: Some(8_675_309_123_456_789),
            vout: 1,
        });
        assert!(!format!("{data:?}").contains("8675309123456789"));
    }

    #[test]
    fn debug_hides_operation_secret_key() {
        let key = format!("{:?}", OPERATION_SEED.to_vec());
        let info = InfoBatchTransfer {
            btc_change: None,
            extra_allocations: HashMap::new(),
            donation: false,
            min_confirmations: 1,
            expiration_timestamp: None,
            created_at: 0,
            entropy: 0,
            operation_secret_key: Some(OPERATION_SEED.to_vec()),
            sender_transport_endpoint: None,
            unsigned_psbt: None,
        };
        let db = DbBatchTransfer {
            idx: 1,
            txid: None,
            status: TransferStatus::WaitingCounterparty,
            created_at: 0,
            updated_at: 0,
            expiration: None,
            min_confirmations: 1,
            operation_secret_key: Some(OPERATION_SEED.to_vec()),
            broadcast_deadline: None,
            retention_deadline: None,
            unsigned_psbt: None,
        };
        let act = DbBatchTransferActMod {
            operation_secret_key: ActiveValue::Set(Some(OPERATION_SEED.to_vec())),
            ..Default::default()
        };
        assert!(!format!("{info:?}").contains(&key));
        assert!(!format!("{db:?}").contains(&key));
        assert!(!format!("{act:?}").contains(&key));
    }

    fn recipient_pubkey() -> Vec<u8> {
        ed25519_from_seed(&RECIPIENT_SEED)
            .verifying_key()
            .to_bytes()
            .to_vec()
    }

    const INFO_BODY: &str = r#"{"jsonrpc":"2.0","id":null,"result":{"protocol_version":"1.0","version":"0.4.0","uptime":1,"retention_grace_secs":"100"}}"#;
    const TRUE_BODY: &str = r#"{"jsonrpc":"2.0","id":null,"result":true}"#;
    const ACK_GET_EMPTY: &str =
        r#"{"jsonrpc":"2.0","id":null,"result":{"acks":{},"signatures":{}}}"#;

    // answer the JSON-RPC calls of `method`
    fn rpc_mock(server: &mut mockito::ServerGuard, method: &str, body: &str) -> mockito::Mock {
        server
            .mock("POST", "/")
            .match_body(mockito::Matcher::Regex(method.to_string()))
            .with_header("content-type", "application/json")
            .with_body(body)
            .create()
    }

    const FEE_CAP: &[u8] = b"Fee exceeds maximum configured by user (maxfeerate)";

    // an esplora that refuses every broadcast for its fee and knows no TX
    fn fee_refusing_esplora() -> String {
        let route = esplora_route(None);
        fake_esplora(move |p| {
            if p.ends_with("/tx") {
                ("400 Bad Request", FEE_CAP.to_vec())
            } else {
                route(p)
            }
        })
    }

    // (signed_tx, signed_tx_hash, sender_pk): `bytes` under `hash`, from `seed` to RECIPIENT_SEED
    fn encrypted_release_with_hash(
        bytes: &[u8],
        hash: &[u8; 32],
        seed: &[u8; 32],
    ) -> (String, String, String) {
        let (k, h) =
            Wallet::shared_key_and_hash(seed, &hex::encode(recipient_pubkey()), &hex::encode(hash))
                .unwrap();
        (
            general_purpose::STANDARD.encode(encrypt_blob(bytes, &k, &h).unwrap()),
            hex::encode(hash),
            hex::encode(ed25519_from_seed(seed).verifying_key().to_bytes()),
        )
    }

    fn encrypted_release(bytes: &[u8], seed: &[u8; 32]) -> (String, String, String) {
        encrypted_release_with_hash(bytes, &sha256_digest(bytes), seed)
    }

    fn release_fields((tx, hash, pk): (String, String, String)) -> String {
        format!(r#","signed_tx":"{tx}","signed_tx_hash":"{hash}","sender_pk":"{pk}""#)
    }

    // the ack.post fields that release the dummy_psbt TX
    fn released_fields() -> String {
        release_fields(encrypted_release(&raw_tx(&dummy_psbt().0), &OPERATION_SEED))
    }

    fn recipient(id: &str, used: bool, usable: bool) -> LocalRecipient {
        LocalRecipient {
            recipient_id: id.to_string(),
            local_recipient_data: LocalRecipientData::Witness(LocalWitnessData {
                amount_sat: 1000,
                blinding: None,
                vout: 1,
            }),
            assignment: Assignment::Fungible(10),
            transport_endpoints: vec![LocalTransportEndpoint {
                transport_type: TransportType::JsonRpc,
                endpoint: ENDPOINT.to_string(),
                used,
                usable,
            }],
            public_key: recipient_pubkey(),
            encryption: Encryption::Required,
            invoice_expiration: None,
        }
    }

    fn info_asset(
        main_transition: TypeOfTransition,
        recipients: Vec<LocalRecipient>,
        assignments_spent: TxoAssignments,
    ) -> InfoAssetTransfer {
        InfoAssetTransfer {
            asset_info: AssetInfo {
                contract_id: ContractId::copy_from_slice([9; 32]).unwrap(),
                schema: AssetSchema::Nia,
            },
            recipients,
            asset_spend: AssetSpend {
                input_outpoints: vec![],
                assignments_collected: AssignmentsCollection::default(),
                input_btc_amt: 0,
            },
            original_assignments_needed: AssignmentsCollection::default(),
            assignments_needed: AssignmentsCollection::default(),
            assignments_spent,
            main_transition,
            burn_reason: None,
            before_block: None,
            linked_to_contract: None,
            beneficiaries_witness: vec![],
            beneficiaries_blinded: vec![],
            change_destinations: vec![],
        }
    }

    fn batch_info(extra_allocations: ExtraAllocations) -> InfoBatchTransfer {
        InfoBatchTransfer {
            btc_change: None,
            extra_allocations,
            donation: false,
            min_confirmations: 1,
            expiration_timestamp: Some(i64::MAX),
            created_at: 0,
            entropy: 0,
            operation_secret_key: Some(OPERATION_SEED.to_vec()),
            sender_transport_endpoint: Some(s!("rpc://127.0.0.1:1")),
            unsigned_psbt: None,
        }
    }

    fn dumb_fascia() -> Vec<u8> {
        Fascia::strict_dumb()
            .to_strict_serialized::<FASCIA_MAX_LEN>()
            .unwrap()
            .release()
    }

    fn artifacts(asset_infos: BTreeMap<String, InfoAssetTransfer>) -> TransferArtifacts {
        TransferArtifacts {
            batch_info: Some(batch_info(HashMap::new())),
            fascia: Some(dumb_fascia()),
            consignment_bytes: asset_infos
                .keys()
                .map(|k| (k.clone(), vec![1]))
                .collect::<HashMap<_, _>>()
                .into(),
            asset_infos,
            signed_tx: None,
            ..Default::default()
        }
    }

    fn send_end_err(wallet: &mut Wallet, online: &Online, psbt: &str) -> Error {
        block_on(wallet.send_end(online.clone(), psbt.to_string())).unwrap_err()
    }

    /// Save the asset "asset", with `media` as its media bytes when given.
    fn seed_asset(wallet: &mut Wallet, media: Option<&[u8]>) {
        let media_idx = media.map(|bytes| {
            let digest = hex::encode(sha256_digest(bytes));
            wallet
                .media
                .borrow_mut()
                .insert(digest.clone(), bytes.to_vec());
            wallet
                .database
                .set_media(DbMediaActMod {
                    digest: ActiveValue::Set(digest),
                    mime: ActiveValue::Set(s!("text/plain")),
                    ..Default::default()
                })
                .unwrap()
        });
        wallet
            .database
            .set_asset(DbAssetActMod {
                id: ActiveValue::Set(s!("asset")),
                schema: ActiveValue::Set(AssetSchema::Nia),
                media_idx: ActiveValue::Set(media_idx),
                ..Default::default()
            })
            .unwrap();
    }

    fn inflate_end_err(wallet: &mut Wallet, online: &Online, psbt: &str) -> Error {
        block_on(wallet.inflate_end(online.clone(), psbt.to_string())).unwrap_err()
    }

    const VANILLA_TYPES: [WalletTransactionType; 3] = [
        WalletTransactionType::CreateUtxos,
        WalletTransactionType::SendBtc,
        WalletTransactionType::Drain,
    ];

    // The errors of the vanilla end methods, in the order of `VANILLA_TYPES`.
    fn vanilla_end_errs(wallet: &mut Wallet, online: &Online, psbt: &str) -> [Error; 3] {
        [
            block_on(wallet.create_utxos_end(online.clone(), psbt.to_string())).unwrap_err(),
            block_on(wallet.send_btc_end(online.clone(), psbt.to_string())).unwrap_err(),
            block_on(wallet.drain_to_end(online.clone(), psbt.to_string())).unwrap_err(),
        ]
    }

    fn inflate_artifacts() -> TransferArtifacts {
        let inflate = info_asset(TypeOfTransition::Inflate, vec![], HashMap::new());
        artifacts(BTreeMap::from([(s!("asset"), inflate)]))
    }

    pub(crate) fn seed_txo(wallet: &Wallet, txid: &str, vout: u32) -> i32 {
        wallet
            .database
            .set_txo(DbTxoActMod {
                txid: ActiveValue::Set(txid.to_string()),
                vout: ActiveValue::Set(vout),
                btc_amount: ActiveValue::Set(s!("1000")),
                spent: ActiveValue::Set(false),
                exists: ActiveValue::Set(true),
                pending_witness: ActiveValue::Set(false),
                ..Default::default()
            })
            .unwrap()
    }

    // A TXO to spend. Return its index and its outpoint.
    fn seed_input(wallet: &Wallet) -> (i32, BdkOutPoint) {
        let txid = Txid::from_byte_array([3; 32]);
        let idx = seed_txo(wallet, &txid.to_string(), 0);
        (idx, BdkOutPoint::new(txid, 0))
    }

    // A flagged TXO, as a sync or an accepted consignment leaves it.
    fn seed_pending_witness_txo(wallet: &Wallet, txid: &str, vout: u32) -> i32 {
        let idx = seed_txo(wallet, txid, vout);
        let txo = DbTxoActMod {
            idx: ActiveValue::Set(idx),
            pending_witness: ActiveValue::Set(true),
            ..Default::default()
        };
        wallet.database.update_txo(txo).unwrap();
        idx
    }

    fn pending_witness(wallet: &Wallet, txo_idx: i32) -> bool {
        wallet
            .database
            .iter_txos()
            .unwrap()
            .into_iter()
            .find(|t| t.idx == txo_idx)
            .unwrap()
            .pending_witness
    }

    fn new_script(wallet: &mut Wallet) -> ScriptBuf {
        wallet
            .bdk_wallet
            .reveal_next_address(KeychainKind::External)
            .address
            .script_pubkey()
    }

    // Make the wallet know a TX that pays each of `scripts`, in order, and return its TXID.
    fn apply_tx_paying(wallet: &mut Wallet, scripts: &[ScriptBuf]) -> String {
        let prev = OutPoint::new(Txid::from_byte_array([2; 32]), 0);
        pay_from(wallet, prev, scripts, 0).to_string()
    }

    // rgb-lib skips only the inputs of a waiting send and checks every existing unspent DB TXO
    #[test]
    fn go_online_skips_only_inputs_of_waiting_sends() {
        let url = fake_esplora(|path: &str| match path {
            "/blocks" => ("200 OK", REGTEST_GENESIS_INFO.to_vec()),
            p if p.starts_with("/scripthash/") => ("200 OK", b"[]".to_vec()),
            _ => ("200 OK", GENESIS_HASH.to_vec()),
        });
        let checked = OnlineOptions {
            skip_consistency_check: false,
            ..super::go_online_tests::options(&url, &[])
        };
        let mut wallet = make_test_wallet();
        let input = OutPoint::new(Txid::from_byte_array([2; 32]), 0);
        seed_txo(&wallet, &input.txid.to_string(), input.vout);
        // the TX spends `input` and another TX spends its output
        let script = new_script(&mut wallet);
        let txid = apply_tx_paying(&mut wallet, &[script]);
        let spend = BdkTransaction {
            version: bdk_wallet::bitcoin::transaction::Version::TWO,
            lock_time: bdk_wallet::bitcoin::absolute::LockTime::ZERO,
            input: vec![bdk_wallet::bitcoin::TxIn {
                previous_output: OutPoint::new(Txid::from_str(&txid).unwrap(), 0),
                ..Default::default()
            }],
            output: vec![TxOut {
                value: BdkAmount::from_sat(500),
                script_pubkey: wallet
                    .bdk_wallet
                    .reveal_next_address(KeychainKind::Internal)
                    .script_pubkey(),
            }],
        };
        let spend = sign_tx(&wallet, spend);
        wallet
            .bdk_wallet
            .apply_unconfirmed_txs([(spend.clone(), 1)]);
        assert!(wallet.bdk_wallet.get_tx(spend.compute_txid()).is_some());
        let idx = seed_batch(
            &wallet,
            &txid,
            TransferStatus::WaitingConfirmations,
            false,
            None,
        );

        assert_eq!(
            block_on(wallet.go_online(checked.clone())),
            Err(Error::Inconsistency {
                details: format!("spent bitcoins with another wallet: [\"{input}\"]"),
            })
        );

        let mut batch = DbBatchTransferActMod {
            idx: ActiveValue::Set(idx),
            status: ActiveValue::Set(TransferStatus::WaitingCounterparty),
            ..Default::default()
        };
        wallet.database.update_batch_transfer(&mut batch).unwrap();
        let res = block_on(wallet.go_online(checked));
        assert!(res.is_ok(), "{res:?}");
    }

    fn seed_witness_receive(
        wallet: &Wallet,
        txid: &str,
        status: TransferStatus,
        vout: Option<u32>,
        script: &ScriptBuf,
    ) -> i32 {
        let batch_idx = seed_batch(wallet, txid, status, true, None);
        let mut transfer: DbTransferActMod = batch_transfer_row(wallet, batch_idx).into();
        transfer.recipient_type = ActiveValue::Set(Some(RecipientTypeFull::Witness { vout }));
        transfer.recipient_id = ActiveValue::Set(Some(recipient_id_from_script_buf(
            script.clone(),
            BitcoinNetwork::Regtest,
        )));
        wallet.database.update_transfer(&mut transfer).unwrap();
        batch_idx
    }

    // An incoming batch with a downloaded consignment that cannot be parsed, so the refresh
    // changes the transfer and then posts a NACK to `proxy_url`.
    fn seed_receive_with_consignment(wallet: &mut Wallet, proxy_url: &str, expiration: i64) -> i32 {
        let txid = "33".repeat(32);
        let status = TransferStatus::WaitingCounterparty;
        let batch_idx = seed_batch(wallet, &txid, status, true, Some(expiration));
        let mut batch = DbBatchTransferActMod {
            idx: ActiveValue::Set(batch_idx),
            operation_secret_key: ActiveValue::Set(Some(RECIPIENT_SEED.to_vec())),
            ..Default::default()
        };
        wallet.database.update_batch_transfer(&mut batch).unwrap();
        wallet
            .save_transfer_transport_endpoint(
                batch_transfer_row(wallet, batch_idx).idx,
                &LocalTransportEndpoint {
                    transport_type: TransportType::JsonRpc,
                    endpoint: proxy_url.to_string(),
                    used: false,
                    usable: true,
                },
            )
            .unwrap();
        wallet
            .received_consignments
            .insert(s!("recipient"), b"garbage".to_vec());
        wallet.received_consignment_meta.insert(
            s!("recipient"),
            ReceivedConsignmentMeta {
                proxy_url: Some(proxy_url.to_string()),
                transfer_id: Some(s!("transfer")),
                sender_transport_endpoint: proxy_url.to_string(),
                sender_pubkey: hex::encode(
                    ed25519_from_seed(&OPERATION_SEED)
                        .verifying_key()
                        .to_bytes(),
                ),
                consignment_hash: "00".repeat(32),
                batch: false,
            },
        );
        batch_idx
    }

    // The receive of `seed_receive_with_consignment` is as it was seeded, with its download kept.
    fn assert_receive_rolled_back(wallet: &Wallet, batch_idx: i32) {
        assert_eq!(ttes_used(wallet, batch_idx), vec![false]);
        let transfer = batch_transfer_row(wallet, batch_idx);
        assert_eq!(transfer.consignment_hash, None);
        assert_eq!(transfer.proxy_transfer_id, None);
        let endpoints = wallet
            .database
            .get_transfer_transport_endpoints_data(transfer.idx)
            .unwrap();
        assert!(
            endpoints
                .iter()
                .all(|(tte, _)| tte.kind != TransportEndpointKind::SenderProxy)
        );
        assert!(wallet.received_consignments.contains_key("recipient"));
        assert!(wallet.received_consignment_meta.contains_key("recipient"));
    }

    fn set_expiration(wallet: &Wallet, batch_idx: i32, expiration: i64) {
        let mut batch = DbBatchTransferActMod {
            idx: ActiveValue::Set(batch_idx),
            expiration: ActiveValue::Set(Some(expiration)),
            ..Default::default()
        };
        wallet.database.update_batch_transfer(&mut batch).unwrap();
    }

    fn set_invoice_expiration(wallet: &Wallet, batch_idx: i32, expiration: i64) {
        let mut transfer: DbTransferActMod = batch_transfer_row(wallet, batch_idx).into();
        transfer.invoice_expiration = ActiveValue::Set(Some(expiration));
        wallet.database.update_transfer(&mut transfer).unwrap();
    }

    fn batch_transfer_row(wallet: &Wallet, batch_idx: i32) -> DbTransfer {
        let db_data = wallet.database.get_db_data(false).unwrap();
        db_data
            .batch_transfers
            .iter()
            .find(|bt| bt.idx == batch_idx)
            .unwrap()
            .get_transfers(&db_data.asset_transfers, &db_data.transfers)
            .unwrap()
            .asset_transfers_data
            .pop()
            .unwrap()
            .transfers
            .pop()
            .unwrap()
    }

    #[test]
    fn out_of_band_ack_skips_a_proxy_send() {
        let (mut wallet, _) = setup();
        seed_batch(&wallet, "failed", TransferStatus::Failed, false, None);
        let proxy = seed_batch(
            &wallet,
            "proxy",
            TransferStatus::WaitingCounterparty,
            false,
            None,
        );
        let endpoint = LocalTransportEndpoint {
            transport_type: TransportType::JsonRpc,
            endpoint: ENDPOINT.to_string(),
            used: false,
            usable: true,
        };
        let idx = batch_transfer_row(&wallet, proxy).idx;
        wallet
            .save_transfer_transport_endpoint(idx, &endpoint)
            .unwrap();
        // A failed send does not hide the pending proxy send.
        assert_eq!(
            block_on(wallet._provide_out_of_band_ack(s!("recipient"))).map(|_| ()),
            Err(Error::CannotProvideOutOfBandAck {
                details: s!(
                    "recipient uses an automated transport; use refresh() to complete it instead"
                )
            })
        );
        let oob = seed_batch(
            &wallet,
            "oob",
            TransferStatus::WaitingCounterparty,
            false,
            None,
        );
        // A sender proxy row alone keeps the send eligible.
        let oob_idx = batch_transfer_row(&wallet, oob).idx;
        wallet
            .save_sender_transport_endpoint(oob_idx, ENDPOINT)
            .unwrap();
        assert_eq!(
            block_on(wallet._provide_out_of_band_ack(s!("recipient"))).map(|_| ()),
            Err(Error::MissingTransferArtifacts { txid: s!("oob") })
        );
    }

    fn ttes_used(wallet: &Wallet, batch_idx: i32) -> Vec<bool> {
        let db_data = wallet.database.get_db_data(false).unwrap();
        let bt = db_data
            .batch_transfers
            .iter()
            .find(|bt| bt.idx == batch_idx)
            .unwrap();
        let data = bt
            .get_transfers(&db_data.asset_transfers, &db_data.transfers)
            .unwrap();
        data.asset_transfers_data
            .iter()
            .flat_map(|a| a.transfers.iter())
            .flat_map(|t| {
                wallet
                    .database
                    .get_transfer_transport_endpoints_data(t.idx)
                    .unwrap()
            })
            .filter(|(tte, _)| tte.kind == TransportEndpointKind::RecipientProxy)
            .map(|(tte, _)| tte.used)
            .collect()
    }

    #[test]
    fn refresh_skips_initiated_send() {
        let (mut wallet, online) = setup();
        let idx = seed_batch(&wallet, "t", TransferStatus::Initiated, false, None);
        let filter = vec![RefreshFilter {
            status: RefreshTransferStatus::WaitingCounterparty,
            incoming: false,
        }];
        let res = block_on(wallet.refresh(online, None, filter, true)).unwrap();
        assert!(!res.contains_key(&idx));
        assert_eq!(status(&wallet, idx), TransferStatus::Initiated);
    }

    #[test]
    fn fail_transfers_fails_initiated_send() {
        let (mut wallet, online) = setup();
        let idx = seed_batch(&wallet, "t", TransferStatus::Initiated, false, None);
        let input = Outpoint {
            txid: "11".repeat(32),
            vout: 0,
        };
        reserve_colored(&wallet, &input, idx);
        let vanilla_input = OutPoint::new(Txid::from_byte_array([2; 32]), 0);
        let wt_idx = seed_vanilla(
            &wallet,
            &"aa".repeat(32),
            WalletTransactionType::SendBtc,
            vec![vanilla_input.into()],
        );
        assert_eq!(wt_idx, idx);
        block_on(assert_no_partial_change(
            &mut wallet,
            "fail_transfers",
            0,
            async |w| {
                w.fail_transfers(online.clone(), Some(idx), false, true)
                    .await
            },
        ));
        let res = block_on(wallet.fail_transfers(online, Some(idx), false, true));
        assert_eq!(res, Ok(true));
        assert_eq!(status(&wallet, idx), TransferStatus::Failed);
        assert!(wallet.get_reserved_outpoints().unwrap().is_empty());
        assert_eq!(
            wallet.get_reserved_vanilla_outpoints().unwrap(),
            vec![vanilla_input]
        );
    }

    fn reserve_colored(wallet: &Wallet, outpoint: &Outpoint, batch_transfer_idx: i32) {
        wallet
            .database
            .set_reserved_txos(vec![outpoint.clone()], None, Some(batch_transfer_idx))
            .unwrap();
    }

    #[test]
    fn broadcast_releases_only_colored_reservations() {
        let (psbt, _) = dummy_psbt();
        let mut tx = Psbt::from_str(&psbt).unwrap().unsigned_tx;
        let vanilla_input = OutPoint::new(Txid::from_byte_array([2; 32]), 0);
        tx.input.push(bdk_wallet::bitcoin::TxIn {
            previous_output: vanilla_input,
            ..Default::default()
        });
        let txid = tx.compute_txid().to_string();
        let (mut wallet, _) = setup_at(&fake_esplora(move |path| match path {
            "/tx" => ("200 OK", txid.clone().into_bytes()),
            _ => ("404 Not Found", vec![]),
        }));
        let batch = seed_batch(&wallet, "a", TransferStatus::Initiated, false, None);
        let spent = tx.input[0].previous_output;
        let kept = Outpoint::from(OutPoint::new(spent.txid, spent.vout + 1));
        reserve_colored(&wallet, &spent.into(), batch);
        reserve_colored(&wallet, &kept, batch);
        seed_vanilla(
            &wallet,
            &"aa".repeat(32),
            WalletTransactionType::SendBtc,
            vec![vanilla_input.into()],
        );

        block_on(wallet._broadcast_signed_tx(tx)).unwrap();
        assert_eq!(wallet.get_reserved_outpoints().unwrap(), vec![kept]);
        assert_eq!(
            wallet.get_reserved_vanilla_outpoints().unwrap(),
            vec![vanilla_input]
        );
    }

    #[test]
    fn fail_transfers_fails_expired_initiated_send() {
        let (mut wallet, online) = setup();
        let now = now().unix_timestamp();
        // an outgoing transfer is expired once its expiration passed on the sender proxy's clock too
        let expired = seed_batch(
            &wallet,
            "a",
            TransferStatus::Initiated,
            false,
            Some(now - i64::from(PROXY_CLOCK_SKEW_MARGIN_SECS) - 1),
        );
        let valid = seed_batch(
            &wallet,
            "b",
            TransferStatus::Initiated,
            false,
            Some(i64::MAX),
        );
        let res = block_on(wallet.fail_transfers(online, None, false, true));
        assert_eq!(res, Ok(true));
        assert_eq!(status(&wallet, expired), TransferStatus::Failed);
        assert_eq!(status(&wallet, valid), TransferStatus::Initiated);
    }

    #[test]
    fn send_end_after_fail_or_end() {
        let (psbt, txid, _) = two_txid_psbt();
        for st in [
            TransferStatus::WaitingCounterparty,
            TransferStatus::Failed,
            TransferStatus::WaitingConfirmations,
            TransferStatus::Settled,
        ] {
            let (mut wallet, online) = setup();
            let idx = seed_batch(&wallet, &txid, st, false, None);
            let res = send_end_err(&mut wallet, &online, &psbt);
            assert_eq!(res, Error::CannotEndTransfer { txid: txid.clone() });
            assert_eq!(status(&wallet, idx), st);
        }
    }

    #[test]
    fn send_end_accepts_initiated() {
        let (psbt, txid) = dummy_psbt();
        let (mut wallet, online) = setup();
        seed_batch(&wallet, &txid, TransferStatus::Settled, true, None);
        let idx = seed_batch(&wallet, &txid, TransferStatus::Initiated, false, None);
        let res = send_end_err(&mut wallet, &online, &psbt);
        assert_eq!(res, Error::UnknownTransfer { txid: txid.clone() });
        let mut updated: DbBatchTransferActMod = wallet
            .database
            .iter_batch_transfers()
            .unwrap()
            .into_iter()
            .find(|bt| bt.idx == idx)
            .unwrap()
            .into();
        updated.status = ActiveValue::Set(TransferStatus::WaitingCounterparty);
        wallet.database.update_batch_transfer(&mut updated).unwrap();
        let res = send_end_err(&mut wallet, &online, &psbt);
        assert_eq!(res, Error::CannotEndTransfer { txid });
        assert_eq!(status(&wallet, idx), TransferStatus::WaitingCounterparty);
    }

    #[test]
    fn send_end_without_send_begin() {
        let (psbt, txid) = dummy_psbt();
        let (mut wallet, online) = setup();
        let res = send_end_err(&mut wallet, &online, &psbt);
        assert_eq!(res, Error::UnknownTransfer { txid });
    }

    #[test]
    fn send_end_refuses_other_operation() {
        let (psbt, txid) = dummy_psbt();
        let (mut wallet, online) = setup();
        let db_update_only_err = |wallet: &mut Wallet| {
            block_on(wallet.send_end_db_update_only(online.clone(), psbt.clone())).unwrap_err()
        };
        let inflate = info_asset(TypeOfTransition::Inflate, vec![], HashMap::new());
        wallet.transfer_artifacts.insert(
            txid.clone(),
            artifacts(BTreeMap::from([(s!("asset"), inflate.clone())])),
        );
        let res = send_end_err(&mut wallet, &online, &psbt);
        assert_eq!(res, Error::WrongOperation { txid: txid.clone() });
        let res = db_update_only_err(&mut wallet);
        assert_eq!(res, Error::WrongOperation { txid: txid.clone() });
        let mut empty = artifacts(BTreeMap::new());
        empty.batch_info.as_mut().unwrap().donation = true;
        wallet.transfer_artifacts.insert(txid.clone(), empty);
        let res = send_end_err(&mut wallet, &online, &psbt);
        assert_eq!(res, Error::WrongOperation { txid: txid.clone() });
        let res = db_update_only_err(&mut wallet);
        assert_eq!(res, Error::WrongOperation { txid: txid.clone() });

        // the DB-only end takes only a donation transfer
        let transfer = info_asset(TypeOfTransition::Transfer, vec![], HashMap::new());
        wallet.transfer_artifacts.insert(
            txid.clone(),
            artifacts(BTreeMap::from([(s!("asset"), transfer)])),
        );
        let res = db_update_only_err(&mut wallet);
        assert_eq!(res, Error::WrongOperation { txid: txid.clone() });
        let mut donation_inflate = artifacts(BTreeMap::from([(s!("asset"), inflate)]));
        donation_inflate.batch_info.as_mut().unwrap().donation = true;
        wallet
            .transfer_artifacts
            .insert(txid.clone(), donation_inflate);
        let res = db_update_only_err(&mut wallet);
        assert_eq!(res, Error::WrongOperation { txid });

        // the error carries the signed TXID
        let (psbt, _, signed) = two_txid_psbt();
        let transfer = info_asset(TypeOfTransition::Transfer, vec![], HashMap::new());
        wallet.transfer_artifacts.insert(
            signed.clone(),
            artifacts(BTreeMap::from([(s!("asset"), transfer)])),
        );
        let res = block_on(wallet.send_end_db_update_only(online.clone(), psbt)).unwrap_err();
        assert_eq!(res, Error::WrongOperation { txid: signed });
    }

    #[test]
    fn vanilla_end_refuses_rgb_operation() {
        let (psbt, txid) = dummy_psbt();
        let (mut wallet, online) = setup();
        wallet
            .transfer_artifacts
            .insert(txid.clone(), inflate_artifacts());
        for err in vanilla_end_errs(&mut wallet, &online, &psbt) {
            assert_eq!(err, Error::WrongOperation { txid: txid.clone() });
        }
        for st in [TransferStatus::Failed, TransferStatus::Settled] {
            let (mut wallet, online) = setup();
            seed_batch(&wallet, &txid, st, false, None);
            for err in vanilla_end_errs(&mut wallet, &online, &psbt) {
                assert_eq!(err, Error::WrongOperation { txid: txid.clone() });
            }
        }
    }

    #[test]
    fn vanilla_end_refuses_other_vanilla_operation() {
        let (psbt, txid) = dummy_psbt();
        let parsed = Psbt::from_str(&psbt).unwrap();
        for recorded in VANILLA_TYPES {
            let (mut wallet, online) = setup();
            seed_vanilla(&wallet, &txid, recorded, vec![]);
            let errs = vanilla_end_errs(&mut wallet, &online, &psbt);
            for (err, r#type) in errs.into_iter().zip(VANILLA_TYPES) {
                if r#type != recorded {
                    assert_eq!(err, Error::WrongOperation { txid: txid.clone() });
                }
            }
            assert_eq!(wallet._check_vanilla_end(&parsed, recorded), Ok(()));
            let res = send_end_err(&mut wallet, &online, &psbt);
            assert_eq!(res, Error::UnknownTransfer { txid: txid.clone() });
            let res = inflate_end_err(&mut wallet, &online, &psbt);
            assert_eq!(res, Error::UnknownTransfer { txid: txid.clone() });
        }
    }

    pub(super) fn seed_vanilla(
        wallet: &Wallet,
        txid: &str,
        r#type: WalletTransactionType,
        inputs: Vec<Outpoint>,
    ) -> i32 {
        let idx = wallet
            .database
            .set_wallet_transaction(DbWalletTransactionActMod {
                txid: ActiveValue::Set(txid.to_string()),
                r#type: ActiveValue::Set(r#type),
                ..Default::default()
            })
            .unwrap();
        wallet
            .database
            .set_reserved_txos(inputs, Some(idx), None)
            .unwrap();
        idx
    }

    #[test]
    fn begun_vanilla_ends_after_an_hour() {
        let (psbt, txid) = dummy_psbt();
        let parsed = Psbt::from_str(&psbt).unwrap();
        let input = parsed.unsigned_tx.input[0].previous_output;
        let (mut wallet, online) = setup_at(&fake_esplora(esplora_route(Some(raw_tx(&psbt)))));
        let txout = parsed.inputs[0].witness_utxo.clone().unwrap();
        wallet.bdk_wallet.insert_txout(input, txout);
        seed_txo(&wallet, &input.txid.to_string(), input.vout);
        let res = wallet._record_vanilla_begin(&parsed, WalletTransactionType::SendBtc);
        assert_eq!(res, Ok(()));

        // two hours later
        crate::utils::CLOCK_OFFSET.with(|o| o.set(2 * 3600));
        let res = block_on(wallet.fail_transfers(online.clone(), None, false, true));
        assert_eq!(res, Ok(false));
        block_on(wallet.refresh(online.clone(), None, vec![], true)).unwrap();
        let pending = wallet.list_pending_vanilla_txs().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].txid, txid);
        assert_eq!(pending[0].r#type, WalletTransactionType::SendBtc);
        assert_eq!(
            wallet.get_reserved_vanilla_outpoints().unwrap(),
            vec![input]
        );

        let res = block_on(wallet.send_btc_end(online, psbt));
        assert_eq!(res, Ok(txid.clone()));
        let row = wallet
            .database
            .get_wallet_transaction_with_reserved_txos_by_txid(&txid);
        assert!(row.unwrap().unwrap().1.is_empty());
        assert!(wallet.get_reserved_vanilla_outpoints().unwrap().is_empty());
    }

    #[test]
    fn vanilla_begin_keeps_the_reservations_of_others() {
        let (wallet, _) = setup();
        let (psbt, txid) = dummy_psbt();
        let parsed = Psbt::from_str(&psbt).unwrap();
        wallet
            .database
            .set_reserved_txos(tx_inputs(&parsed.unsigned_tx), None, Some(1))
            .unwrap();
        let before = wallet.database.iter_reserved_txos().unwrap();
        let res = wallet._record_vanilla_begin(&parsed, WalletTransactionType::Drain);
        assert_eq!(res, Ok(()));
        let row = wallet.database.get_wallet_transaction_by_txid(&txid);
        assert_eq!(row.unwrap().unwrap().r#type, WalletTransactionType::Drain);
        assert_eq!(wallet.database.iter_reserved_txos().unwrap(), before);
    }

    #[test]
    fn delete_transfers_is_atomic() {
        let (mut wallet, _) = setup();
        seed_batch(&wallet, "t", TransferStatus::Failed, false, None);
        block_on(assert_no_partial_change(
            &mut wallet,
            "delete_transfers",
            0,
            async |w| w.delete_transfers(None, false),
        ));
    }

    #[test]
    fn abort_pending_vanilla_tx_is_atomic() {
        let (psbt, txid) = dummy_psbt();
        let (mut wallet, _) = setup();
        seed_vanilla(
            &wallet,
            &txid,
            WalletTransactionType::SendBtc,
            tx_inputs(&Psbt::from_str(&psbt).unwrap().unsigned_tx),
        );
        block_on(assert_no_partial_change(
            &mut wallet,
            "abort_pending_vanilla_tx",
            0,
            async |w| w.abort_pending_vanilla_tx(txid.clone()).await,
        ));
    }

    #[test]
    fn vanilla_end_is_atomic_and_keeps_its_tx() {
        async fn end(
            w: &mut Wallet,
            online: &Online,
            psbt: &str,
            r#type: WalletTransactionType,
        ) -> Result<(), Error> {
            let (online, psbt) = (online.clone(), psbt.to_string());
            match r#type {
                WalletTransactionType::CreateUtxos => {
                    w.create_utxos_end(online, psbt).await.map(|_| ())
                }
                WalletTransactionType::SendBtc => w.send_btc_end(online, psbt).await.map(|_| ()),
                WalletTransactionType::Drain => w.drain_to_end(online, psbt).await.map(|_| ()),
            }
        }
        let (psbt, txid) = dummy_psbt();
        let parsed = Psbt::from_str(&psbt).unwrap();
        let input = parsed.unsigned_tx.input[0].previous_output;
        for (r#type, op) in
            VANILLA_TYPES
                .into_iter()
                .zip(["create_utxos_end", "send_btc_end", "drain_to_end"])
        {
            for fault in ["after_broadcast", op] {
                let (mut wallet, online) =
                    setup_at(&fake_esplora(esplora_route(Some(raw_tx(&psbt)))));
                // the TX spends an output of the wallet, so BDK keeps it
                let script_pubkey = wallet
                    .bdk_wallet
                    .reveal_next_address(KeychainKind::External)
                    .script_pubkey();
                let txout = TxOut {
                    value: BdkAmount::from_sat(2000),
                    script_pubkey,
                };
                wallet.bdk_wallet.insert_txout(input, txout);
                let mut signed = parsed.clone();
                sign_own_inputs(&wallet, &mut signed);
                let psbt = signed.to_string();
                seed_txo(&wallet, &input.txid.to_string(), input.vout);
                wallet._record_vanilla_begin(&parsed, r#type).unwrap();
                let res = block_on(assert_no_partial_change(&mut wallet, fault, 1, async |w| {
                    end(w, &online, &psbt, r#type).await
                }));
                assert_eq!(res, vec![txid.clone()]);
                // a repeated end broadcasts again
                for _ in 0..2 {
                    assert_eq!(block_on(end(&mut wallet, &online, &psbt, r#type)), Ok(()));
                    assert_eq!(wallet.broadcast_txs.len(), 1);
                    assert_eq!(wallet.broadcast_txs[0].compute_txid().to_string(), txid);
                }
                assert!(wallet.get_reserved_vanilla_outpoints().unwrap().is_empty());
                assert!(
                    wallet
                        .database
                        .get_wallet_transaction_by_txid(&txid)
                        .unwrap()
                        .is_some()
                );
            }
        }
    }

    // A wallet reusing its first colored address, with a pending witness receive on it.
    fn reusing_wallet_with_receive(receive_dir: bool) -> (Wallet, ScriptBuf) {
        let (mut wallet, _) = setup();
        wallet.wallet_data.address_reuse_colored_auto = true;
        let first = wallet.get_first_address(KeychainKind::External).unwrap();
        let spk = first.script_pubkey();
        let status = TransferStatus::WaitingCounterparty;
        let idx = seed_witness_receive(&wallet, &"44".repeat(32), status, None, &spk);
        if receive_dir {
            let rid = recipient_id_from_script_buf(spk.clone(), BitcoinNetwork::Regtest);
            set_receive_dir(&wallet, idx, &rid);
        }
        set_pending_witness_scripts(&wallet, &[&spk]);
        (wallet, spk)
    }

    fn use_esplora(wallet: &mut Wallet, url: String) -> Online {
        wallet.online_data = Some(OnlineData::for_test(&url));
        Online { id: 1 }
    }

    fn txo_at(wallet: &Wallet, txid: &str, vout: u32) -> DbTxo {
        let txos = wallet.database.iter_txos().unwrap();
        txos.into_iter()
            .find(|t| t.txid == txid && t.vout == vout)
            .unwrap()
    }

    #[test]
    fn create_utxos_outputs_never_pay_a_receive() {
        let (mut wallet, spk) = reusing_wallet_with_receive(false);
        let url = fake_esplora(|path| match path {
            "/tx" => ("200 OK", vec![]),
            _ => ("404 Not Found", vec![]),
        });
        let online = use_esplora(&mut wallet, url);
        let (psbt, txid) = dummy_psbt_to(spk.clone());
        seed_txo(&wallet, &Txid::from_byte_array([1; 32]).to_string(), 0);
        let parsed = Psbt::from_str(&psbt).unwrap();
        wallet
            ._record_vanilla_begin(&parsed, WalletTransactionType::CreateUtxos)
            .unwrap();
        expect_registered_at_broadcast(&wallet, &txid, 0);
        assert_eq!(block_on(wallet.create_utxos_end(online, psbt)), Ok(1));
        assert_checked_at_broadcast();
        let txo = txo_at(&wallet, &txid, 0);
        assert!(txo.exists && !txo.pending_witness);
        assert!(db_pending_witness_scripts(&wallet).contains(&spk.to_hex_string()));
    }

    // A sync between a failed end and its retry can flag an own output. The retry clears it.
    #[test]
    fn create_utxos_end_retry_keeps_outputs_own() {
        let (mut wallet, spk) = reusing_wallet_with_receive(true);
        let (psbt, txid) = dummy_psbt_to(spk.clone());
        let online = use_esplora(
            &mut wallet,
            fake_esplora(esplora_route(Some(raw_tx(&psbt)))),
        );
        let parsed = Psbt::from_str(&psbt).unwrap();
        let input = parsed.unsigned_tx.input[0].previous_output;
        let input_spk = wallet
            .bdk_wallet
            .reveal_next_address(KeychainKind::External)
            .script_pubkey();
        let txout = TxOut {
            value: BdkAmount::from_sat(2000),
            script_pubkey: input_spk,
        };
        wallet.bdk_wallet.insert_txout(input, txout);
        let mut signed = parsed.clone();
        sign_own_inputs(&wallet, &mut signed);
        let psbt = signed.to_string();
        seed_txo(&wallet, &input.txid.to_string(), input.vout);
        let create_utxos = WalletTransactionType::CreateUtxos;
        wallet._record_vanilla_begin(&parsed, create_utxos).unwrap();
        let fault = "after_broadcast";
        let res = block_on(assert_no_partial_change(&mut wallet, fault, 1, async |w| {
            w.create_utxos_end(online.clone(), psbt.clone()).await
        }));
        assert_eq!(res, vec![txid.clone()]);

        let scripts = wallet._reconcile_pending_witness().unwrap();
        wallet
            .update_db_colored_txos_from_bdk(false, &scripts)
            .unwrap();
        let txo = txo_at(&wallet, &txid, 0);
        assert!(txo.exists && txo.pending_witness);

        assert_eq!(block_on(wallet.create_utxos_end(online, psbt)), Ok(1));
        let txo = txo_at(&wallet, &txid, 0);
        assert!(txo.exists && !txo.pending_witness);
        assert!(db_pending_witness_scripts(&wallet).contains(&spk.to_hex_string()));
    }

    // A send to oneself on the first colored address, with an earlier receive pending there and a
    // later one settled. The payment waits for a receive and the change is available.
    #[test]
    fn own_change_beside_a_payment_to_a_reused_address() {
        let (mut wallet, spk) = reusing_wallet_with_receive(true);
        let earlier = wallet.database.iter_batch_transfers().unwrap()[0].idx;
        let status = TransferStatus::Settled;
        let later = seed_witness_receive(&wallet, &"55".repeat(32), status, None, &spk);
        set_receive_dir(&wallet, later, "later");
        let txid = apply_tx_paying(&mut wallet, &[spk.clone(), spk.clone()]);
        let sync = |wallet: &Wallet| {
            let scripts = wallet._reconcile_pending_witness().unwrap();
            wallet
                .update_db_colored_txos_from_bdk(false, &scripts)
                .unwrap();
        };
        // A sync between a failed end and its retry flags the change. The retry clears it.
        sync(&wallet);
        assert!(txo_at(&wallet, &txid, 1).pending_witness);
        let change = BtcChange {
            vout: 1,
            amount: 1000,
        };
        block_on(wallet._save_transfers(
            txid.clone(),
            &BTreeMap::new(),
            HashMap::new(),
            Some(change),
            TransferStatus::WaitingConfirmations,
            1,
            None,
            now().unix_timestamp(),
            None,
            None,
            None,
            &HashMap::new(),
            &[],
        ))
        .unwrap();
        sync(&wallet);
        assert!(txo_at(&wallet, &txid, 0).pending_witness);
        assert!(!txo_at(&wallet, &txid, 1).pending_witness);
        let txos = wallet.database.get_unspent_txos(vec![]).unwrap();
        let unspents = wallet
            .database
            .get_rgb_allocations(txos, None, None, None, None);
        let available = wallet.get_available_allocations(unspents.unwrap(), &[], None);
        let vouts: Vec<u32> = available
            .unwrap()
            .iter()
            .filter(|u| u.utxo.txid == txid)
            .map(|u| u.utxo.vout)
            .collect();
        assert_eq!(vouts, vec![1]);
        assert!(db_pending_witness_scripts(&wallet).contains(&spk.to_hex_string()));

        // The payment is released when no receive on the address is pending.
        fail_receive(&mut wallet, earlier);
        sync(&wallet);
        assert!(!txo_at(&wallet, &txid, 0).pending_witness);
    }

    #[test]
    fn create_utxos_end_rolls_back_on_failed_broadcast() {
        let (mut wallet, spk) = reusing_wallet_with_receive(false);
        let url = fake_esplora(|path| match path {
            "/tx" => ("500 Internal Server Error", vec![]),
            p if p.ends_with("/status") => ("200 OK", b"{\"confirmed\":false}".to_vec()),
            _ => ("404 Not Found", vec![]),
        });
        let online = use_esplora(&mut wallet, url);
        let (psbt, _) = dummy_psbt_to(spk);
        seed_txo(&wallet, &Txid::from_byte_array([1; 32]).to_string(), 0);
        let parsed = Psbt::from_str(&psbt).unwrap();
        wallet
            ._record_vanilla_begin(&parsed, WalletTransactionType::CreateUtxos)
            .unwrap();
        let before = wallet.database.iter_txos().unwrap();
        let res = block_on(wallet.create_utxos_end(online, psbt));
        assert!(matches!(res, Err(Error::FailedBroadcast { .. })));
        assert_eq!(wallet.database.iter_txos().unwrap(), before);
    }

    // A failed batch takes the outputs it registered and that never came to exist.
    #[test]
    fn delete_transfers_drops_unbroadcast_outputs() {
        let (wallet, _) = setup();
        let txid = "55".repeat(32);
        seed_batch(&wallet, &txid, TransferStatus::Failed, false, None);
        let other = seed_batch(
            &wallet,
            "66",
            TransferStatus::WaitingCounterparty,
            true,
            None,
        );
        let own = wallet.register_own_txo(&txid, 0, 1000).unwrap();
        let received = wallet.register_own_txo(&txid, 1, 1000).unwrap();
        let asset_transfer_idx = batch_transfer_row(&wallet, other).asset_transfer_idx;
        wallet
            .database
            .set_coloring(DbColoringActMod {
                txo_idx: ActiveValue::Set(received),
                asset_transfer_idx: ActiveValue::Set(asset_transfer_idx),
                r#type: ActiveValue::Set(ColoringType::Receive),
                assignment: ActiveValue::Set(Assignment::Fungible(1)),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(wallet.delete_transfers(None, false), Ok(true));
        let left: Vec<i32> = wallet
            .database
            .iter_txos()
            .unwrap()
            .iter()
            .map(|t| t.idx)
            .collect();
        assert!(!left.contains(&own) && left.contains(&received));
    }

    // A 1.0.0-beta.6 wallet with `reuse_addresses` gave each witness receive a dir.
    #[test]
    fn beta6_reused_address_receives_stay_shared() {
        let (mut wallet, _) = setup();
        let spk = wallet
            .bdk_wallet
            .reveal_next_address(KeychainKind::External)
            .script_pubkey();
        let status = TransferStatus::WaitingCounterparty;
        let idx = seed_witness_receive(&wallet, &"44".repeat(32), status, None, &spk);
        let rid = recipient_id_from_script_buf(spk.clone(), BitcoinNetwork::Regtest);
        let dir = format!("{}_{idx}", wallet.normalize_recipient_id(&rid));
        set_receive_dir(&wallet, idx, &dir);
        set_pending_witness_scripts(&wallet, &[&spk]);
        wallet.received_consignments.insert(dir.clone(), vec![6]);
        let endpoint = LocalTransportEndpoint {
            endpoint: ENDPOINT.to_string(),
            transport_type: TransportType::JsonRpc,
            used: false,
            usable: true,
        };
        let transfer_idx = batch_transfer_row(&wallet, idx).idx;
        wallet
            .save_transfer_transport_endpoint(transfer_idx, &endpoint)
            .unwrap();

        let scripts = wallet._reconcile_pending_witness().unwrap();
        assert!(scripts[&spk.to_hex_string()].shared);
        let transfer = batch_transfer_row(&wallet, idx);
        let key = wallet.get_receive_dir(&transfer);
        assert_eq!(key, dir);
        assert_eq!(wallet.received_consignments[&key], vec![6]);
        let to_share = wallet.earlier_witness_receives_to_share(&rid).unwrap();
        assert!(to_share.is_empty());
    }

    #[test]
    fn vanilla_ends_do_not_sync() {
        for r#type in VANILLA_TYPES {
            let (mut wallet, _) = setup();
            let spk = wallet
                .bdk_wallet
                .reveal_next_address(KeychainKind::External)
                .script_pubkey();
            let (psbt, txid) = dummy_psbt_to(spk);
            // the broadcast succeeds and every other request fails
            let paths = Arc::new(std::sync::Mutex::new(vec![]));
            let seen = paths.clone();
            let url = fake_esplora(move |path| {
                seen.lock().unwrap().push(path.to_string());
                if path == "/tx" {
                    ("200 OK", vec![])
                } else {
                    ("404 Not Found", vec![])
                }
            });
            wallet.online_data = Some(OnlineData::for_test(&url));
            let online = Online { id: 1 };
            let input_txid = Txid::from_byte_array([1; 32]).to_string();
            seed_txo(&wallet, &input_txid, 0);
            wallet
                ._record_vanilla_begin(&Psbt::from_str(&psbt).unwrap(), r#type)
                .unwrap();

            let res = match r#type {
                WalletTransactionType::CreateUtxos => {
                    block_on(wallet.create_utxos_end(online, psbt)).map(|n| n.to_string())
                }
                WalletTransactionType::SendBtc => block_on(wallet.send_btc_end(online, psbt)),
                WalletTransactionType::Drain => block_on(wallet.drain_to_end(online, psbt)),
            };
            let expected = match r#type {
                WalletTransactionType::CreateUtxos => s!("1"),
                _ => txid.clone(),
            };
            assert_eq!(res, Ok(expected));
            assert_eq!(*paths.lock().unwrap(), vec![s!("/tx")]);

            let txos = wallet.database.iter_txos().unwrap();
            let output = txos.iter().find(|t| t.txid == txid && t.vout == 0);
            let output = output.unwrap();
            assert!(output.exists && !output.spent);
            let input = txos.iter().find(|t| t.txid == input_txid && t.vout == 0);
            assert!(input.unwrap().spent);
            let row = wallet.database.get_wallet_transaction_by_txid(&txid);
            let row = row.unwrap().unwrap();
            assert_eq!(row.r#type, r#type);
        }
    }

    #[test]
    fn drain_end_with_an_input_not_in_the_db() {
        let url = fake_esplora(|path| {
            if path == "/tx" {
                ("200 OK", vec![])
            } else {
                ("404 Not Found", vec![])
            }
        });
        let (mut wallet, online) = setup_at(&url);
        let spk = wallet
            .bdk_wallet
            .reveal_next_address(KeychainKind::External)
            .script_pubkey();
        let (psbt, txid) = dummy_psbt_to(spk);
        wallet
            ._record_vanilla_begin(
                &Psbt::from_str(&psbt).unwrap(),
                WalletTransactionType::Drain,
            )
            .unwrap();

        assert_eq!(
            block_on(wallet.drain_to_end(online, psbt)),
            Ok(txid.clone())
        );
        let txos = wallet.database.iter_txos().unwrap();
        let input_txid = Txid::from_byte_array([1; 32]).to_string();
        assert!(!txos.iter().any(|t| t.txid == input_txid && t.vout == 0));
        let output = txos.iter().find(|t| t.txid == txid && t.vout == 0).unwrap();
        assert!(output.exists && !output.spent);
    }

    #[test]
    fn drain_begun_again_after_an_abort_ends_its_own_row() {
        let url = fake_esplora(|path| match path {
            "/tx" => ("200 OK", vec![]),
            _ => ("404 Not Found", vec![]),
        });
        let (mut wallet, online) = setup_at(&url);
        let spk = |w: &mut Wallet| {
            w.bdk_wallet
                .reveal_next_address(KeychainKind::External)
                .script_pubkey()
        };
        let (psbt_a, txid_a) = dummy_psbt_to(spk(&mut wallet));
        let (psbt_b, txid_b) = dummy_psbt_to(spk(&mut wallet));
        let begin = |w: &Wallet, psbt: &str| {
            w._record_vanilla_begin(&Psbt::from_str(psbt).unwrap(), WalletTransactionType::Drain)
                .unwrap()
        };
        // both drains spend one input, which drain A reserves
        begin(&wallet, &psbt_a);
        begin(&wallet, &psbt_b);
        block_on(wallet.abort_pending_vanilla_tx(txid_a)).unwrap();
        // a one-step drain to the destination of drain B begins B again
        begin(&wallet, &psbt_b);
        assert_eq!(
            block_on(wallet.drain_to_end(online, psbt_b)),
            Ok(txid_b.clone())
        );
        let rows = wallet.database.iter_wallet_transactions().unwrap();
        assert_eq!(rows.iter().filter(|r| r.txid == txid_b).count(), 1);
        assert_nothing_pending(&wallet);
    }

    #[test]
    fn vanilla_begin_refuses_the_row_of_another_operation() {
        let (mut wallet, _) = setup();
        let spk = |w: &mut Wallet| {
            w.bdk_wallet
                .reveal_next_address(KeychainKind::External)
                .script_pubkey()
        };
        let (psbt_a, txid_a) = dummy_psbt_to(spk(&mut wallet));
        let (psbt_b, txid_b) = dummy_psbt_to(spk(&mut wallet));
        let begin = |w: &Wallet, psbt: &str, r#type: WalletTransactionType| {
            w._record_vanilla_begin(&Psbt::from_str(psbt).unwrap(), r#type)
        };
        // both drains spend one input, which drain A reserves
        begin(&wallet, &psbt_a, WalletTransactionType::Drain).unwrap();
        begin(&wallet, &psbt_b, WalletTransactionType::Drain).unwrap();
        block_on(wallet.abort_pending_vanilla_tx(txid_a)).unwrap();
        // a send with the outputs of drain B has the TXID of drain B
        let res = begin(&wallet, &psbt_b, WalletTransactionType::SendBtc);
        assert_eq!(
            res,
            Err(Error::WrongOperation {
                txid: txid_b.clone()
            })
        );
        assert!(wallet.database.iter_reserved_txos().unwrap().is_empty());
        let row = wallet.database.get_wallet_transaction_by_txid(&txid_b);
        assert_eq!(row.unwrap().unwrap().r#type, WalletTransactionType::Drain);
    }

    #[test]
    fn get_tx_height_resolves_as_rgb_lib() {
        let txid = dummy_psbt().1;
        let height = |url: &str| {
            let (wallet, online) = setup_at(url);
            block_on(wallet.get_tx_height(online, txid.clone()))
        };
        assert!(matches!(
            height("http://127.0.0.1:1"),
            Err(Error::Network { .. })
        ));
        assert_eq!(
            height(&fake_esplora(|_| ("404 Not Found", vec![]))),
            Ok(None)
        );
    }

    #[test]
    fn color_psbt_with_an_unknown_contract() {
        let (wallet, _) = setup();
        let mut psbt = Psbt::from_str(&dummy_psbt().0).unwrap();
        let asset_id = ContractId::copy_from_slice([7; 32]).unwrap().to_string();
        let res = wallet.color_psbt(&mut psbt, info(&asset_id, HashMap::from([(0, 1)])));
        assert_eq!(res.err(), Some(Error::AssetNotFound { asset_id }));
    }

    #[test]
    fn color_psbt_with_a_finalized_psbt() {
        let (wallet, asset_id, _) = issued_wallet(100);
        let mut psbt = Psbt::from_str(&dummy_psbt().0).unwrap();
        psbt.inputs[0].final_script_witness =
            Some(bdk_wallet::bitcoin::Witness::from_slice(&[vec![1u8; 64]]));
        let res = wallet.color_psbt(&mut psbt, info(&asset_id, HashMap::from([(0, 100)])));
        assert!(matches!(res, Err(Error::InvalidPsbt { .. })), "{res:?}");
    }

    #[test]
    fn color_psbt_refuses_overflowing_coloring() {
        let (wallet, asset_id, issued) = issued_wallet(u64::MAX);
        // the stock keeps the spent allocation, so both outpoints hold u64::MAX
        let mut psbt = coloring_psbt(&wallet, &[issued]);
        let all = info(&asset_id, HashMap::from([(0, u64::MAX)]));
        block_on(wallet.color_psbt_and_consume(&mut psbt, all)).unwrap();
        let moved = BdkOutPoint::new(psbt.unsigned_tx.compute_txid(), 1);

        for (inputs, output_map, expected) in [
            (
                vec![issued, moved],
                HashMap::from([(0, 1)]),
                "total asset amount in inputs exceeds u64::MAX",
            ),
            (
                vec![issued],
                HashMap::from([(0, u64::MAX), (1, 1)]),
                "total amount in output_map exceeds u64::MAX",
            ),
            (
                vec![issued],
                HashMap::from([(u32::MAX, 1)]),
                "vout in output_map is too large",
            ),
        ] {
            let mut psbt = coloring_psbt(&wallet, &inputs);
            let res = wallet.color_psbt(&mut psbt, info(&asset_id, output_map));
            assert_eq!(
                res.err(),
                Some(Error::InvalidColoringInfo {
                    details: expected.to_string()
                })
            );
        }
    }

    #[test]
    fn dropped_color_psbt_and_consume_restores_the_stock() {
        use std::{future::Future, pin::pin, task::Poll};
        let (mut wallet, asset_id, issued) = issued_wallet(100);
        let coloring = || info(&asset_id, HashMap::from([(0, 100)]));
        // a history witness with no SPV proof
        let mut psbt = coloring_psbt(&wallet, &[issued]);
        block_on(wallet.color_psbt_and_consume(&mut psbt, coloring())).unwrap();
        let moved = BdkOutPoint::new(psbt.unsigned_tx.compute_txid(), 1);
        // an indexer that never answers
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        wallet.online_data = Some(OnlineData::for_test(&url));
        let before = state(&wallet);

        let mut psbt = coloring_psbt(&wallet, &[moved]);
        block_on(async {
            let mut call = pin!(wallet.color_psbt_and_consume(&mut psbt, coloring()));
            // one poll stops the call at the proof lookup, then it drops
            std::future::poll_fn(|cx| {
                assert!(call.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
        });
        assert_eq!(state(&wallet), before);
    }

    #[test]
    fn vanilla_begin_dry_run_reserves_nothing() {
        use bdk_wallet::bitcoin::{Transaction, TxIn, TxOut};
        let (mut wallet, online) = setup();
        wallet.wallet_data.address_reuse_vanilla = true;
        let funding_tx = Transaction {
            version: bdk_wallet::bitcoin::transaction::Version::TWO,
            lock_time: bdk_wallet::bitcoin::absolute::LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(Txid::from_byte_array([1; 32]), 0),
                ..Default::default()
            }],
            output: vec![TxOut {
                value: BdkAmount::from_sat(100_000),
                script_pubkey: wallet
                    ._get_new_address(KeychainKind::Internal)
                    .unwrap()
                    .script_pubkey(),
            }],
        };
        wallet.bdk_wallet.apply_unconfirmed_txs([(funding_tx, 1)]);
        let addr = wallet.get_address().unwrap();
        let before = wallet.database.get_backup_info().unwrap();
        let revealed = |w: &Wallet| {
            w.bdk_wallet
                .spk_index()
                .last_revealed_index(KeychainKind::Internal)
        };
        let revealed_before = revealed(&wallet);
        crate::utils::CLOCK_OFFSET.with(|o| o.set(10));

        let send =
            block_on(wallet.send_btc_begin(online.clone(), addr.clone(), 1000, 1, true, true));
        let create = block_on(wallet.create_utxos_begin(
            online.clone(),
            false,
            false,
            Some(2),
            None,
            1,
            true,
            true,
        ));
        let (send, create) = (send.unwrap(), create.unwrap());
        // The change goes to the first vanilla address. The colored outputs stay distinct.
        let first = wallet
            .bdk_wallet
            .peek_address(KeychainKind::Internal, 0)
            .script_pubkey();
        let scripts = |psbt: &str| -> Vec<ScriptBuf> {
            let tx = Psbt::from_str(psbt).unwrap().unsigned_tx;
            tx.output.into_iter().map(|o| o.script_pubkey).collect()
        };
        assert_eq!(scripts(&send), vec![first.clone(); 2]);
        let (change, colored): (Vec<_>, Vec<_>) =
            scripts(&create).into_iter().partition(|s| *s == first);
        assert_eq!(change.len(), 1);
        assert_eq!(colored.len(), 2);
        assert_ne!(colored[0], colored[1]);
        assert_eq!(revealed(&wallet), revealed_before);
        let txid = Psbt::from_str(&send).unwrap().unsigned_tx.compute_txid();
        let unknown = Error::UnknownTransfer {
            txid: txid.to_string(),
        };
        for err in vanilla_end_errs(&mut wallet, &online, &send) {
            assert_eq!(err, unknown);
        }
        for psbt in [send, create] {
            let txid = Psbt::from_str(&psbt).unwrap().unsigned_tx.compute_txid();
            let row = wallet
                .database
                .get_wallet_transaction_by_txid(&txid.to_string());
            assert!(row.unwrap().is_none());
        }
        assert!(wallet.list_pending_vanilla_txs().unwrap().is_empty());
        assert!(wallet.get_reserved_vanilla_outpoints().unwrap().is_empty());
        assert_eq!(wallet.database.get_backup_info().unwrap(), before);

        let psbt = block_on(wallet.send_btc_begin(online, addr, 1000, 1, true, false)).unwrap();
        let tx = Psbt::from_str(&psbt).unwrap().unsigned_tx;
        let inputs: Vec<OutPoint> = tx.input.iter().map(|i| i.previous_output).collect();
        let (row, rows) = wallet
            .database
            .get_wallet_transaction_with_reserved_txos_by_txid(&tx.compute_txid().to_string())
            .unwrap()
            .unwrap();
        assert_eq!(row.r#type, WalletTransactionType::SendBtc);
        let row_inputs: Vec<OutPoint> =
            rows.into_iter().map(|r| Outpoint::from(r).into()).collect();
        assert_eq!(row_inputs, inputs);
        assert_eq!(wallet.get_reserved_vanilla_outpoints().unwrap(), inputs);
        assert_ne!(wallet.database.get_backup_info().unwrap(), before);
    }

    #[test]
    fn send_btc_skips_colored_utxos_unknown_to_db() {
        let (mut wallet, online) = setup();
        let script = new_script(&mut wallet);
        let txid = apply_tx_paying(&mut wallet, &[script]);
        assert!(
            wallet
                .filter_unspents(KeychainKind::External)
                .any(|u| u.outpoint.txid.to_string() == txid)
        );
        assert!(wallet.database.iter_txos().unwrap().is_empty());
        let addr = wallet.get_address().unwrap();

        let res = block_on(wallet.send_btc_begin(online, addr, 500, 1, true, true));
        assert_eq!(insufficient(res).1, 0);
    }

    pub(super) fn fund_vanilla(wallet: &mut Wallet, sats: u64) {
        fund_vanilla_outputs(wallet, &[sats]);
    }

    // One TX with one internal output for each amount.
    fn fund_vanilla_outputs(wallet: &mut Wallet, sats: &[u64]) {
        let output = sats
            .iter()
            .map(|sats| TxOut {
                value: BdkAmount::from_sat(*sats),
                script_pubkey: wallet
                    ._get_new_address(KeychainKind::Internal)
                    .unwrap()
                    .script_pubkey(),
            })
            .collect();
        let tx = BdkTransaction {
            version: BdkTxVersion::TWO,
            lock_time: BdkLockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(Txid::from_byte_array([1; 32]), 0),
                ..Default::default()
            }],
            output,
        };
        wallet.bdk_wallet.apply_unconfirmed_txs([(tx, 1)]);
    }

    fn colored_outputs(wallet: &Wallet, psbt: &str) -> Vec<u64> {
        let tx = Psbt::from_str(psbt).unwrap().unsigned_tx;
        tx.output
            .iter()
            .filter(|o| {
                matches!(
                    wallet.bdk_wallet.derivation_of_spk(o.script_pubkey.clone()),
                    Some((KeychainKind::External, _))
                )
            })
            .map(|o| o.value.to_sat())
            .collect()
    }

    fn insufficient<T: std::fmt::Debug>(res: Result<T, Error>) -> (u64, u64) {
        match res {
            Err(Error::InsufficientBitcoins { needed, available }) => (needed, available),
            r => panic!("unexpected result: {r:?}"),
        }
    }

    fn exact_begin(
        wallet: &mut Wallet,
        online: &Online,
        up_to: bool,
        num: u8,
        fee_rate: u64,
        dry_run: bool,
    ) -> Result<String, Error> {
        block_on(wallet.create_utxos_begin(
            online.clone(),
            up_to,
            true,
            Some(num),
            Some(1000),
            fee_rate,
            true,
            dry_run,
        ))
    }

    fn assert_nothing_pending(wallet: &Wallet) {
        assert!(wallet.list_pending_vanilla_txs().unwrap().is_empty());
        assert!(wallet.get_reserved_vanilla_outpoints().unwrap().is_empty());
    }

    #[test]
    fn create_utxos_exact_enough_funds() {
        let (mut wallet, online) = setup();
        fund_vanilla(&mut wallet, 100_000);
        let psbt = block_on(wallet.create_utxos_begin(
            online,
            false,
            true,
            Some(3),
            Some(1500),
            1,
            true,
            true,
        ))
        .unwrap();
        assert_eq!(colored_outputs(&wallet, &psbt), [1500; 3]);
        assert_nothing_pending(&wallet);
    }

    #[test]
    fn create_utxos_casting() {
        let (mut wallet, online) = setup();
        fund_vanilla(&mut wallet, 100_000_000);
        let psbt = block_on(wallet.create_utxos_begin(
            online,
            true,
            false,
            None,
            Some(390_625),
            1,
            true,
            true,
        ))
        .unwrap();
        assert_eq!(colored_outputs(&wallet, &psbt), [390_625; 5]);
    }

    #[test]
    fn create_utxos_exact_no_inputs() {
        let (mut wallet, online) = setup();
        let mut n0 = vec![];
        for rate in [1, 100] {
            let before = state_but_bdk(&wallet);
            let (needed, available) =
                insufficient(exact_begin(&mut wallet, &online, false, 5, rate, false));
            assert_eq!(available, 0);
            assert_eq!(state_but_bdk(&wallet), before);
            n0.push(needed);
        }

        fund_vanilla(&mut wallet, 600);
        for (i, rate) in [1, 100].into_iter().enumerate() {
            let (needed, available) =
                insufficient(exact_begin(&mut wallet, &online, false, 5, rate, false));
            assert_eq!((needed, available), (n0[i], 600));
        }
        assert_nothing_pending(&wallet);

        let (mut wallet, online) = setup();
        fund_vanilla(&mut wallet, 100_000);
        block_on(wallet.create_utxos_begin(
            online.clone(),
            false,
            false,
            Some(1),
            Some(1000),
            1,
            true,
            false,
        ))
        .unwrap();
        let (needed, available) =
            insufficient(exact_begin(&mut wallet, &online, false, 2, 1, false));
        assert_eq!(available, 0);
        assert!(needed > 2000);
        assert_eq!(wallet.list_pending_vanilla_txs().unwrap().len(), 1);
    }

    #[test]
    fn create_utxos_exact_partial_funds() {
        let (mut wallet, online) = setup();
        fund_vanilla(&mut wallet, 2_600);
        let before = state_but_bdk(&wallet);
        for dry_run in [false, true] {
            let (needed, available) =
                insufficient(exact_begin(&mut wallet, &online, false, 5, 1, dry_run));
            assert_eq!(available, 2600);
            assert!(needed > 5000);
            assert_eq!(state_but_bdk(&wallet), before);
            assert_nothing_pending(&wallet);
        }
        let res = block_on(wallet.create_utxos(
            online.clone(),
            false,
            true,
            Some(5),
            Some(1000),
            1,
            true,
        ));
        let (needed, available) = insufficient(res);
        assert_eq!(available, 2600);
        assert!(needed > 5000);
        assert_eq!(state_but_bdk(&wallet), before);
        assert!(wallet.broadcast_txs.is_empty());

        let psbt = block_on(wallet.create_utxos_begin(
            online,
            false,
            false,
            Some(5),
            Some(1000),
            1,
            true,
            true,
        ))
        .unwrap();
        assert_eq!(colored_outputs(&wallet, &psbt), [1000; 2]);
    }

    #[test]
    fn create_utxos_exact_short_by_fee() {
        let (mut wallet, online) = setup();
        fund_vanilla(&mut wallet, 2_050);
        let before = state_but_bdk(&wallet);
        let (needed, available) =
            insufficient(exact_begin(&mut wallet, &online, false, 2, 1, false));
        assert_eq!(available, 2050);
        assert!(needed > 2050);
        assert_eq!(state_but_bdk(&wallet), before);
        assert_nothing_pending(&wallet);

        let psbt = block_on(wallet.create_utxos_begin(
            online,
            false,
            false,
            Some(2),
            Some(1000),
            1,
            true,
            true,
        ))
        .unwrap();
        assert_eq!(colored_outputs(&wallet, &psbt), [1000]);
    }

    #[test]
    fn create_utxos_exact_up_to() {
        let (mut wallet, online) = setup();
        let txid = Txid::from_byte_array([7; 32]).to_string();
        seed_txo(&wallet, &txid, 0);
        seed_txo(&wallet, &txid, 1);
        fund_vanilla(&mut wallet, 4_000);
        let psbt = exact_begin(&mut wallet, &online, true, 5, 1, true).unwrap();
        assert_eq!(colored_outputs(&wallet, &psbt), [1000; 3]);
    }

    #[test]
    fn inflate_end_after_fail_or_end() {
        let (psbt, txid, _) = two_txid_psbt();
        for st in [
            TransferStatus::Failed,
            TransferStatus::WaitingConfirmations,
            TransferStatus::Settled,
        ] {
            let (mut wallet, online) = setup();
            let idx = seed_batch(&wallet, &txid, st, false, None);
            wallet
                .transfer_artifacts
                .insert(txid.clone(), inflate_artifacts());
            let res = inflate_end_err(&mut wallet, &online, &psbt);
            assert_eq!(res, Error::CannotEndTransfer { txid: txid.clone() });
            assert_eq!(status(&wallet, idx), st);
            assert!(wallet.transfer_artifacts.contains_key(&txid));
        }
    }

    // A PSBT that cannot be extracted, and its txid.
    fn unextractable_psbt() -> (String, String) {
        let (psbt, txid) = dummy_psbt();
        let mut psbt = Psbt::from_str(&psbt).unwrap();
        psbt.inputs[0].witness_utxo = None;
        (psbt.to_string(), txid)
    }

    // A PSBT whose unsigned and signed txids differ, with both txids.
    fn two_txid_psbt() -> (String, String, String) {
        let (psbt, unsigned_txid) = dummy_psbt();
        let mut psbt = Psbt::from_str(&psbt).unwrap();
        psbt.inputs[0].final_script_sig = Some(ScriptBuf::from_bytes(vec![0x51]));
        let signed_txid = psbt
            .clone()
            .extract_tx()
            .unwrap()
            .compute_txid()
            .to_string();
        assert_ne!(signed_txid, unsigned_txid);
        (psbt.to_string(), unsigned_txid, signed_txid)
    }

    #[test]
    fn send_end_txids_as_rgb_lib() {
        let (psbt, _) = unextractable_psbt();
        let (mut wallet, online) = setup();
        let res = send_end_err(&mut wallet, &online, &psbt);
        assert!(matches!(res, Error::Internal { .. }), "{res:?}");

        // extract_tx panics on this PSBT, so the online check must come first
        let (psbt, _) = unextractable_psbt();
        let mut psbt = Psbt::from_str(&psbt).unwrap();
        psbt.inputs[0].non_witness_utxo = Some(bdk_wallet::bitcoin::Transaction {
            version: bdk_wallet::bitcoin::transaction::Version::TWO,
            lock_time: bdk_wallet::bitcoin::absolute::LockTime::ZERO,
            input: vec![],
            output: vec![],
        });
        let other = Online {
            id: online.id + 1,
            ..online.clone()
        };
        let res = send_end_err(&mut wallet, &other, &psbt.to_string());
        assert_eq!(res, Error::CannotChangeOnline);

        // the status check comes before the extraction
        let txid = psbt.unsigned_tx.compute_txid().to_string();
        seed_batch(&wallet, &txid, TransferStatus::Failed, false, None);
        let res = send_end_err(&mut wallet, &online, &psbt.to_string());
        assert_eq!(res, Error::CannotEndTransfer { txid });
    }

    #[test]
    fn inflate_end_txids_as_rgb_lib() {
        let (psbt, txid) = unextractable_psbt();
        let (mut wallet, online) = setup();
        seed_batch(&wallet, &txid, TransferStatus::Failed, false, None);
        let res = inflate_end_err(&mut wallet, &online, &psbt);
        assert_eq!(res, Error::CannotEndTransfer { txid });
    }

    #[test]
    fn inflate_end_refuses_other_operation() {
        let (psbt, txid) = dummy_psbt();
        let (mut wallet, online) = setup();
        let transfer = info_asset(TypeOfTransition::Transfer, vec![], HashMap::new());
        wallet.transfer_artifacts.insert(
            txid.clone(),
            artifacts(BTreeMap::from([(s!("asset"), transfer)])),
        );
        let res = inflate_end_err(&mut wallet, &online, &psbt);
        assert_eq!(res, Error::WrongOperation { txid: txid.clone() });
        assert!(wallet.transfer_artifacts.contains_key(&txid));
        seed_batch(&wallet, &txid, TransferStatus::Initiated, false, None);
        let res = inflate_end_err(&mut wallet, &online, &psbt);
        assert_eq!(res, Error::WrongOperation { txid: txid.clone() });
        assert!(wallet.transfer_artifacts.contains_key(&txid));
    }

    #[test]
    fn burn_link_mint_end_txids_as_rgb_lib() {
        fn end_err(wallet: &mut Wallet, online: &Online, op: &str, psbt: &str) -> Error {
            let (online, psbt) = (online.clone(), psbt.to_string());
            match op {
                "burn" => block_on(wallet.burn_end(online, psbt)),
                "link" => block_on(wallet.link_end(online, psbt)),
                _ => block_on(wallet.mint_end(online, psbt)),
            }
            .unwrap_err()
        }
        let (psbt, unsigned, signed) = two_txid_psbt();
        let (bad_psbt, _) = unextractable_psbt();
        let mut got = vec![];
        let mut want = vec![];
        for (op, main) in [
            ("burn", TypeOfTransition::Burn),
            ("link", TypeOfTransition::Link),
            ("mint", TypeOfTransition::Mint),
        ] {
            let (mut w, online) = setup();
            let err = match end_err(&mut w, &online, op, &bad_psbt) {
                Error::Internal { .. } => Error::Internal { details: s!("") },
                e => e,
            };
            got.push((op, 1, err));
            want.push((op, 1, Error::Internal { details: s!("") }));

            let (mut w, online) = setup();
            w.transfer_artifacts
                .insert(unsigned.clone(), operation_artifacts(main));
            got.push((op, 2, end_err(&mut w, &online, op, &psbt)));
            want.push((
                op,
                2,
                Error::UnknownTransfer {
                    txid: signed.clone(),
                },
            ));
        }
        let (mut w, online) = setup();
        w.transfer_artifacts
            .insert(signed.clone(), operation_artifacts(TypeOfTransition::Burn));
        got.push(("mint", 3, end_err(&mut w, &online, "mint", &psbt)));
        want.push((
            "mint",
            3,
            Error::WrongOperation {
                txid: signed.clone(),
            },
        ));
        // mint end needs no outgoing batch
        let (mut w, online) = setup();
        w.transfer_artifacts
            .insert(signed.clone(), operation_artifacts(TypeOfTransition::Mint));
        got.push(("mint", 4, end_err(&mut w, &online, "mint", &psbt)));
        want.push((
            "mint",
            4,
            Error::Internal {
                details: s!("mint transfer is missing the external chain block"),
            },
        ));
        assert_eq!(got, want);
    }

    #[test]
    fn create_consignments_looks_up_signed_txid() {
        let (psbt, unsigned, signed) = two_txid_psbt();
        let (mut w, _) = setup();
        w.transfer_artifacts
            .insert(unsigned, operation_artifacts(TypeOfTransition::Burn));
        let res = block_on(w.create_consignments(psbt));
        assert_eq!(res, Err(Error::UnknownTransfer { txid: signed }));
    }

    #[test]
    fn create_consignments_uses_stored_fascia() {
        let (mut w, online) = rgb_op_setup(2);
        let (asset_id, signed) = begin_rgb_send(&mut w, online, false);
        let tx = Psbt::from_str(&signed).unwrap().unsigned_tx;
        let txid = tx.compute_txid().to_string();
        // no post reaches a proxy
        w.transfer_artifacts
            .get_mut(&txid)
            .unwrap()
            .asset_infos
            .get_mut(&asset_id)
            .unwrap()
            .recipients[0]
            .transport_endpoints[0]
            .endpoint = ENDPOINT.to_string();
        let witness_id = RgbTxid::from_str(&txid).unwrap();
        let cached = |w: &Wallet| w.get_send_consignment(&asset_id, &txid).unwrap();
        let carries_signed_tx = |bytes: Vec<u8>| {
            RgbTransfer::load(&bytes[..])
                .unwrap()
                .bundles
                .iter()
                .find(|b| b.witness_id() == witness_id)
                .and_then(|b| Wallet::donation_signed_tx(&b.tx))
                .is_some()
        };

        // a retry posts the same bytes, also with another signature
        block_on(w.send_end(online.clone(), signed.clone())).unwrap_err();
        let posted = cached(&w);
        let mut other = Psbt::from_str(&signed).unwrap().extract_tx().unwrap();
        other.input[0].witness.push([0]);
        let (_, built) = block_on(w._build_send_consignments(&txid, Some(&other))).unwrap();
        let retried = built[&asset_id] == posted;
        let posted_signed = carries_signed_tx(posted);

        // the call builds them again from the stored fascia, without the signed TX
        block_on(w.create_consignments(signed.clone())).unwrap();
        let created = carries_signed_tx(cached(&w));

        // a send end adds the signed TX, and keeps it when its post fails
        block_on(w.send_end(online.clone(), signed.clone())).unwrap_err();
        let failed = carries_signed_tx(cached(&w));

        // also after a partial post
        let artifacts = w.transfer_artifacts.get_mut(&txid).unwrap();
        let info = artifacts.asset_infos.get_mut(&asset_id).unwrap();
        info.recipients[0].transport_endpoints[0].used = true;
        block_on(w.create_consignments(signed.clone())).unwrap();
        block_on(w.send_end(online, signed)).unwrap();
        let ended = carries_signed_tx(cached(&w));

        assert_eq!(
            (retried, posted_signed, created, failed, ended),
            (true, true, false, true, true)
        );
    }

    #[test]
    fn send_end_db_update_only_signed_txid() {
        let (psbt, _, signed) = two_txid_psbt();
        let url = fake_esplora(|path| match path {
            "/tx" => ("200 OK", vec![]),
            p if p.ends_with("/status") => ("200 OK", b"{\"confirmed\":false}".to_vec()),
            _ => ("404 Not Found", vec![]),
        });
        let (mut w, online) = setup_at(&url);
        let mut donation = operation_artifacts(TypeOfTransition::Transfer);
        donation.batch_info.as_mut().unwrap().donation = true;
        w.transfer_artifacts.insert(signed.clone(), donation);
        let idx = seed_batch(&w, &signed, TransferStatus::Initiated, false, None);
        let res = block_on(w.send_end_db_update_only(online, psbt)).unwrap();
        assert_eq!(
            (res.txid, res.batch_transfer_idx, status(&w, idx)),
            (signed, idx, TransferStatus::WaitingConfirmations)
        );
    }

    fn link_end_err(wallet: &mut Wallet, online: &Online, psbt: &str) -> Error {
        block_on(wallet.link_end(online.clone(), psbt.to_string())).unwrap_err()
    }

    fn operation_artifacts(main_transition: TypeOfTransition) -> TransferArtifacts {
        let info = info_asset(main_transition, vec![], HashMap::new());
        artifacts(BTreeMap::from([(s!("asset"), info)]))
    }

    #[test]
    fn link_end_refuses_other_operation() {
        let (psbt, unsigned, txid) = two_txid_psbt();
        let (mut wallet, online) = setup();
        wallet
            .transfer_artifacts
            .insert(txid.clone(), operation_artifacts(TypeOfTransition::Burn));
        let res = link_end_err(&mut wallet, &online, &psbt);
        assert_eq!(res, Error::WrongOperation { txid: txid.clone() });
        wallet
            .transfer_artifacts
            .insert(txid.clone(), operation_artifacts(TypeOfTransition::Link));
        let res = block_on(wallet.burn_end(online.clone(), psbt.clone())).unwrap_err();
        assert_eq!(res, Error::WrongOperation { txid: txid.clone() });
        let res = send_end_err(&mut wallet, &online, &psbt);
        assert_eq!(res, Error::WrongOperation { txid: unsigned });
        assert!(wallet.transfer_artifacts.contains_key(&txid));
    }

    #[test]
    fn link_end_after_fail_or_end() {
        let (psbt, txid) = dummy_psbt();
        for st in [
            TransferStatus::Failed,
            TransferStatus::WaitingConfirmations,
            TransferStatus::Settled,
        ] {
            let (mut wallet, online) = setup();
            let idx = seed_batch(&wallet, &txid, st, false, None);
            wallet
                .transfer_artifacts
                .insert(txid.clone(), operation_artifacts(TypeOfTransition::Link));
            let res = link_end_err(&mut wallet, &online, &psbt);
            assert_eq!(res, Error::CannotEndTransfer { txid: txid.clone() });
            assert_eq!(status(&wallet, idx), st);
            assert!(wallet.transfer_artifacts.contains_key(&txid));
        }
    }

    // The output of `txid` is in the DB when the broadcast starts.
    fn expect_registered_at_broadcast(wallet: &Wallet, txid: &str, vout: u32) {
        let outpoint = Outpoint {
            txid: txid.to_string(),
            vout,
        };
        let database = wallet.database.clone();
        let check = move || assert!(database.get_txo(&outpoint).unwrap().is_some());
        crate::utils::CHECK_AT.with_borrow_mut(|c| *c = Some(("broadcast", Box::new(check))));
    }

    fn assert_checked_at_broadcast() {
        assert!(crate::utils::CHECK_AT.with_borrow(Option::is_none));
    }

    // A wallet with `txos` colorable UTXOs, vanilla funds and IFA support. Its esplora accepts
    // every broadcast and reports every TX unconfirmed.
    fn rgb_op_setup(txos: usize) -> (Wallet, Online) {
        let url = fake_esplora(|path| match path {
            "/tx" => ("200 OK", vec![]),
            p if p.ends_with("/status") => ("200 OK", b"{\"confirmed\":false}".to_vec()),
            _ => ("404 Not Found", vec![]),
        });
        let (mut wallet, online) = setup_at(&url);
        wallet.wallet_data.address_reuse_colored_auto = true;
        wallet.wallet_data.supported_schemas = vec![AssetSchema::Ifa];
        let scripts: Vec<ScriptBuf> = (0..txos).map(|_| new_script(&mut wallet)).collect();
        let funding = apply_tx_paying(&mut wallet, &scripts);
        for vout in 0..txos as u32 {
            seed_txo(&wallet, &funding, vout);
        }
        fund_vanilla(&mut wallet, 100_000);
        AssetSchema::Ifa
            .import_schema_definition(&mut wallet.rgb_runtime().unwrap())
            .unwrap();
        (wallet, online)
    }

    fn issue_ifa(
        wallet: &Wallet,
        inflation: Vec<u64>,
        link_right: bool,
        linked_from: Option<String>,
    ) -> String {
        wallet
            .issue_asset_ifa(
                Some(s!("IFA")),
                s!("Name"),
                0,
                vec![100],
                inflation,
                None,
                link_right,
                linked_from,
                false,
            )
            .unwrap()
            .asset_id
    }

    // The transfer of the operation of `txid` records its consignment hash and needs no encryption.
    fn assert_hash_and_no_encryption(wallet: &Wallet, asset_id: &str, txid: &str) {
        let transfers = wallet
            .list_transfers(
                AssetFilter::Id(asset_id.to_string()),
                TransferScope::Txid(txid.to_string()),
            )
            .unwrap();
        assert_eq!(transfers.len(), 1);
        let idx = transfers[0].idx;
        let row = wallet.database.get_transfer(idx).unwrap().unwrap();
        let bytes = wallet.get_consignment(idx).unwrap().unwrap();
        assert_eq!(row.recipient_encryption, Encryption::Unsupported, "{txid}");
        let hash = hex::encode(sha256_digest(&bytes));
        assert_eq!(row.consignment_hash, Some(hash), "{txid}");
    }

    #[test]
    fn link_end_records_hash_and_encryption() {
        let (mut wallet, online) = rgb_op_setup(3);
        let asset_id = issue_ifa(&wallet, vec![], true, None);
        let linked_to = issue_ifa(&wallet, vec![], false, Some(asset_id.clone()));
        let begin = block_on(wallet.link_begin(
            online.clone(),
            asset_id.clone(),
            linked_to,
            1,
            1,
            false,
            false,
        ))
        .unwrap();
        let signed = wallet.sign_psbt(begin.psbt, None).unwrap();
        let txid = block_on(wallet.link_end(online, signed)).unwrap().txid;
        assert_hash_and_no_encryption(&wallet, &asset_id, &txid);
    }

    #[test]
    fn inflate_begin_records_unsupported_encryption() {
        let (mut wallet, online) = rgb_op_setup(4);
        let asset_id = issue_ifa(&wallet, vec![50], false, None);
        let begin = block_on(wallet.inflate_begin(online, asset_id.clone(), vec![20], 1, 1, false))
            .unwrap();
        let transfers = wallet
            .list_transfers(
                AssetFilter::Id(asset_id),
                TransferScope::BatchTransfer(begin.batch_transfer_idx.unwrap()),
            )
            .unwrap();
        assert!(!transfers.is_empty());
        for t in transfers {
            let row = wallet.database.get_transfer(t.idx).unwrap().unwrap();
            assert_eq!(row.recipient_encryption, Encryption::Unsupported);
        }
    }

    #[test]
    fn transfer_kind_follows_transition_type() {
        let (wallet, _) = setup();
        for (i, (transition, kind)) in [
            (TypeOfTransition::Transfer, TransferKind::Send),
            (TypeOfTransition::TransferInflation, TransferKind::Send),
            (TypeOfTransition::TransferLink, TransferKind::Send),
            (TypeOfTransition::Propagate, TransferKind::Send),
            (TypeOfTransition::Inflate, TransferKind::Inflation),
            (TypeOfTransition::Burn, TransferKind::Burn),
            (TypeOfTransition::Link, TransferKind::Link),
            (TypeOfTransition::Mint, TransferKind::Mint),
        ]
        .into_iter()
        .enumerate()
        {
            let txid = format!("t{i}");
            let idx = wallet
                .database
                .set_batch_transfer(DbBatchTransferActMod {
                    txid: ActiveValue::Set(Some(txid.clone())),
                    status: ActiveValue::Set(TransferStatus::WaitingConfirmations),
                    ..Default::default()
                })
                .unwrap();
            let asset_transfer_idx = wallet
                .database
                .set_asset_transfer(DbAssetTransferActMod {
                    user_driven: ActiveValue::Set(true),
                    batch_transfer_idx: ActiveValue::Set(idx),
                    asset_id: ActiveValue::Set(Some(s!("asset"))),
                    transition_type: ActiveValue::Set(Some(transition)),
                    ..Default::default()
                })
                .unwrap();
            wallet
                .database
                .set_transfer(DbTransferActMod {
                    asset_transfer_idx: ActiveValue::Set(asset_transfer_idx),
                    recipient_id: ActiveValue::Set(Some(s!("recipient"))),
                    ..Default::default()
                })
                .unwrap();
            let change = (transition == TypeOfTransition::Transfer).then(|| {
                let txo_idx = seed_txo(&wallet, &txid, 0);
                for assignment in [Assignment::Fungible(1), Assignment::InflationRight(1)] {
                    wallet
                        .database
                        .set_coloring(DbColoringActMod {
                            txo_idx: ActiveValue::Set(txo_idx),
                            asset_transfer_idx: ActiveValue::Set(asset_transfer_idx),
                            r#type: ActiveValue::Set(ColoringType::Change),
                            assignment: ActiveValue::Set(assignment),
                            ..Default::default()
                        })
                        .unwrap();
                }
                Outpoint {
                    txid: txid.clone(),
                    vout: 0,
                }
            });
            let transfers = wallet
                .list_transfers(AssetFilter::AnyOrNone, TransferScope::BatchTransfer(idx))
                .unwrap();
            assert_eq!(transfers[0].kind, kind, "{transition:?}");
            if let Some(change) = change {
                assert_eq!(transfers[0].change_utxos, vec![change]);
            }
        }
    }

    // The transactions are listed newest first, with no begun vanilla TX.
    #[test]
    fn list_transactions_is_newest_first() {
        use bdk_wallet::chain::{ConfirmationBlockTime, TxUpdate};
        let mut wallet = make_test_wallet();
        for byte in [2, 3] {
            let prevout = TxOut {
                value: BdkAmount::from_sat(2000),
                script_pubkey: ScriptBuf::new(),
            };
            let outpoint = OutPoint::new(Txid::from_byte_array([byte; 32]), 0);
            wallet.bdk_wallet.insert_txout(outpoint, prevout);
        }
        let script = new_script(&mut wallet);
        let unconfirmed = apply_tx_paying(&mut wallet, &[script]);
        let confirmed = BdkTransaction {
            version: BdkTxVersion::TWO,
            lock_time: BdkLockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(Txid::from_byte_array([3; 32]), 0),
                ..Default::default()
            }],
            output: vec![TxOut {
                value: BdkAmount::from_sat(1000),
                script_pubkey: new_script(&mut wallet),
            }],
        };
        let confirmed_txid = confirmed.compute_txid();
        let anchor = ConfirmationBlockTime {
            block_id: wallet.bdk_wallet.local_chain().tip().block_id(),
            confirmation_time: 1,
        };
        let mut tx_update = TxUpdate::default();
        tx_update.anchors.insert((anchor, confirmed_txid));
        tx_update.txs.push(Arc::new(confirmed));
        wallet
            .bdk_wallet
            .apply_update(bdk_wallet::Update {
                tx_update,
                ..Default::default()
            })
            .unwrap();
        for (txid, r#type) in [
            ("s", WalletTransactionType::SendBtc),
            ("c", WalletTransactionType::CreateUtxos),
            ("d", WalletTransactionType::Drain),
        ] {
            seed_vanilla(&wallet, txid, r#type, vec![]);
        }
        let confirmed = confirmed_txid.to_string();
        let listed: Vec<String> = block_on(wallet.list_transactions(None, true))
            .unwrap()
            .into_iter()
            .map(|t| t.txid)
            .collect();
        assert_eq!(listed, vec![unconfirmed, confirmed]);
    }

    // A vanilla listing without an indexer fails only when it needs one.
    #[test]
    fn vanilla_unspents_offline_without_indexer() {
        let mut wallet = make_test_wallet();
        fund_vanilla(&mut wallet, 100_000);
        let online = Online { id: 1 };
        assert_eq!(
            block_on(wallet.list_unspents_vanilla(online.clone(), 1, true)).map(|u| u.len()),
            Err(Error::Offline)
        );
        assert_eq!(
            block_on(wallet.list_unspents_vanilla(online, 0, true)).map(|u| u.len()),
            Ok(1)
        );
    }

    // After a dry-run burn begin, the end registers the change before it broadcasts it. The
    // transfer keeps the begin time, records its consignment hash and needs no encryption. The
    // end uses the signed TXID.
    #[test]
    fn dry_run_burn_end_registers_change_before_broadcast() {
        let (mut wallet, online) = rgb_op_setup(2);
        let asset = wallet
            .issue_asset_ifa(
                Some(s!("IFA")),
                s!("Name"),
                0,
                vec![100],
                vec![],
                None,
                false,
                None,
                false,
            )
            .unwrap();
        let before = now().unix_timestamp();
        let begin = block_on(wallet.burn_begin(
            online.clone(),
            asset.asset_id.clone(),
            10,
            None,
            1,
            1,
            true,
        ))
        .unwrap();
        let after = now().unix_timestamp();
        assert!(begin.batch_transfer_idx.is_none());
        let mut psbt = Psbt::from_str(&wallet.sign_psbt(begin.psbt, None).unwrap()).unwrap();
        // a scriptSig makes the signed TXID differ from the unsigned one
        psbt.inputs[0].final_script_sig = Some(ScriptBuf::from_bytes(vec![0x51]));
        let unsigned = psbt.unsigned_tx.compute_txid().to_string();
        let tx = psbt.clone().extract_tx().unwrap();
        let txid = tx.compute_txid().to_string();
        assert_ne!(unsigned, txid);
        let artifacts = wallet.transfer_artifacts[&unsigned].clone();
        wallet.transfer_artifacts.insert(txid.clone(), artifacts);
        let first = wallet
            .get_first_address(KeychainKind::External)
            .unwrap()
            .script_pubkey();
        let vout = tx
            .output
            .iter()
            .position(|o| o.script_pubkey == first)
            .unwrap() as u32;
        expect_registered_at_broadcast(&wallet, &txid, vout);
        crate::utils::CLOCK_OFFSET.with(|o| o.set(100));
        let res = block_on(wallet.burn_end(online, psbt.to_string())).unwrap();
        crate::utils::CLOCK_OFFSET.with(|o| o.set(0));
        assert_checked_at_broadcast();
        let ords = wallet
            .rgb_runtime()
            .unwrap()
            .stock
            .as_store()
            .all_witness_ords()
            .unwrap();
        let got = (
            ords.contains_key(&RgbTxid::from_str(&unsigned).unwrap()),
            res.txid,
            wallet
                ._get_outgoing_batch_transfer(&txid)
                .unwrap()
                .map(|b| b.status),
            ords.get(&RgbTxid::from_str(&txid).unwrap()).copied(),
        );
        let want = (
            false,
            txid.clone(),
            Some(TransferStatus::WaitingConfirmations),
            Some(WitnessOrd::Tentative),
        );
        assert_eq!(got, want);
        let transfers = wallet
            .list_transfers(
                AssetFilter::Id(asset.asset_id.clone()),
                TransferScope::Txid(txid.clone()),
            )
            .unwrap();
        let created_at = transfers[0].created_at;
        assert!(
            before <= created_at && created_at <= after,
            "{created_at} not in {before}..={after}"
        );
        assert_hash_and_no_encryption(&wallet, &asset.asset_id, &txid);
    }

    #[test]
    fn send_end_keeps_artifacts_when_a_post_fails() {
        // the transfer data uses the signed TXID
        let (psbt, _, txid) = two_txid_psbt();
        let (mut wallet, online) = setup();
        seed_asset(&mut wallet, None);
        let mut server = mockito::Server::new();
        let _info = rpc_mock(&mut server, "server.info", INFO_BODY);
        let _prepare = rpc_mock(&mut server, "ack.prepare", TRUE_BODY);
        let _post = rpc_mock(&mut server, "consignment.post", TRUE_BODY);
        let mut r1 = recipient("r1", false, true);
        r1.transport_endpoints[0].endpoint = server.url();
        let transfer = info_asset(
            TypeOfTransition::Transfer,
            vec![r1, recipient("r2", false, false)],
            HashMap::new(),
        );
        let mut transfer_artifacts = artifacts(BTreeMap::from([(s!("asset"), transfer)]));
        transfer_artifacts
            .batch_info
            .as_mut()
            .unwrap()
            .sender_transport_endpoint = Some(format!("rpc://{}", server.host_with_port()));
        transfer_artifacts
            .consignment_bytes
            .get_mut()
            .insert(s!("asset"), vec![1, 2, 3]);
        wallet
            .transfer_artifacts
            .insert(txid.clone(), transfer_artifacts);
        // r1 is posted, r2 has no usable endpoint: the send revokes the signed TX, then fails
        let clean = rpc_mock(&mut server, "ack.clean", TRUE_BODY);
        let res = send_end_err(&mut wallet, &online, &psbt);
        assert_eq!(res, Error::NoValidTransportEndpoint);
        clean.assert();
        let kept = &wallet.transfer_artifacts[&txid];
        assert!(kept.send_cancelled);
        assert!(kept.batch_info.is_some());
        assert!(kept.asset_infos["asset"].recipients[0].transport_endpoints[0].used);
        assert!(kept.signed_tx.is_none());

        // the proxy takes the consignment but refuses the media
        let mut sender = sender_proxy();
        let clean = rpc_mock(&mut sender, "ack.clean", TRUE_BODY);
        let mut proxy = mockito::Server::new();
        let info = INFO_BODY.replace(r#""uptime":1"#, r#""uptime":1,"max_media":"1""#);
        let _info = rpc_mock(&mut proxy, "server.info", &info);
        let _post = rpc_mock(&mut proxy, "consignment.post", TRUE_BODY);
        let _media = rpc_mock(
            &mut proxy,
            "media.post",
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-503,"message":"signature"}}"#,
        );
        let (mut wallet, online, psbt, txid) = media_send(&sender, vec![proxy.url()]);
        let res = send_end_err(&mut wallet, &online, &psbt);
        assert_eq!(res, Error::InvalidContentSignature);
        clean.assert();
        let kept = &wallet.transfer_artifacts[&txid];
        assert!(kept.send_cancelled);
        assert!(kept.batch_info.is_some());
        assert!(!kept.asset_infos["asset"].recipients[0].transport_endpoints[0].used);
        assert!(kept.signed_tx.is_none());
    }

    #[test]
    fn mint_begin_refuses_invalid_sender_endpoint() {
        use crate::api::evm::tests::mock_rpc;

        let (mut wallet, online) = setup();
        wallet.wallet_data.supported_schemas = vec![AssetSchema::Bfa];
        // two UTXOs for the mint rights and one for the change
        let scripts = [(); 3].map(|_| new_script(&mut wallet));
        let funding = apply_tx_paying(&mut wallet, &scripts);
        for vout in 0..3 {
            seed_txo(&wallet, &funding, vout);
        }
        fund_vanilla(&mut wallet, 100_000);
        AssetSchema::Bfa
            .import_schema_definition(&mut wallet.rgb_runtime().unwrap())
            .unwrap();
        let asset = wallet
            .issue_asset_bfa(
                Some(s!("BFA")),
                s!("Name"),
                0,
                2,
                31337,
                s!("0x00000000000000000000000000000000000000b1"),
                None,
                false,
                None,
                false,
            )
            .unwrap();
        let mut node = mockito::Server::new();
        let block = mock_rpc(
            &mut node,
            r#"{"method":"eth_blockNumber"}"#,
            r#""result":"0x1""#,
        );
        wallet.online_data.as_mut().unwrap().evm_chains = HashMap::from([(
            31337,
            EvmChain {
                rpc_url: node.url(),
                min_mint_lock_blocks: 1,
                max_mint_lock_blocks: 100,
            },
        )]);
        let mut proxy = mockito::Server::new();
        let _info = rpc_mock(&mut proxy, "server.info", INFO_BODY);
        let recipient = Recipient {
            recipient_id: recipient_id_from_script_buf(
                new_script(&mut wallet),
                BitcoinNetwork::Regtest,
            ),
            witness_data: Some(WitnessData {
                amount_sat: 1000,
                blinding: None,
            }),
            assignment: Assignment::Fungible(10),
            transport_endpoints: vec![format!("rpc://{}", proxy.host_with_port())],
            public_key: Some(hex::encode(recipient_pubkey())),
            encryption: Encryption::Required,
            expiration_timestamp: None,
        };
        let res = block_on(wallet.mint_begin(
            online,
            asset.asset_id,
            recipient,
            50,
            1,
            1,
            s!("not an endpoint"),
        ));
        assert!(
            matches!(res, Err(Error::InvalidTransportEndpoint { .. })),
            "{res:?}"
        );
        block.assert();
    }

    #[test]
    fn update_or_save_transfers_updates_outgoing_batch() {
        let (mut wallet, _) = setup();
        let txid = s!("t");
        let (input_idx, input) = seed_input(&wallet);
        seed_txo(&wallet, &txid, 2);
        let incoming = seed_batch(&wallet, &txid, TransferStatus::Settled, true, None);
        let mut map = BTreeMap::from([(
            s!("asset"),
            info_asset(
                TypeOfTransition::Transfer,
                vec![recipient("r1", false, true)],
                HashMap::from([(input, vec![Assignment::Fungible(10)])]),
            ),
        )]);
        let extra = HashMap::from([(
            s!("other"),
            HashMap::from([(
                input,
                vec![(
                    Assignment::Fungible(5),
                    ChangeDestination::Utxo(Outpoint {
                        txid: txid.clone(),
                        vout: 2,
                    }),
                )],
            )]),
        )]);
        let info = batch_info(extra);
        let outgoing = block_on(wallet._save_transfers(
            txid.clone(),
            &map,
            info.extra_allocations.clone(),
            None,
            TransferStatus::Initiated,
            1,
            None,
            now().unix_timestamp(),
            None,
            None,
            None,
            &HashMap::new(),
            &[],
        ))
        .unwrap();
        // the Initiated send reserves its input
        let free_idx = seed_txo(&wallet, "f", 0);
        // the input and change candidates of a new send
        let candidates = |wallet: &Wallet, max_allocations| {
            let unspents = wallet
                .database
                .get_rgb_allocations(
                    wallet.database.get_unspent_txos(vec![]).unwrap(),
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap();
            let idxs = |u: Vec<LocalUnspent>| u.iter().map(|u| u.utxo.idx).collect::<Vec<_>>();
            let inputs = idxs(wallet.get_input_unspents(&unspents).unwrap());
            let available = idxs(
                wallet
                    .get_available_allocations(unspents, &[], max_allocations)
                    .unwrap(),
            );
            [inputs, available]
        };
        for found in candidates(&wallet, None) {
            assert!(found.contains(&free_idx));
            assert!(!found.contains(&input_idx));
        }
        map.get_mut("asset").unwrap().recipients[0].transport_endpoints[0].used = true;
        let idx = block_on(wallet._update_or_save_transfers(
            txid.clone(),
            &map,
            &info,
            TransferStatus::WaitingCounterparty,
            &HashMap::new(),
            &[],
            true,
        ))
        .unwrap();
        assert_eq!(idx, outgoing);
        assert_eq!(
            status(&wallet, outgoing),
            TransferStatus::WaitingCounterparty
        );
        assert_eq!(status(&wallet, incoming), TransferStatus::Settled);
        let batches = wallet.database.iter_batch_transfers().unwrap();
        assert_eq!(
            batches
                .iter()
                .filter(|bt| bt.txid.as_deref() == Some(&txid))
                .count(),
            2
        );
        assert_eq!(ttes_used(&wallet, outgoing), vec![true]);
        // a pending send keeps its input out of a new send
        for found in candidates(&wallet, Some(u32::MAX)) {
            assert!(!found.contains(&input_idx));
        }
        wallet
            .database
            .del_reserved_txos_for_batch_transfer(outgoing)
            .unwrap();
        wallet
            .database
            .update_txo(DbTxoActMod {
                idx: ActiveValue::Set(input_idx),
                spent: ActiveValue::Set(true),
                ..Default::default()
            })
            .unwrap();
        wallet
            .database
            .update_batch_transfer(&mut DbBatchTransferActMod {
                idx: ActiveValue::Set(outgoing),
                status: ActiveValue::Set(TransferStatus::WaitingConfirmations),
                ..Default::default()
            })
            .unwrap();
        for found in candidates(&wallet, Some(u32::MAX)) {
            assert!(found.contains(&free_idx));
            assert!(!found.contains(&input_idx));
        }
    }

    #[test]
    fn update_or_save_transfers_saves_beside_incoming_batch() {
        let (mut wallet, _) = setup();
        let txid = s!("t");
        let (_, input) = seed_input(&wallet);
        seed_txo(&wallet, &txid, 2);
        let incoming = seed_batch(&wallet, &txid, TransferStatus::Settled, true, None);
        let map = BTreeMap::from([(
            s!("asset"),
            info_asset(
                TypeOfTransition::Transfer,
                vec![recipient("r1", true, true)],
                HashMap::from([(input, vec![Assignment::Fungible(10)])]),
            ),
        )]);
        let extra = HashMap::from([(
            s!("other"),
            HashMap::from([(
                input,
                vec![(
                    Assignment::Fungible(5),
                    ChangeDestination::Utxo(Outpoint {
                        txid: txid.clone(),
                        vout: 2,
                    }),
                )],
            )]),
        )]);
        let info = batch_info(extra);
        let idx = block_on(wallet._update_or_save_transfers(
            txid.clone(),
            &map,
            &info,
            TransferStatus::WaitingCounterparty,
            &HashMap::new(),
            &[],
            true,
        ))
        .unwrap();
        assert_ne!(idx, incoming);
        assert_eq!(status(&wallet, idx), TransferStatus::WaitingCounterparty);
        let db_data = wallet.database.get_db_data(false).unwrap();
        let bt = db_data
            .batch_transfers
            .iter()
            .find(|bt| bt.idx == idx)
            .unwrap();
        let mut data: Vec<(bool, usize)> = bt
            .get_transfers(&db_data.asset_transfers, &db_data.transfers)
            .unwrap()
            .asset_transfers_data
            .iter()
            .map(|a| (a.asset_transfer.user_driven, a.transfers.len()))
            .collect();
        data.sort();
        assert_eq!(data, vec![(false, 0), (true, 1)]);
        assert_eq!(ttes_used(&wallet, idx), vec![true]);
    }

    fn last_operation(wallet: &Wallet) -> Option<i128> {
        wallet
            .database
            .get_backup_info()
            .unwrap()
            .map(|b| b.last_operation_timestamp.parse().unwrap())
    }

    #[test]
    fn refresh_moves_waiting_broadcast_to_waiting_confirmations() {
        let (psbt, txid) = dummy_psbt();
        let (mut wallet, online) = setup_at(&fake_esplora(esplora_route(Some(raw_tx(&psbt)))));
        let idx = seed_batch(
            &wallet,
            &txid,
            TransferStatus::WaitingBroadcast,
            true,
            Some(i64::MAX),
        );

        let filter = |incoming| {
            vec![RefreshFilter {
                status: RefreshTransferStatus::WaitingBroadcast,
                incoming,
            }]
        };
        block_on(wallet.refresh(online.clone(), None, filter(false), true)).unwrap();
        assert_eq!(status(&wallet, idx), TransferStatus::WaitingBroadcast);
        assert_eq!(last_operation(&wallet), None);

        block_on(assert_no_partial_change(
            &mut wallet,
            "refresh",
            0,
            async |w| w.refresh(online.clone(), None, filter(true), true).await,
        ));
        let res = block_on(wallet.refresh(online.clone(), None, filter(true), true)).unwrap();
        assert_eq!(
            res[&idx].updated_status,
            Some(TransferStatus::WaitingConfirmations)
        );
        assert_eq!(status(&wallet, idx), TransferStatus::WaitingConfirmations);
        assert!(last_operation(&wallet).is_some());

        // a fail it cannot do keeps what its refresh changed
        let now = now().unix_timestamp();
        let idx2 = seed_batch(
            &wallet,
            &txid,
            TransferStatus::WaitingBroadcast,
            true,
            Some(now - 1),
        );
        let res = block_on(wallet.fail_transfers(online, Some(idx2), false, true));
        assert_eq!(res, Err(Error::CannotFailBatchTransfer));
        assert_eq!(status(&wallet, idx2), TransferStatus::WaitingConfirmations);
    }

    #[test]
    fn get_tx_confirmations_inconsistent_height() {
        let txid = "22".repeat(32);
        let url = fake_esplora(|p: &str| {
            match p {
            p if p.ends_with("/status") => (
                "200 OK",
                br#"{"confirmed":true,"block_height":101,"block_hash":"0000000000000000000000000000000000000000000000000000000000000000","block_time":1600000000}"#.to_vec(),
            ),
            "/blocks/tip/height" => ("200 OK", b"100".to_vec()),
            _ => ("404 Not Found", vec![]),
        }
        });
        assert_eq!(
            block_on(
                crate::utils::build_indexer(&url)
                    .unwrap()
                    .get_tx_confirmations(&txid)
            ),
            Err(Error::Indexer {
                details: s!("indexer reported a transaction height greater than the chain tip")
            })
        );
    }

    #[test]
    fn output_spent_on_chain_needs_a_confirmed_spend() {
        let txid = "22".repeat(32);
        let spent_on_chain = |body: &'static str| {
            let path = format!("/tx/{txid}/outspend/1");
            let url = fake_esplora(move |p: &str| {
                if p == path {
                    ("200 OK", body.as_bytes().to_vec())
                } else {
                    ("404 Not Found", vec![])
                }
            });
            let outpoint = BdkOutPoint {
                txid: Txid::from_str(&txid).unwrap(),
                vout: 1,
            };
            block_on(
                crate::utils::build_indexer(&url)
                    .unwrap()
                    .output_spent_on_chain(&outpoint),
            )
            .unwrap()
        };
        assert!(spent_on_chain(
            r#"{"spent":true,"txid":"2222222222222222222222222222222222222222222222222222222222222222","vin":0,"status":{"confirmed":true,"block_height":95,"block_hash":"0000000000000000000000000000000000000000000000000000000000000000","block_time":1600000000}}"#
        ));
        assert!(!spent_on_chain(
            r#"{"spent":true,"txid":"2222222222222222222222222222222222222222222222222222222222222222","vin":0,"status":{"confirmed":false}}"#
        ));
        assert!(!spent_on_chain(r#"{"spent":false}"#));
    }

    #[test]
    fn indexer_retries_after_pauses() {
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        let url = fake_esplora(move |_: &str| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            ("503 Service Unavailable", vec![])
        });
        let start = std::time::Instant::now();
        let result = block_on(crate::utils::build_indexer(&url).unwrap().block_hash(0));
        assert!(result.is_err());
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            crate::utils::INDEXER_RETRIES as usize + 1
        );
        // esplora-client pauses 256 ms, then doubles the pause.
        assert!(start.elapsed() >= Duration::from_millis(256 + 512 + 1024));
    }

    #[test]
    fn up_to_allocatable_above_u8_max() {
        let (mut wallet, online) = setup();
        for vout in 0..256 {
            seed_txo(&wallet, &"11".repeat(32), vout);
        }
        for exact in [false, true] {
            assert_eq!(
                block_on(wallet.create_utxos_begin(
                    online.clone(),
                    true,
                    exact,
                    Some(1),
                    None,
                    1,
                    true,
                    false
                )),
                Err(Error::AllocationsAlreadyAvailable)
            );
        }
    }

    #[test]
    #[should_panic(expected = "known circulating supply plus inflation cannot exceed u64::MAX")]
    fn add_inflation_past_u64_max() {
        add_inflation(&u64::MAX.to_string(), 1);
    }

    #[test]
    #[should_panic(expected = "total input BTC value cannot exceed u64::MAX")]
    fn select_rgb_inputs_input_btc_past_u64_max() {
        let (wallet, _) = setup();
        let unspents = (0..2)
            .map(|vout| LocalUnspent {
                utxo: DbTxo {
                    idx: vout as i32 + 1,
                    txid: "33".repeat(32),
                    vout,
                    btc_amount: u64::MAX.to_string(),
                    spent: false,
                    exists: true,
                    pending_witness: false,
                },
                rgb_allocations: vec![LocalRgbAllocation {
                    asset_id: Some(s!("asset")),
                    assignment: Assignment::Fungible(1),
                    status: TransferStatus::Settled,
                    incoming: true,
                    txo_spent: false,
                }],
                pending_blinded: 0,
            })
            .collect();
        let needed = AssignmentsCollection {
            fungible: 2,
            ..Default::default()
        };
        let _ = wallet._select_rgb_inputs(
            s!("asset"),
            &needed,
            unspents,
            &mut SelectedInputs::default(),
            MAX_UTXO_ASSET_ALLOCATIONS,
        );
    }

    #[test]
    fn create_utxos_input_sum_past_u64_max() {
        let (mut wallet, online) = setup();
        fund_vanilla_outputs(&mut wallet, &[u64::MAX, 1]);
        let res =
            block_on(wallet.create_utxos_begin(online, false, false, None, None, 1, true, false));
        assert_eq!(
            res,
            Err(Error::Internal {
                details: s!("total UTXO value cannot exceed u64::MAX")
            })
        );
    }

    fn unspent_with(vout: u32, allocations: &[(&str, u64, TransferStatus)]) -> LocalUnspent {
        LocalUnspent {
            utxo: DbTxo {
                idx: vout as i32 + 1,
                txid: "33".repeat(32),
                vout,
                btc_amount: s!("1000"),
                spent: false,
                exists: true,
                pending_witness: false,
            },
            rgb_allocations: allocations
                .iter()
                .map(|(asset_id, amount, status)| LocalRgbAllocation {
                    asset_id: Some(asset_id.to_string()),
                    assignment: Assignment::Fungible(*amount),
                    status: *status,
                    incoming: true,
                    txo_spent: false,
                })
                .collect(),
            pending_blinded: 0,
        }
    }

    /// Six settled allocations of `asset_id` that sum to `sum`.
    fn six_summing_to(asset_id: &str, sum: u64) -> Vec<(&str, u64, TransferStatus)> {
        let mut allocations = vec![(asset_id, sum - 5, TransferStatus::Settled)];
        allocations.extend([(asset_id, 1, TransferStatus::Settled); 5]);
        allocations
    }

    fn fungible(amount: u64) -> AssignmentsCollection {
        AssignmentsCollection {
            fungible: amount,
            ..Default::default()
        }
    }

    fn vouts(spend: &AssetSpend) -> HashSet<u32> {
        spend.input_outpoints.iter().map(|o| o.vout).collect()
    }

    fn utxo_slot(vout: u32) -> Option<ChangeDestination> {
        Some(ChangeDestination::Utxo(
            unspent_with(vout, &[]).utxo.outpoint(),
        ))
    }

    fn take(slots: &mut ChangeSlots, asset_id: &str, amount: u128) -> Option<ChangeDestination> {
        let taken = slots.take(asset_id, amount, false);
        // a pre-existing UTXO gives its outpoint, the BTC change output none
        if let Some((destination, outpoint)) = &taken {
            assert_eq!(
                outpoint.is_some(),
                *destination != ChangeDestination::BtcChange
            );
        }
        taken.map(|(destination, _)| destination)
    }

    #[test]
    fn change_slots_count_held_allocations_and_invoices() {
        let mut u0 = unspent_with(
            0,
            &[
                ("b", 1, TransferStatus::Settled),
                ("b", 1, TransferStatus::Failed),
            ],
        );
        u0.pending_blinded = 1;
        let mut slots = ChangeSlots::new(false, &[u0, unspent_with(1, &[])], 3, 10);
        assert_eq!(take(&mut slots, "a", 1), utxo_slot(0));
        for _ in 0..3 {
            assert_eq!(take(&mut slots, "a", 1), utxo_slot(1));
        }
        assert_eq!(take(&mut slots, "a", 1), None);

        // a full UTXO gets no slot
        let u2 = unspent_with(2, &[("c", 1, TransferStatus::Settled); 4]);
        let mut slots = ChangeSlots::new(false, &[u2, unspent_with(3, &[])], 3, 10);
        for _ in 0..3 {
            assert_eq!(take(&mut slots, "a", 1), utxo_slot(3));
        }
        assert_eq!(take(&mut slots, "a", 1), None);
    }

    fn take_mint_right(slots: &mut ChangeSlots, asset_id: &str) -> Option<ChangeDestination> {
        slots
            .take(asset_id, 0, true)
            .map(|(destination, _)| destination)
    }

    #[test]
    fn change_slots_hold_one_mint_right() {
        let mut u0 = unspent_with(0, &[("a", 0, TransferStatus::Settled)]);
        u0.rgb_allocations[0].assignment = Assignment::MintRight;
        let new_slots = || ChangeSlots::new(true, &[u0.clone(), unspent_with(1, &[])], 10, 10);
        let mut slots = new_slots();
        assert_eq!(
            take_mint_right(&mut slots, "a"),
            Some(ChangeDestination::BtcChange)
        );
        assert_eq!(take_mint_right(&mut slots, "a"), utxo_slot(1));
        assert_eq!(take_mint_right(&mut slots, "a"), None);
        assert_eq!(
            take_mint_right(&mut slots, "b"),
            Some(ChangeDestination::BtcChange)
        );
        assert_eq!(take(&mut slots, "a", 5), Some(ChangeDestination::BtcChange));

        // an unpaid invoice for a mint right reserves its UTXO
        let mut slots = new_slots();
        slots.add_mint_right_invoices("a", &HashSet::from([unspent_with(1, &[]).utxo.outpoint()]));
        assert_eq!(
            take_mint_right(&mut slots, "a"),
            Some(ChangeDestination::BtcChange)
        );
        assert_eq!(take_mint_right(&mut slots, "a"), None);
    }

    #[test]
    fn change_slots_respect_the_bundle_limit() {
        let u0 = unspent_with(
            0,
            &[
                ("a", 1, TransferStatus::Settled),
                ("a", 1, TransferStatus::Settled),
            ],
        );
        let mut slots = ChangeSlots::new(false, &[u0, unspent_with(1, &[])], 10, 2);
        assert_eq!(take(&mut slots, "a", 1), utxo_slot(1));
        assert_eq!(take(&mut slots, "b", 1), utxo_slot(0));
    }

    #[test]
    fn change_slots_respect_the_u64_amount() {
        let u0 = unspent_with(0, &[("a", u64::MAX - 1, TransferStatus::Settled)]);
        let mut slots = ChangeSlots::new(false, &[u0, unspent_with(1, &[])], 10, 10);
        assert_eq!(take(&mut slots, "a", 2), utxo_slot(1));
        assert_eq!(take(&mut slots, "a", 1), utxo_slot(0));
        // a right holds no amount, so it still fits
        assert_eq!(take(&mut slots, "a", 0), utxo_slot(0));
        assert_eq!(take(&mut slots, "a", 1), utxo_slot(1));
    }

    #[test]
    fn select_rgb_inputs_skips_utxos_past_the_bundle_limit() {
        let (wallet, _) = setup();
        let unspents = vec![
            unspent_with(0, &six_summing_to("asset", 33_000)),
            unspent_with(1, &six_summing_to("asset", 34_000)),
            unspent_with(2, &[("asset", 50_000, TransferStatus::Settled)]),
        ];
        let spend = wallet
            ._select_rgb_inputs(
                s!("asset"),
                &fungible(40_000),
                unspents,
                &mut SelectedInputs::default(),
                10,
            )
            .unwrap();
        assert_eq!(vouts(&spend), HashSet::from([0, 2]));

        // failed allocations do not count
        let mut allocations = vec![("asset", 1, TransferStatus::Failed); 10];
        allocations.push(("asset", 1, TransferStatus::Settled));
        let spend = wallet
            ._select_rgb_inputs(
                s!("asset"),
                &fungible(1),
                vec![unspent_with(0, &allocations)],
                &mut SelectedInputs::default(),
                10,
            )
            .unwrap();
        assert_eq!(vouts(&spend), HashSet::from([0]));
    }

    #[test]
    fn select_rgb_inputs_counts_utxos_selected_for_other_assets() {
        let (wallet, _) = setup();
        let mut u1 = six_summing_to("y", 60);
        u1.push(("x", 100, TransferStatus::Settled));
        let unspents = vec![
            unspent_with(0, &u1),
            unspent_with(1, &six_summing_to("y", 30)),
        ];
        let u1_outpoint = unspents[0].utxo.outpoint();
        let select = |asset_id: &str, amount, selected: &mut SelectedInputs| {
            vouts(
                &wallet
                    ._select_rgb_inputs(
                        asset_id.to_string(),
                        &fungible(amount),
                        unspents.clone(),
                        selected,
                        10,
                    )
                    .unwrap(),
            )
        };

        let mut selected = SelectedInputs::default();
        assert_eq!(select("x", 100, &mut selected), HashSet::from([0]));
        assert_eq!(select("y", 50, &mut selected), HashSet::from([0]));

        let mut selected = SelectedInputs::default();
        assert_eq!(select("y", 50, &mut selected), HashSet::from([0]));
        assert_eq!(selected.outpoints, HashSet::from([u1_outpoint]));
        assert_eq!(select("x", 100, &mut selected), HashSet::from([0]));

        // a retry keeps the UTXOs selected for other assets
        let unspents = vec![
            unspent_with(0, &six_summing_to("y", 60)),
            unspent_with(1, &six_summing_to("y", 30)),
            unspent_with(2, &[("x", 100, TransferStatus::Settled)]),
        ];
        let y_outpoint = unspents[0].utxo.outpoint();
        let x_outpoint = unspents[2].utxo.outpoint();
        let mut selected = SelectedInputs::default();
        let mut select = |asset_id: &str, amount| {
            vouts(
                &wallet
                    ._select_rgb_inputs(
                        asset_id.to_string(),
                        &fungible(amount),
                        unspents.clone(),
                        &mut selected,
                        10,
                    )
                    .unwrap(),
            )
        };
        assert_eq!(select("x", 100), HashSet::from([2]));
        assert_eq!(select("y", 50), HashSet::from([0]));
        assert_eq!(selected.outpoints, HashSet::from([x_outpoint, y_outpoint]));
        assert_eq!(
            selected.allocations,
            HashMap::from([(s!("x"), (1, 100)), (s!("y"), (6, 60))])
        );
    }

    #[test]
    fn select_rgb_inputs_sorts_by_the_settled_amount_of_the_asset() {
        let (wallet, _) = setup();
        let select = |unspents, amount| {
            vouts(
                &wallet
                    ._select_rgb_inputs(
                        s!("a"),
                        &fungible(amount),
                        unspents,
                        &mut SelectedInputs::default(),
                        MAX_UTXO_ASSET_ALLOCATIONS,
                    )
                    .unwrap(),
            )
        };
        // other assets do not count
        let unspents = vec![
            unspent_with(
                0,
                &[
                    ("a", 10, TransferStatus::Settled),
                    ("b", u64::MAX, TransferStatus::Settled),
                ],
            ),
            unspent_with(1, &[("a", 20, TransferStatus::Settled)]),
        ];
        assert_eq!(select(unspents.clone(), 10), HashSet::from([0]));
        // other assets do not count for inflation rights
        let rights = unspents
            .into_iter()
            .map(|mut u| {
                for a in &mut u.rgb_allocations {
                    a.assignment = Assignment::InflationRight(a.assignment.main_amount());
                }
                u
            })
            .collect();
        let needed = AssignmentsCollection {
            inflation: 10,
            ..Default::default()
        };
        let spend = wallet
            ._select_rgb_inputs(
                s!("a"),
                &needed,
                rights,
                &mut SelectedInputs::default(),
                MAX_UTXO_ASSET_ALLOCATIONS,
            )
            .unwrap();
        assert_eq!(vouts(&spend), HashSet::from([0]));
        // pending amounts do not count
        let unspents = vec![
            unspent_with(
                0,
                &[
                    ("a", 5, TransferStatus::Settled),
                    ("a", 1000, TransferStatus::WaitingConfirmations),
                ],
            ),
            unspent_with(1, &[("a", 8, TransferStatus::Settled)]),
        ];
        assert_eq!(select(unspents, 5), HashSet::from([0]));
    }

    #[test]
    fn select_rgb_inputs_skips_amounts_past_u64_max() {
        let (wallet, _) = setup();
        let unspents = vec![
            unspent_with(0, &[("a", u64::MAX - 1, TransferStatus::Settled)]),
            unspent_with(1, &[("a", 2, TransferStatus::Settled)]),
        ];
        let res = wallet._select_rgb_inputs(
            s!("a"),
            &fungible(u64::MAX),
            unspents,
            &mut SelectedInputs::default(),
            MAX_UTXO_ASSET_ALLOCATIONS,
        );
        assert!(matches!(
            res,
            Err(Error::InsufficientAssignments { available, .. })
                if available.fungible == u64::MAX - 1
        ));
        let unspents = vec![
            unspent_with(0, &[("a", 66, TransferStatus::Settled)]),
            unspent_with(1, &[("a", u64::MAX, TransferStatus::Settled)]),
        ];
        let spend = wallet
            ._select_rgb_inputs(
                s!("a"),
                &fungible(u64::MAX - 1),
                unspents,
                &mut SelectedInputs::default(),
                MAX_UTXO_ASSET_ALLOCATIONS,
            )
            .unwrap();
        assert_eq!(vouts(&spend), HashSet::from([1]));
    }

    #[test]
    fn max_input_allocations_leaves_one_slot_for_a_burn() {
        assert_eq!(
            Wallet::max_input_allocations(&TypeOfTransition::Burn),
            MAX_UTXO_ASSET_ALLOCATIONS - 1
        );
        for transition in [
            TypeOfTransition::Transfer,
            TypeOfTransition::Inflate,
            TypeOfTransition::Link,
            TypeOfTransition::Mint,
        ] {
            assert_eq!(
                Wallet::max_input_allocations(&transition),
                MAX_UTXO_ASSET_ALLOCATIONS
            );
        }
    }

    #[test]
    fn fail_transfers_fails_waiting_broadcast_only_once_expired() {
        let (_, txid) = dummy_psbt();
        let (mut wallet, online) = setup_at(&fake_esplora(esplora_route(None)));
        let now = now().unix_timestamp();
        let seed = |wallet: &Wallet, expiration| {
            seed_batch(
                wallet,
                &txid,
                TransferStatus::WaitingBroadcast,
                true,
                Some(expiration),
            )
        };

        let live = seed(&wallet, i64::MAX);
        let res = block_on(wallet.fail_transfers(online.clone(), Some(live), false, true));
        assert_eq!(res, Err(Error::CannotFailBatchTransfer));
        let res = block_on(wallet.fail_transfers(online.clone(), None, false, true));
        assert_eq!(res, Ok(false));
        assert_eq!(status(&wallet, live), TransferStatus::WaitingBroadcast);
        assert_eq!(last_operation(&wallet), None);

        let expired = seed(&wallet, now - 1);
        let res = block_on(wallet.fail_transfers(online.clone(), Some(expired), false, true));
        assert_eq!(res, Ok(true));
        assert_eq!(status(&wallet, expired), TransferStatus::Failed);
        let failed = last_operation(&wallet).unwrap();

        let expired = seed(&wallet, now - 1);
        let res = block_on(wallet.fail_transfers(online, None, false, true));
        assert_eq!(res, Ok(true));
        assert_eq!(status(&wallet, expired), TransferStatus::Failed);
        assert_eq!(status(&wallet, live), TransferStatus::WaitingBroadcast);
        assert!(last_operation(&wallet).unwrap() > failed);
    }

    #[test]
    fn wait_ack_fails_expired_send_without_broadcast() {
        let (psbt, txid) = dummy_psbt();
        let (mut wallet, online) = setup();
        let mut server = mockito::Server::new();
        let _ack = rpc_mock(&mut server, "ack.get", ACK_GET_EMPTY);
        let now = now().unix_timestamp();
        let idx = seed_outgoing(
            &wallet,
            &txid,
            TransferStatus::WaitingCounterparty,
            Some(now - 1),
            None,
            &server.url(),
            Some(true),
        );
        wallet.transfer_artifacts.insert(
            txid.clone(),
            TransferArtifacts {
                signed_tx: Some(raw_tx(&psbt)),
                ..artifacts(BTreeMap::new())
            },
        );
        let res = block_on(wallet.refresh(online, None, vec![], true)).unwrap();
        assert_eq!(
            res[&idx],
            RefreshedTransfer {
                updated_status: Some(TransferStatus::Failed),
                failure: None,
            }
        );
        assert_eq!(status(&wallet, idx), TransferStatus::Failed);
    }

    #[test]
    fn donation_signed_tx_needs_every_input_signed() {
        use bdk_wallet::bitcoin::{ScriptBuf, TxIn, Witness};
        let (psbt, _) = dummy_psbt();
        let mut tx = Psbt::from_str(&psbt).unwrap().unsigned_tx;
        let signed = TxIn {
            witness: Witness::from_slice(&[[1u8]]),
            ..Default::default()
        };

        tx.input = vec![];
        assert_eq!(Wallet::donation_signed_tx(&tx), None);
        tx.input = vec![TxIn::default()];
        assert_eq!(Wallet::donation_signed_tx(&tx), None);
        tx.input = vec![signed.clone()];
        assert_eq!(Wallet::donation_signed_tx(&tx), Some(tx.clone()));
        tx.input = vec![TxIn {
            script_sig: ScriptBuf::from_bytes(vec![1]),
            ..Default::default()
        }];
        assert_eq!(Wallet::donation_signed_tx(&tx), Some(tx.clone()));
        tx.input = vec![signed, TxIn::default()];
        assert_eq!(Wallet::donation_signed_tx(&tx), None);
    }

    const ERROR_BODY: &str =
        r#"{"jsonrpc":"2.0","id":null,"error":{"code":-104,"message":"not found"}}"#;

    fn proxy_error(code: i64) -> JsonRpcError {
        JsonRpcError {
            code,
            message: s!("msg"),
            data: None,
        }
    }

    fn ack_get_body(seed: [u8; 32], ack: bool) -> String {
        let sk = ed25519_from_seed(&seed);
        let digest = Wallet::ack_digest("transfer", ack, &"00".repeat(32));
        let sig = hex::encode(sign_ed25519(&sk, &digest));
        format!(
            r#"{{"jsonrpc":"2.0","id":null,"result":{{"acks":{{"transfer":{ack}}},"signatures":{{"transfer":"{sig}"}}}}}}"#
        )
    }

    // the sender proxy's ack.clean response decides whether a deliberate fail can proceed
    #[test]
    fn clean_ack_outcome_decisions() {
        // the signed TXs were revoked
        assert!(matches!(
            clean_ack_outcome(None).unwrap(),
            CleanAckOutcome::Revoked
        ));
        // the proxy never had or no longer has the operation
        assert!(matches!(
            clean_ack_outcome(Some(proxy_error(-104))).unwrap(),
            CleanAckOutcome::Unknown
        ));
        // all the recipients already ACKed (-107): the TX may be in a recipient's hands
        assert!(matches!(
            clean_ack_outcome(Some(proxy_error(-107))).unwrap(),
            CleanAckOutcome::Released
        ));
        // any other response is surfaced rather than read as "nothing to revoke"
        assert!(matches!(
            clean_ack_outcome(Some(proxy_error(-502))).unwrap_err(),
            Error::InvalidEndpointAuthSignature
        ));
        assert!(matches!(
            clean_ack_outcome(Some(proxy_error(-500))).unwrap_err(),
            Error::Proxy { .. }
        ));
    }

    // only a lost operation is tolerated when polling ack.get
    #[test]
    fn check_get_ack_error_decisions() {
        assert!(check_get_ack_error(proxy_error(-104)).is_ok());
        assert!(matches!(
            check_get_ack_error(proxy_error(-502)).unwrap_err(),
            Error::InvalidEndpointAuthSignature
        ));
        assert!(matches!(
            check_get_ack_error(proxy_error(-500)).unwrap_err(),
            Error::Proxy { .. }
        ));
        // not a valid answer to ack.get: not to be mistaken for a batch settled as untrusted
        let err = JsonRpcError {
            code: -503,
            message: s!("invalid signature"),
            data: Some(serde_json::json!({ "fields": ["signature"] })),
        };
        assert_eq!(
            check_get_ack_error(err),
            Err(Error::Proxy {
                details: s!("invalid signature: signature")
            })
        );
    }

    #[test]
    fn decrypt_blob_with_shared_key_checks_the_hash() {
        let plaintext = b"consignment".to_vec();
        let hash = hex::encode(sha256_digest(&plaintext));
        let wrong_hash = "00".repeat(32);
        let pk = hex::encode(recipient_pubkey());
        let (sym_key, hash_raw) = Wallet::shared_key_and_hash(&OPERATION_SEED, &pk, &hash).unwrap();
        let encrypted = encrypt_blob(&plaintext, &sym_key, &hash_raw).unwrap();
        let decrypt = |raw: &[u8], encryption, hash: &str| {
            Wallet::decrypt_blob_with_shared_key(
                raw.to_vec(),
                encryption,
                &OPERATION_SEED,
                &pk,
                hash,
            )
        };
        // Optional takes the encrypted form and falls back to plaintext
        assert_eq!(
            decrypt(&encrypted, Encryption::Optional, &hash),
            Ok(plaintext.clone())
        );
        assert_eq!(
            decrypt(&plaintext, Encryption::Optional, &hash),
            Ok(plaintext.clone())
        );
        assert!(decrypt(&plaintext, Encryption::Required, &hash).is_err());
        // a plaintext that does not match the hash is refused
        for encryption in [Encryption::Unsupported, Encryption::Optional] {
            assert_eq!(
                decrypt(&plaintext, encryption, &wrong_hash),
                Err(Error::HashMismatch)
            );
        }
    }

    #[test]
    fn find_invoice_transfer_checks_the_sender_pubkey() {
        let (wallet, _) = setup();
        let mut server = mockito::Server::new();
        let invoice = invoice_id("recipient", &hex::encode(recipient_pubkey()));
        let sender_pk = hex::encode(
            ed25519_from_seed(&OPERATION_SEED)
                .verifying_key()
                .to_bytes(),
        );
        let valid = transfer_id(&invoice, &sender_pk);
        let retrieved = "0".repeat(64);
        let failing = format!("{}1", "0".repeat(63));
        let forging = format!("{}2", "0".repeat(63));
        let _list = rpc_mock(
            &mut server,
            "transfer.list",
            &format!(
                r#"{{"jsonrpc":"2.0","id":null,"result":{{"0":"pending","{retrieved}":"retrieved","{failing}":"pending","{forging}":"pending","{valid}":"pending"}}}}"#
            ),
        );
        let body = format!(
            r#"{{"jsonrpc":"2.0","id":null,"result":{{"consignment":"","sender_transport_endpoint":"","sender_pk":"{sender_pk}","consignment_hash":"","batch":false}}}}"#
        );
        // "0" and the retrieved transfer are not fetched. The next lookup fails.
        // The one after it does not match its sender pubkey.
        let invalid = server
            .mock("POST", "/")
            .match_body(mockito::Matcher::Regex(s!(r#""transfer_id":"0""#)))
            .expect(0)
            .create();
        let skipped = server
            .mock("POST", "/")
            .match_body(mockito::Matcher::Regex(format!(
                r#""transfer_id":"{retrieved}""#
            )))
            .expect(0)
            .create();
        let failed = rpc_mock(
            &mut server,
            &format!(r#""transfer_id":"{failing}""#),
            INTERNAL_ERROR,
        );
        let forged = rpc_mock(&mut server, &format!(r#""transfer_id":"{forging}""#), &body);
        let genuine = rpc_mock(&mut server, &format!(r#""transfer_id":"{valid}""#), &body);
        let (tid, res) =
            block_on(wallet.find_invoice_transfer(&server.url(), &invoice, &RECIPIENT_SEED))
                .unwrap()
                .unwrap();
        assert_eq!(tid, valid);
        assert_eq!(res.sender_pk, sender_pk);
        invalid.assert();
        skipped.assert();
        failed.assert();
        forged.assert();
        genuine.assert();
    }

    #[test]
    fn list_proxy_invoice_transfers_keeps_all_states_sorted() {
        let (wallet, _) = setup();
        let mut server = mockito::Server::new();
        let a64 = "a".repeat(64);
        let b64 = "b".repeat(64);
        let body = format!(
            r#"{{"jsonrpc":"2.0","id":null,"result":{{"{b64}":"retrieved","{a64}":"pending"}}}}"#
        );
        let _mock = rpc_mock(&mut server, "transfer.list", &body);
        let url = server.url();
        assert_eq!(
            block_on(wallet.list_proxy_invoice_transfers(&url, "iid", &RECIPIENT_SEED)).unwrap(),
            Some(vec![
                (a64, ProxyTransferState::Pending),
                (b64, ProxyTransferState::Retrieved)
            ])
        );
    }

    #[test]
    fn proxy_seal_blinding_checks_the_keys() {
        let expected = derive_shared(
            &ed25519_from_seed(&RECIPIENT_SEED),
            &ed25519_from_seed(&OPERATION_SEED).verifying_key(),
        )
        .unwrap()
        .seal_blinding;
        assert_eq!(
            Wallet::proxy_seal_blinding(&RECIPIENT_SEED, &sender_pk()).unwrap(),
            Some(expected)
        );
        assert_eq!(
            Wallet::proxy_seal_blinding(&RECIPIENT_SEED, "zz").unwrap(),
            None
        );
        assert_eq!(
            Wallet::proxy_seal_blinding(&RECIPIENT_SEED, "00").unwrap(),
            None
        );
        assert!(matches!(
            Wallet::proxy_seal_blinding(&[8; 31], &sender_pk()),
            Err(Error::Internal { .. })
        ));
    }

    #[test]
    fn release_transfer_data_picks_the_call() {
        let (wallet, _) = setup();
        let mut server = mockito::Server::new();
        let tid = "0".repeat(64);
        for (delete, method, message) in [
            (true, "transfer.delete", delete_transfer_message(&tid)),
            (
                false,
                "transfer.retrieved",
                transfer_retrieved_message(&tid),
            ),
        ] {
            let sig = hex::encode(sign_ed25519(
                &ed25519_from_seed(&RECIPIENT_SEED),
                &sha256_digest(message.as_bytes()),
            ));
            let mock = server
                .mock("POST", "/")
                .match_body(mockito::Matcher::PartialJsonString(format!(
                    r#"{{"method":"{method}","params":{{"transfer_id":"{tid}","signature":"{sig}"}}}}"#
                )))
                .with_header("content-type", "application/json")
                .with_body(TRUE_BODY)
                .create();
            block_on(wallet.release_transfer_data(&server.url(), &tid, &RECIPIENT_SEED, delete));
            mock.assert();
        }
    }

    // A witness receive waiting for its consignment on the recipient proxies `endpoints`.
    fn seed_proxy_receive(wallet: &mut Wallet, endpoints: &[String]) -> (i32, String) {
        let rid = recipient_id_from_script_buf(new_script(wallet), BitcoinNetwork::Regtest);
        let expiration = now().unix_timestamp() + 3600;
        let status = TransferStatus::WaitingCounterparty;
        let idx = seed_batch(wallet, &"44".repeat(32), status, true, Some(expiration));
        let mut batch = DbBatchTransferActMod {
            idx: ActiveValue::Set(idx),
            operation_secret_key: ActiveValue::Set(Some(RECIPIENT_SEED.to_vec())),
            ..Default::default()
        };
        wallet.database.update_batch_transfer(&mut batch).unwrap();
        let transfer = batch_transfer_row(wallet, idx);
        let mut updated: DbTransferActMod = transfer.clone().into();
        updated.recipient_type = ActiveValue::Set(Some(RecipientTypeFull::Witness { vout: None }));
        updated.recipient_id = ActiveValue::Set(Some(rid.clone()));
        updated.recipient_pubkey = ActiveValue::Set(Some(recipient_pubkey()));
        wallet.database.update_transfer(&mut updated).unwrap();
        for endpoint in endpoints {
            wallet
                .save_transfer_transport_endpoint(
                    transfer.idx,
                    &LocalTransportEndpoint {
                        transport_type: TransportType::JsonRpc,
                        endpoint: endpoint.clone(),
                        used: false,
                        usable: true,
                    },
                )
                .unwrap();
        }
        (idx, rid)
    }

    // Give the receive of `idx` a known transfer ID, found on its last proxy.
    fn mark_transfer_found(wallet: &Wallet, idx: i32, rid: &str) {
        let transfer = batch_transfer_row(wallet, idx);
        let mut updated: DbTransferActMod = transfer.clone().into();
        updated.proxy_transfer_id = ActiveValue::Set(Some(valid_tid(rid)));
        wallet.database.update_transfer(&mut updated).unwrap();
        let ttes = wallet
            .database
            .get_transfer_transport_endpoints_data(transfer.idx);
        let mut tte: DbTransferTransportEndpointActMod = ttes.unwrap().pop().unwrap().0.into();
        tte.used = ActiveValue::Set(true);
        wallet
            .database
            .update_transfer_transport_endpoint(&mut tte)
            .unwrap();
    }

    // The receive is unchanged and still waits for its consignment.
    fn assert_pending(wallet: &Wallet, idx: i32, res: &RefreshResult) {
        assert_eq!(res[&idx].updated_status, None);
        assert_eq!(status(wallet, idx), TransferStatus::WaitingCounterparty);
        let batch = wallet
            .database
            .iter_batch_transfers()
            .unwrap()
            .into_iter()
            .find(|bt| bt.idx == idx)
            .unwrap();
        assert_eq!(batch.operation_secret_key, Some(RECIPIENT_SEED.to_vec()));
        assert!(ttes_used(wallet, idx).iter().all(|used| !used));
    }

    fn sender_pk() -> String {
        hex::encode(
            ed25519_from_seed(&OPERATION_SEED)
                .verifying_key()
                .to_bytes(),
        )
    }

    fn valid_tid(rid: &str) -> String {
        transfer_id(
            &invoice_id(rid, &hex::encode(recipient_pubkey())),
            &sender_pk(),
        )
    }

    // A consignment that cannot be decrypted, sent from a sender proxy on `server`.
    fn consignment_body(server: &mockito::ServerGuard) -> String {
        format!(
            r#"{{"jsonrpc":"2.0","id":null,"result":{{"consignment":"AAAA","sender_transport_endpoint":"rpc://{}/json-rpc","sender_pk":"{}","consignment_hash":"{}","batch":false}}}}"#,
            server.host_with_port(),
            sender_pk(),
            "00".repeat(32)
        )
    }

    fn nack_mock(server: &mut mockito::ServerGuard) -> mockito::Mock {
        server
            .mock("POST", "/json-rpc")
            .match_body(mockito::Matcher::Regex(s!("ack.post")))
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":null,"result":{"result":true}}"#)
            .create()
    }

    fn list_body(tid: &str) -> String {
        format!(r#"{{"jsonrpc":"2.0","id":null,"result":{{"{tid}":"pending"}}}}"#)
    }

    const EMPTY_LIST: &str = r#"{"jsonrpc":"2.0","id":null,"result":{}}"#;
    const INTERNAL_ERROR: &str =
        r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32603,"message":"internal"}}"#;

    #[test]
    fn receive_lookup_empty_answer_stays_pending() {
        let (mut wallet, online) = setup();
        let mut server = mockito::Server::new();
        let (idx, rid) = seed_proxy_receive(&mut wallet, &[server.url()]);
        let not_reserved = r#"{"jsonrpc":"2.0","id":null,"error":{"code":-101,"message":"x"}}"#;
        let gone = r#"{"jsonrpc":"2.0","id":null,"error":{"code":-400,"message":"x"}}"#;
        let answers = [
            (EMPTY_LIST.to_string(), None),
            (not_reserved.to_string(), None),
            (list_body(&valid_tid(&rid)), Some(gone)),
        ];
        for (list, consignment) in answers {
            let list = rpc_mock(&mut server, "transfer.list", &list);
            let consignment = consignment.map(|b| rpc_mock(&mut server, "consignment.get", b));
            let res = block_on(wallet.refresh(online.clone(), None, vec![], true)).unwrap();
            assert!(res[&idx].failure.is_none());
            assert_pending(&wallet, idx, &res);
            list.assert();
            list.remove();
            if let Some(consignment) = consignment {
                consignment.assert();
                consignment.remove();
            }
        }
    }

    #[test]
    fn receive_lookup_failures_keep_the_receive_pending() {
        let check = |url: String, mocks: &[(&str, String, usize)], expected: fn(&Error) -> bool| {
            let (mut wallet, online) = setup();
            let mut server = mockito::Server::new();
            let url = if url.is_empty() { server.url() } else { url };
            let (idx, _) = seed_proxy_receive(&mut wallet, &[url.clone()]);
            let _mocks: Vec<_> = mocks
                .iter()
                .map(|(method, body, status)| {
                    server
                        .mock("POST", "/")
                        .match_body(mockito::Matcher::Regex(method.to_string()))
                        .with_status(*status)
                        .with_header("content-type", "application/json")
                        .with_body(body)
                        .create()
                })
                .collect();
            let res = block_on(wallet.refresh(online.clone(), None, vec![], true)).unwrap();
            let failure = res[&idx].failure.as_ref().unwrap();
            assert!(expected(failure), "{failure:?}");
            assert!(matches!(
                failure,
                Error::ProxyTimeout { endpoint, .. }
                    | Error::ProxyUnreachable { endpoint, .. }
                    | Error::ProxyHttpError { endpoint, .. }
                    | Error::ProxyJsonRpcError { endpoint, .. }
                    | Error::ProxyInvalidResponse { endpoint, .. } if *endpoint == url
            ));
            assert_pending(&wallet, idx, &res);
            // fail_transfers takes the failed lookup as no transfer
            let res = block_on(wallet.fail_transfers(online, Some(idx), false, true));
            assert_eq!(res, Ok(true));
            assert_eq!(status(&wallet, idx), TransferStatus::Failed);
        };
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let silent_url = format!("http://{}", silent.local_addr().unwrap());
        check(silent_url, &[], |e| matches!(e, Error::ProxyTimeout { .. }));
        check(ENDPOINT.to_string(), &[], |e| {
            matches!(e, Error::ProxyUnreachable { .. })
        });

        let list = ("transfer.list", INTERNAL_ERROR.to_string(), 200);
        check(String::new(), &[list], |e| {
            matches!(
                e,
                Error::ProxyJsonRpcError {
                    json_rpc_code: -32603,
                    ..
                }
            )
        });
        let list = ("transfer.list", s!(r#"{"result":"nope"}"#), 200);
        check(String::new(), &[list], |e| {
            matches!(e, Error::ProxyInvalidResponse { .. })
        });
        let list = ("transfer.list", s!("unavailable"), 503);
        check(String::new(), &[list], |e| {
            matches!(e, Error::ProxyHttpError { status: 503, .. })
        });
        let list = ("transfer.list", list_body(&"0".repeat(64)), 200);
        let consignment = ("consignment.get", INTERNAL_ERROR.to_string(), 200);
        check(String::new(), &[list, consignment], |e| {
            matches!(
                e,
                Error::ProxyJsonRpcError {
                    json_rpc_code: -32603,
                    ..
                }
            )
        });
    }

    #[test]
    fn receive_lookup_uses_a_second_proxy() {
        // the second proxy answers with no transfer
        let (mut wallet, online) = setup();
        let mut server = mockito::Server::new();
        let (idx, _) = seed_proxy_receive(&mut wallet, &[ENDPOINT.to_string(), server.url()]);
        let list = rpc_mock(&mut server, "transfer.list", EMPTY_LIST);
        let res = block_on(wallet.refresh(online, None, vec![], true)).unwrap();
        assert!(matches!(
            &res[&idx].failure,
            Some(Error::ProxyUnreachable { endpoint, .. }) if endpoint == ENDPOINT
        ));
        assert_pending(&wallet, idx, &res);
        list.assert();

        // the second proxy has the transfer
        let (mut wallet, online) = setup();
        let mut server = mockito::Server::new();
        let (idx, rid) = seed_proxy_receive(&mut wallet, &[ENDPOINT.to_string(), server.url()]);
        let _list = rpc_mock(&mut server, "transfer.list", &list_body(&valid_tid(&rid)));
        let body = consignment_body(&server);
        let consignment = rpc_mock(&mut server, "consignment.get", &body);
        let nack = nack_mock(&mut server);
        let res = block_on(wallet.refresh(online, None, vec![], true)).unwrap();
        assert!(res[&idx].failure.is_none());
        assert_eq!(res[&idx].updated_status, Some(TransferStatus::Failed));
        assert_eq!(ttes_used(&wallet, idx), vec![false, true]);
        consignment.assert();
        nack.assert();

        // A known transfer ID is fetched only from its used proxy, with no listing.
        let (mut wallet, online) = setup();
        let mut unused = mockito::Server::new();
        let mut server = mockito::Server::new();
        let (idx, rid) = seed_proxy_receive(&mut wallet, &[unused.url(), server.url()]);
        mark_transfer_found(&wallet, idx, &rid);
        let untouched = unused.mock("POST", "/").expect(0).create();
        let list = rpc_mock(&mut server, "transfer.list", EMPTY_LIST).expect(0);
        let body = consignment_body(&server);
        let consignment = rpc_mock(&mut server, "consignment.get", &body);
        let nack = nack_mock(&mut server);
        let res = block_on(wallet.refresh(online, None, vec![], true)).unwrap();
        assert_eq!(res[&idx].updated_status, Some(TransferStatus::Failed));
        untouched.assert();
        list.assert();
        consignment.assert();
        nack.assert();
    }

    #[test]
    fn fail_transfers_fails_a_receive_with_an_unreachable_proxy() {
        for known_id in [false, true] {
            let (mut wallet, online) = setup();
            let (idx, rid) = seed_proxy_receive(&mut wallet, &[ENDPOINT.to_string()]);
            if known_id {
                mark_transfer_found(&wallet, idx, &rid);
            } else {
                // a single-use blind receive with a retention deadline after its expiration
                let mut batch = DbBatchTransferActMod {
                    idx: ActiveValue::Set(idx),
                    retention_deadline: ActiveValue::Set(Some(now().unix_timestamp() + 7200)),
                    ..Default::default()
                };
                wallet.database.update_batch_transfer(&mut batch).unwrap();
                let unblinded_utxo = Outpoint {
                    txid: "44".repeat(32),
                    vout: 0,
                };
                let seal: BlindSeal<TxPtr> =
                    wallet.get_blind_seal(unblinded_utxo.clone()).transmutate();
                let network: ChainNet = wallet.bitcoin_network().into();
                let blind_rid =
                    XChainNet::with(network, Beneficiary::BlindedSeal(seal.conceal())).to_string();
                let mut transfer: DbTransferActMod = batch_transfer_row(&wallet, idx).into();
                transfer.recipient_type =
                    ActiveValue::Set(Some(RecipientTypeFull::Blind { unblinded_utxo }));
                transfer.recipient_id = ActiveValue::Set(Some(blind_rid));
                wallet.database.update_transfer(&mut transfer).unwrap();
            }
            let res = block_on(wallet.refresh(online, None, vec![], true)).unwrap();
            assert!(matches!(
                res[&idx].failure,
                Some(Error::ProxyUnreachable { .. })
            ));
            assert_eq!(status(&wallet, idx), TransferStatus::WaitingCounterparty);
            let res = block_on(wallet.fail_transfers(online, Some(idx), false, true));
            assert_eq!(res, Ok(true));
            assert_eq!(status(&wallet, idx), TransferStatus::Failed);
        }
    }

    // Link the receive of a batch to a new reusable invoice.
    fn link_invoice(wallet: &Wallet, batch_idx: i32, quota: u32, deadline: i64) -> i32 {
        let invoice_idx = wallet
            .database
            .set_invoice(DbInvoiceActMod {
                quota: ActiveValue::Set(quota),
                deadline: ActiveValue::Set(deadline),
                ..Default::default()
            })
            .unwrap();
        let mut transfer: DbTransferActMod = batch_transfer_row(wallet, batch_idx).into();
        transfer.invoice_idx = ActiveValue::Set(Some(invoice_idx));
        wallet.database.update_transfer(&mut transfer).unwrap();
        invoice_idx
    }

    #[test]
    fn reusable_receive_refuses_spam_and_retries_delete() {
        let (mut wallet, online) = setup();
        let mut server = mockito::Server::new();
        let (idx, rid) = seed_proxy_receive(&mut wallet, &[server.url()]);
        link_invoice(&wallet, idx, 2, now().unix_timestamp() + 7200);
        let receive_dir = wallet.get_receive_dir(&batch_transfer_row(&wallet, idx));
        let mock = |server: &mut mockito::ServerGuard, method: &str, body: &str, hits: usize| {
            server
                .mock("POST", "/")
                .match_body(mockito::Matcher::Regex(method.to_string()))
                .with_header("content-type", "application/json")
                .with_body(body)
                .expect(hits)
                .create()
        };
        let list = mock(
            &mut server,
            "transfer.list",
            &list_body(&valid_tid(&rid)),
            2,
        );
        let body = consignment_body(&server);
        // Only discovery downloads a reusable transfer with no ID.
        let consignment = mock(&mut server, "consignment.get", &body, 2);
        // The first deletion fails.
        let failed_delete = mock(&mut server, "transfer.delete", INTERNAL_ERROR, 1);
        let delete = mock(&mut server, "transfer.delete", TRUE_BODY, 1);
        let nack = nack_mock(&mut server).expect(2);
        for _ in 0..2 {
            let res = block_on(wallet.refresh(online.clone(), None, vec![], true)).unwrap();
            assert_eq!(wallet.database.iter_transfers().unwrap().len(), 1);
            assert_pending(&wallet, idx, &res);
            assert_eq!(batch_transfer_row(&wallet, idx).proxy_transfer_id, None);
            assert!(!wallet.received_consignments.contains_key(&receive_dir));
        }
        // A filter without incoming WaitingCounterparty skips discovery.
        let filter = vec![RefreshFilter {
            status: RefreshTransferStatus::WaitingConfirmations,
            incoming: true,
        }];
        block_on(wallet.refresh(online, None, filter, true)).unwrap();
        list.assert();
        consignment.assert();
        failed_delete.assert();
        delete.assert();
        nack.assert();
    }

    #[test]
    fn refresh_releases_handled_transfer_on_commit() {
        let (mut wallet, online) = setup();
        let mut server = mockito::Server::new();
        let (idx, rid) = seed_proxy_receive(&mut wallet, &[server.url()]);
        let list = rpc_mock(&mut server, "transfer.list", &list_body(&valid_tid(&rid))).expect(2);
        let body = consignment_body(&server);
        let consignment = rpc_mock(&mut server, "consignment.get", &body).expect(2);
        let nack = nack_mock(&mut server).expect(2);
        let retrieved = rpc_mock(&mut server, "transfer.retrieved", TRUE_BODY).expect(0);
        // a refresh that rolls back keeps the proxy data
        block_on(assert_no_partial_change(
            &mut wallet,
            "refresh",
            0,
            async |w| w.refresh(online, None, vec![], true).await,
        ));
        assert_eq!(status(&wallet, idx), TransferStatus::WaitingCounterparty);
        retrieved.assert();
        retrieved.remove();
        let retrieved = rpc_mock(&mut server, "transfer.retrieved", TRUE_BODY).expect(1);
        let res = block_on(wallet.refresh(online, None, vec![], true)).unwrap();
        assert_eq!(res[&idx].updated_status, Some(TransferStatus::Failed));
        assert_eq!(status(&wallet, idx), TransferStatus::Failed);
        retrieved.assert();
        list.assert();
        consignment.assert();
        nack.assert();
    }

    #[test]
    fn refresh_deletes_failed_invoice_transfer_on_commit() {
        let (mut wallet, online) = setup();
        let mut server = mockito::Server::new();
        let (idx, rid) = seed_proxy_receive(&mut wallet, &[server.url()]);
        link_invoice(&wallet, idx, 2, now().unix_timestamp() + 7200);
        mark_transfer_found(&wallet, idx, &rid);
        let mut batch = DbBatchTransferActMod {
            idx: ActiveValue::Set(idx),
            status: ActiveValue::Set(TransferStatus::Failed),
            ..Default::default()
        };
        wallet.database.update_batch_transfer(&mut batch).unwrap();
        let list = rpc_mock(&mut server, "transfer.list", &list_body(&valid_tid(&rid))).expect(2);
        let delete = rpc_mock(&mut server, "transfer.delete", TRUE_BODY).expect(0);
        // a refresh that rolls back leaves the deletion to the next refresh
        block_on(assert_no_partial_change(
            &mut wallet,
            "refresh",
            0,
            async |w| w.refresh(online, None, vec![], true).await,
        ));
        delete.assert();
        delete.remove();
        let delete = rpc_mock(&mut server, "transfer.delete", TRUE_BODY).expect(1);
        block_on(wallet.refresh(online, None, vec![], true)).unwrap();
        delete.assert();
        list.assert();
    }

    #[test]
    fn failed_save_keeps_releases_for_the_next_save() {
        let (mut wallet, online) = setup();
        let mut server = mockito::Server::new();
        let (idx, rid) = seed_proxy_receive(&mut wallet, &[server.url()]);
        let list = rpc_mock(&mut server, "transfer.list", &list_body(&valid_tid(&rid))).expect(1);
        let body = consignment_body(&server);
        let consignment = rpc_mock(&mut server, "consignment.get", &body).expect(1);
        let nack = nack_mock(&mut server).expect(1);
        let retrieved = rpc_mock(&mut server, "transfer.retrieved", TRUE_BODY).expect(0);
        crate::utils::FAULT.with(|f| f.set(Some("flush")));
        let res = block_on(wallet.refresh(online, None, vec![], true));
        crate::utils::FAULT.with(|f| f.set(None));
        assert_eq!(
            res.err(),
            Some(Error::Internal {
                details: s!("fault injected in flush")
            })
        );
        // the handled state stays in memory
        assert_eq!(status(&wallet, idx), TransferStatus::Failed);
        retrieved.assert();
        retrieved.remove();
        // the next save runs the release
        let retrieved = rpc_mock(&mut server, "transfer.retrieved", TRUE_BODY).expect(1);
        block_on(wallet.refresh(online, None, vec![], true)).unwrap();
        retrieved.assert();
        list.assert();
        consignment.assert();
        nack.assert();
    }

    #[test]
    fn abort_after_the_save_keeps_the_releases() {
        let (mut wallet, online) = setup();
        let c = Arc::new(crate::AbortController::new());
        let mut servers = [mockito::Server::new(), mockito::Server::new()];
        let mut idxs = vec![];
        let mut mocks = vec![];
        for server in &mut servers {
            let (idx, rid) = seed_proxy_receive(&mut wallet, &[server.url()]);
            idxs.push(idx);
            let body = consignment_body(server);
            mocks.push(rpc_mock(
                server,
                "transfer.list",
                &list_body(&valid_tid(&rid)),
            ));
            mocks.push(rpc_mock(server, "consignment.get", &body));
            mocks.push(nack_mock(server));
            let fire = c.clone();
            // the signal fires as the proxy answers the release
            mocks.push(
                server
                    .mock("POST", "/")
                    .match_body(mockito::Matcher::Regex(s!("transfer.retrieved")))
                    .with_header("content-type", "application/json")
                    .with_body_from_request(move |_| {
                        fire.abort();
                        TRUE_BODY.as_bytes().to_vec()
                    })
                    .expect(1)
                    .create(),
            );
        }
        let res = block_on(wallet.with_abort(Some(c.signal()), async |w| {
            w.refresh(online, None, vec![], true).await
        }));
        assert!(res.is_ok());
        assert!(c.signal().aborted());
        for idx in idxs {
            assert_eq!(status(&wallet, idx), TransferStatus::Failed);
        }
        for mock in mocks {
            mock.assert();
        }
    }

    #[test]
    fn rollback_and_restore_drop_releases() {
        let (mut wallet, _) = setup();
        let ids = |w: &Wallet| -> Vec<String> {
            w.pending_releases
                .iter()
                .map(|r| r.transfer_id.clone())
                .collect()
        };
        wallet.release_transfer_data_on_commit(ENDPOINT, "t1", &RECIPIENT_SEED, false);
        let savepoint = wallet._transfer_savepoint();
        wallet.release_transfer_data_on_commit(ENDPOINT, "t2", &RECIPIENT_SEED, false);
        wallet._rollback_transfer(savepoint);
        assert_eq!(ids(&wallet), vec![s!("t1")]);
        let cp = wallet.checkpoint("x");
        wallet.release_transfer_data_on_commit(ENDPOINT, "t3", &RECIPIENT_SEED, false);
        let failed = Err::<(), _>(Error::Internal { details: s!("x") });
        let _ = wallet.commit_in_memory(cp, failed, |_| false);
        assert_eq!(ids(&wallet), vec![s!("t1")]);
        // a restore replaces the state that holds the releases
        *wallet.rgb_stock.borrow_mut() = Some(crate::utils::MemStock::default());
        let mut invalid = wallet.snapshot().unwrap();
        invalid.rgb_store = s!("not base64!");
        assert!(wallet.restore_from_snapshot(invalid).is_err());
        assert_eq!(ids(&wallet), vec![s!("t1")]);
        let snapshot = wallet.snapshot().unwrap();
        wallet.restore_from_snapshot(snapshot).unwrap();
        assert!(ids(&wallet).is_empty());
    }

    #[test]
    fn reconcile_keeps_live_invoice_script() {
        let (mut wallet, _) = setup();
        let script = new_script(&mut wallet);
        let idx = seed_witness_receive(&wallet, "", TransferStatus::Settled, Some(1), &script);
        link_invoice(&wallet, idx, 2, now().unix_timestamp() + 100);
        set_pending_witness_scripts(&wallet, &[&script]);

        let kept = wallet._reconcile_pending_witness().unwrap();
        let shared = WatchedWitnessScript {
            pending: true,
            shared: true,
        };
        assert_eq!(kept, HashMap::from([(script.to_hex_string(), shared)]));
        assert_eq!(
            db_pending_witness_scripts(&wallet),
            HashSet::from([script.to_hex_string()])
        );

        crate::utils::CLOCK_OFFSET.with(|o| o.set(200));
        let kept = wallet._reconcile_pending_witness().unwrap();
        crate::utils::CLOCK_OFFSET.with(|o| o.set(0));
        assert!(kept.is_empty());
        assert!(db_pending_witness_scripts(&wallet).is_empty());
    }

    #[test]
    fn new_payments_drops_received_payments() {
        let (wallet, _) = setup();
        let consignment =
            RgbTransfer::load(&include_bytes!("../../tests/fixtures/inspection/send.rgbc")[..])
                .unwrap();
        let matcher = consignment
            .bundles
            .iter()
            .flat_map(|wb| wb.bundle.known_transitions.iter())
            .flat_map(|kt| kt.transition.assignments.values())
            .flat_map(|ta| ta.seals())
            .find_map(|seal| match *seal {
                BuilderSeal::Concealed(s) => Some(ReceiveMatcher::Blind(s)),
                BuilderSeal::Revealed(_) => None,
            })
            .expect("fixture pays a concealed seal");
        let status = TransferStatus::WaitingCounterparty;
        let transfer = batch_transfer_row(&wallet, seed_batch(&wallet, "", status, true, None));
        let new = |except: Option<i32>| {
            let (payments, dropped) = wallet
                .new_payments(&consignment, &matcher, &transfer, except)
                .unwrap();
            let txids: Vec<_> = payments
                .iter()
                .map(|p| p.bundle.witness_id().to_string())
                .collect();
            (txids, dropped)
        };
        let set_transfer = |batch_idx: i32, f: &dyn Fn(&mut DbTransferActMod)| {
            let mut t: DbTransferActMod = batch_transfer_row(&wallet, batch_idx).into();
            f(&mut t);
            wallet.database.update_transfer(&mut t).unwrap();
        };
        let witness = |vout| Some(RecipientTypeFull::Witness { vout });
        let waiting = TransferStatus::WaitingConfirmations;

        let (txids, dropped) = new(None);
        assert_eq!(txids.len(), 1);
        assert!(!dropped);
        let txid = txids[0].clone();

        // these transfers do not hold the payment
        seed_batch(&wallet, &txid, waiting, false, None);
        seed_batch(&wallet, &txid, TransferStatus::Failed, true, None);
        let other = seed_batch(&wallet, &txid, waiting, true, None);
        set_transfer(other, &|t| {
            t.recipient_id = ActiveValue::Set(Some(s!("other")))
        });
        let other_vout = seed_batch(&wallet, &txid, waiting, true, None);
        set_transfer(other_vout, &|t| {
            t.recipient_type = ActiveValue::Set(witness(Some(1)))
        });
        assert_eq!(new(None), (vec![txid.clone()], false));

        // a witness receive with the same vout holds the payment
        let holder = seed_batch(&wallet, &txid, waiting, true, None);
        set_transfer(holder, &|t| {
            t.recipient_type = ActiveValue::Set(witness(None))
        });
        assert_eq!(new(None), (vec![], true));
        let holder_idx = batch_transfer_row(&wallet, holder).idx;
        assert_eq!(new(Some(holder_idx)), (vec![txid.clone()], false));

        // a blind receive holds the payment
        set_transfer(holder, &|t| t.recipient_type = ActiveValue::Set(None));
        assert_eq!(new(None), (vec![], true));

        // a witness receive holds a witness payment at its vout only
        let w_vouts = |m: &ReceiveMatcher| {
            let (payments, dropped) = wallet
                .new_payments(&consignment, m, &transfer, None)
                .unwrap();
            (payments.iter().map(|p| p.vout).collect::<Vec<_>>(), dropped)
        };
        let (w_matcher, w_txid, vout) = consignment
            .bundles
            .iter()
            .flat_map(|wb| {
                wb.bundle
                    .known_transitions
                    .iter()
                    .flat_map(|kt| kt.transition.assignments.values())
                    .flat_map(|ta| ta.seals())
                    .filter_map(move |seal| match *seal {
                        BuilderSeal::Revealed(s) if s.txid == TxPtr::WitnessTx => {
                            let vout = s.vout.into_u32();
                            let script = wb.tx.output[vout as usize].script_pubkey.clone();
                            Some((
                                ReceiveMatcher::Witness(script, Some(s.blinding)),
                                wb.witness_id().to_string(),
                                vout,
                            ))
                        }
                        _ => None,
                    })
            })
            .find(|(m, _, _)| !w_vouts(m).0.is_empty())
            .expect("fixture pays an unspent witness seal");
        assert_eq!(w_vouts(&w_matcher), (vec![Some(vout)], false));
        let w_holder = seed_batch(&wallet, &w_txid, waiting, true, None);
        set_transfer(w_holder, &|t| {
            t.recipient_type = ActiveValue::Set(witness(Some(vout + 1)))
        });
        assert_eq!(w_vouts(&w_matcher), (vec![Some(vout)], false));
        set_transfer(w_holder, &|t| {
            t.recipient_type = ActiveValue::Set(witness(Some(vout)))
        });
        assert_eq!(w_vouts(&w_matcher), (vec![], true));
    }

    #[test]
    fn delete_transfers_keeps_live_invoice_transfers() {
        let (wallet, _) = setup();
        let failed = TransferStatus::Failed;
        let idx = seed_batch(&wallet, &"33".repeat(32), failed, true, None);
        let other = seed_batch(&wallet, &"44".repeat(32), failed, true, None);
        link_invoice(&wallet, idx, 2, now().unix_timestamp() + 100);
        let batch_idxs = |wallet: &Wallet| -> Vec<i32> {
            let batches = wallet.database.iter_batch_transfers().unwrap();
            batches.iter().map(|bt| bt.idx).collect()
        };

        assert!(matches!(
            wallet.delete_transfers(Some(idx), false),
            Err(Error::CannotDeleteBatchTransfer)
        ));
        assert!(wallet.delete_transfers(None, false).unwrap());
        assert_eq!(batch_idxs(&wallet), vec![idx]);
        assert!(!wallet.delete_transfers(None, false).unwrap());
        assert_ne!(idx, other);

        crate::utils::CLOCK_OFFSET.with(|o| o.set(200));
        let res = wallet.delete_transfers(Some(idx), false);
        crate::utils::CLOCK_OFFSET.with(|o| o.set(0));
        assert!(res.unwrap());
        assert!(batch_idxs(&wallet).is_empty());
    }

    #[test]
    fn receive_lookup_retries_after_recovery() {
        let (mut wallet, online) = setup();
        let mut server = mockito::Server::new();
        let (idx, rid) = seed_proxy_receive(&mut wallet, &[server.url()]);

        let down = server
            .mock("POST", "/")
            .with_status(503)
            .with_body("unavailable")
            .create();
        let res = block_on(wallet.refresh(online.clone(), None, vec![], true)).unwrap();
        assert!(matches!(
            res[&idx].failure,
            Some(Error::ProxyHttpError { status: 503, .. })
        ));
        assert_pending(&wallet, idx, &res);
        down.remove();

        let _list = rpc_mock(&mut server, "transfer.list", &list_body(&valid_tid(&rid)));
        let body = consignment_body(&server);
        let consignment = rpc_mock(&mut server, "consignment.get", &body);
        let nack = nack_mock(&mut server);
        let res = block_on(wallet.refresh(online, None, vec![], true)).unwrap();
        assert_eq!(res[&idx].updated_status, Some(TransferStatus::Failed));
        assert_eq!(ttes_used(&wallet, idx), vec![true]);
        consignment.assert();
        nack.assert();
    }

    #[test]
    fn post_consignment_with_pow_follows_the_difficulty() {
        let (wallet, _) = setup();
        let data = PostConsignmentData {
            invoice_id: s!("invoice"),
            transfer_id: s!("transfer"),
            sender_transport_endpoint: s!(""),
            sender_pk: s!(""),
            consignment_hash: s!(""),
            batch: false,
            signature: s!(""),
        };
        let pow_body = |difficulty: u32| {
            format!(
                r#"{{"jsonrpc":"2.0","id":null,"error":{{"code":-114,"message":"pow","data":{{"pow_difficulty":"{difficulty}"}}}}}}"#
            )
        };
        let pow_mock = |server: &mut mockito::ServerGuard, difficulty: u32, hits: usize| {
            server
                .mock("POST", "/")
                .match_body(mockito::Matcher::Regex(s!("consignment.post")))
                .with_header("content-type", "application/json")
                .with_body(pow_body(difficulty))
                .expect(hits)
                .create()
        };
        let post = |server: &mockito::ServerGuard| {
            let client = ProxyClient::new(&server.url()).unwrap();
            block_on(wallet.post_consignment_with_pow(&client, &data, b"consignment", &mut false))
                .unwrap()
        };

        // the proxy raises the difficulty, then accepts the retry
        let mut server = mockito::Server::new();
        let raise = pow_mock(&mut server, 1, 1);
        let accept = rpc_mock(&mut server, "consignment.post", TRUE_BODY);
        assert_eq!(post(&server), Ok(()));
        raise.assert();
        accept.assert();

        // a difficulty above the maximum is not tried
        let mut server = mockito::Server::new();
        let too_hard = pow_mock(&mut server, MAX_POW_DIFFICULTY + 1, 1);
        assert!(matches!(post(&server), Err(Error::Proxy { .. })));
        too_hard.assert();

        // the proxy never accepts the proof of work
        let mut server = mockito::Server::new();
        let always = pow_mock(&mut server, 1, 3);
        assert_eq!(
            post(&server),
            Err(Error::Proxy {
                details: s!("proof of work not accepted")
            })
        );
        always.assert();
    }

    #[test]
    fn ack_digest_binds_transfer_ack_and_hash() {
        let hash = "00".repeat(32);
        let digest = Wallet::ack_digest("transfer", true, &hash);
        assert_ne!(digest, Wallet::ack_digest("other", true, &hash));
        assert_ne!(digest, Wallet::ack_digest("transfer", false, &hash));
        assert_ne!(
            digest,
            Wallet::ack_digest("transfer", true, &"11".repeat(32))
        );
    }

    #[test]
    fn deadline_helpers() {
        let (wallet, _) = setup();
        let now = now().unix_timestamp();
        let skew = i64::from(PROXY_CLOCK_SKEW_MARGIN_SECS);
        let confirmation = i64::from(CONFIRMATION_MARGIN_SECS);
        let batch = |expiration, broadcast_deadline, status, retention_deadline| {
            let idx = seed_batch(&wallet, "t", status, false, expiration);
            let mut updated: DbBatchTransferActMod = wallet
                .database
                .iter_batch_transfers()
                .unwrap()
                .into_iter()
                .find(|bt| bt.idx == idx)
                .unwrap()
                .into();
            updated.broadcast_deadline = ActiveValue::Set(broadcast_deadline);
            updated.retention_deadline = ActiveValue::Set(retention_deadline);
            wallet.database.update_batch_transfer(&mut updated).unwrap();
            wallet
                .database
                .iter_batch_transfers()
                .unwrap()
                .into_iter()
                .find(|bt| bt.idx == idx)
                .unwrap()
        };
        let waiting = TransferStatus::WaitingCounterparty;

        // an outgoing operation is expired once the skew margin has passed too
        assert!(!expired_beyond_skew_margin(&batch(
            Some(now - skew + 5),
            None,
            waiting,
            None
        )));
        assert!(expired_beyond_skew_margin(&batch(
            Some(now - skew - 5),
            None,
            waiting,
            None
        )));
        assert!(!expired_beyond_skew_margin(&batch(
            None, None, waiting, None
        )));

        // the broadcast deadline defaults to the expiration
        assert!(!broadcast_deadline_passed_beyond_skew_margin(&batch(
            Some(now - skew - 5),
            Some(now + 100),
            waiting,
            None
        )));
        assert!(broadcast_deadline_passed_beyond_skew_margin(&batch(
            Some(now + 100),
            Some(now - skew - 5),
            waiting,
            None
        )));
        assert!(broadcast_deadline_passed_beyond_skew_margin(&batch(
            Some(now - skew - 5),
            None,
            waiting,
            None
        )));

        // an unknown broadcast deadline is never past
        assert!(!confirmation_deadline_passed(&batch(
            None, None, waiting, None
        )));
        assert!(!confirmation_deadline_passed(&batch(
            None,
            Some(now - confirmation + 5),
            waiting,
            None
        )));
        assert!(confirmation_deadline_passed(&batch(
            None,
            Some(now - confirmation - 5),
            waiting,
            None
        )));

        // a transfer waiting for the broadcast is expired past the confirmation margin
        let waiting_broadcast = TransferStatus::WaitingBroadcast;
        assert!(!incoming_expired(
            &batch(Some(now - 10), Some(now + 5), waiting_broadcast, None),
            now
        ));
        assert!(incoming_expired(
            &batch(
                Some(now + 100),
                Some(now - confirmation - 5),
                waiting_broadcast,
                None
            ),
            now
        ));
        // a blind receive reserved on proxies waits for the skew margin too
        assert!(!incoming_expired(
            &batch(Some(now - 10), None, waiting, Some(now + 100)),
            now
        ));
        assert!(incoming_expired(
            &batch(Some(now - skew - 5), None, waiting, Some(now + 100)),
            now
        ));
        // any other is expired past its expiration
        assert!(incoming_expired(
            &batch(Some(now - 1), None, waiting, None),
            now
        ));
        assert!(!incoming_expired(
            &batch(Some(now + 1), None, waiting, None),
            now
        ));
    }

    // the expires_at of ack.post comes from the sender proxy, so the deadline must not trust it
    #[test]
    fn broadcast_deadline_refuses_untrusted_expirations() {
        let grace = MIN_SENDER_RETENTION_GRACE_SECS;
        let invoice_expiration = now().unix_timestamp() + 86400;
        let deadline = |expires_at: Option<&str>| {
            broadcast_deadline(expires_at, grace, Some(invoice_expiration))
        };

        // an expiration inside the invoice validity gives the deadline
        let expiration = invoice_expiration - i64::from(INVOICE_EXPIRATION_MARGIN_SECS);
        assert_eq!(
            deadline(Some(&expiration.to_string())),
            Some(expiration + i64::from(grace))
        );
        // the invoice expiration itself is accepted
        assert_eq!(
            deadline(Some(&invoice_expiration.to_string())),
            Some(invoice_expiration + i64::from(grace))
        );
        // an expiration equal to now is accepted
        let (at, res) = (0..5)
            .find_map(|_| {
                let before = now().unix_timestamp();
                let res = deadline(Some(&before.to_string()));
                (now().unix_timestamp() == before).then_some((before, res))
            })
            .expect("clock ticked on every try");
        assert_eq!(res, Some(at + i64::from(grace)));

        // an expiration after the invoice expiration gives none
        for expiration in [i64::MAX, invoice_expiration + 1] {
            let refused = deadline(Some(&expiration.to_string()));
            assert_eq!(refused, None, "expiration {expiration} was not refused");
        }

        // a passed, missing or unparsable expiration gives none
        for expires_at in [Some("-1"), Some("0"), Some("sooner or later"), None] {
            assert_eq!(deadline(expires_at), None, "{expires_at:?} was not refused");
        }

        // no invoice expiration gives none
        let expiration = (now().unix_timestamp() + 1).to_string();
        assert_eq!(broadcast_deadline(Some(&expiration), grace, None), None);

        // the deadline saturates
        let expiration = (i64::MAX - 1).to_string();
        assert_eq!(
            broadcast_deadline(Some(&expiration), grace, Some(i64::MAX)),
            Some(i64::MAX)
        );
    }

    // a recipient proxy that expects `posts` consignment and media posts
    fn recipient_proxy(
        max: Option<&str>,
        posts: usize,
    ) -> (mockito::ServerGuard, Vec<mockito::Mock>) {
        let mut server = mockito::Server::new();
        let mut mocks = vec![rpc_mock(
            &mut server,
            "server.info",
            &max.map_or(INFO_BODY.to_string(), |m| {
                INFO_BODY.replace(r#""uptime":1"#, &format!(r#""uptime":1,"max_media":"{m}""#))
            }),
        )];
        for method in ["consignment.post", "media.post"] {
            mocks.push(
                server
                    .mock("POST", "/")
                    .match_body(mockito::Matcher::Regex(method.to_string()))
                    .with_header("content-type", "application/json")
                    .with_body(TRUE_BODY)
                    .expect(posts)
                    .create(),
            );
        }
        (server, mocks)
    }

    fn media_send(
        sender: &mockito::ServerGuard,
        endpoints: Vec<String>,
    ) -> (Wallet, Online, String, String) {
        send_to(sender, endpoints, Some(b"media"))
    }

    // a send of an asset, with the given media, to one recipient with the given endpoints
    fn send_to(
        sender: &mockito::ServerGuard,
        endpoints: Vec<String>,
        media: Option<&[u8]>,
    ) -> (Wallet, Online, String, String) {
        let (psbt, txid) = dummy_psbt();
        let (mut wallet, online) = setup();
        seed_asset(&mut wallet, media);
        let mut r1 = recipient("r1", false, true);
        r1.transport_endpoints = endpoints
            .into_iter()
            .map(|endpoint| LocalTransportEndpoint {
                transport_type: TransportType::JsonRpc,
                endpoint,
                used: false,
                usable: true,
            })
            .collect();
        let mut transfer_artifacts = artifacts(BTreeMap::from([(
            s!("asset"),
            info_asset(TypeOfTransition::Transfer, vec![r1], HashMap::new()),
        )]));
        let info = transfer_artifacts.batch_info.as_mut().unwrap();
        info.expiration_timestamp = Some(now().unix_timestamp() + 1000);
        info.sender_transport_endpoint = Some(format!("rpc://{}", sender.host_with_port()));
        wallet
            .transfer_artifacts
            .insert(txid.clone(), transfer_artifacts);
        (wallet, online, psbt, txid)
    }

    fn sender_proxy() -> mockito::ServerGuard {
        let mut server = mockito::Server::new();
        rpc_mock(&mut server, "server.info", INFO_BODY);
        rpc_mock(&mut server, "ack.prepare", TRUE_BODY);
        server
    }

    #[test]
    fn send_end_tracks_a_send_a_recipient_may_complete() {
        // a recipient proxy that may store the consignment, then refuses the post
        let refusing = || {
            let mut proxy = mockito::Server::new();
            let info = INFO_BODY.replace(r#""uptime":1"#, r#""uptime":1,"max_media":"1""#);
            let info = rpc_mock(&mut proxy, "server.info", &info);
            let post = rpc_mock(
                &mut proxy,
                "consignment.post",
                r#"{"jsonrpc":"2.0","id":null,"error":{"code":-111,"message":"expired"}}"#,
            );
            (proxy, [info, post])
        };

        // the sender proxy does not revoke the signed TX (an error, already released, operation
        // unknown): the send is saved
        for reply in [
            INTERNAL_ERROR,
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-107,"message":"released"}}"#,
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-104,"message":"unknown"}}"#,
        ] {
            let mut sender = sender_proxy();
            let clean = rpc_mock(&mut sender, "ack.clean", reply);
            let (proxy, _mocks) = refusing();
            let (mut wallet, online, psbt, txid) = media_send(&sender, vec![proxy.url()]);
            block_on(wallet.send_end(online, psbt)).unwrap();
            clean.assert();
            assert_eq!(
                wallet
                    ._get_outgoing_batch_transfer(&txid)
                    .unwrap()
                    .unwrap()
                    .status,
                TransferStatus::WaitingCounterparty
            );
        }

        // a send whose signed TX was revoked is cancelled, and marked
        let mut sender = mockito::Server::new();
        let _info = rpc_mock(&mut sender, "server.info", INFO_BODY);
        let _prepare = rpc_mock(
            &mut sender,
            "ack.prepare",
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-100,"message":"Cannot change","data":{"fields":["signed_tx"]}}}"#,
        );
        let (proxy, mocks) = recipient_proxy(Some("1"), 0);
        let (mut wallet, online, psbt, txid) = media_send(&sender, vec![proxy.url()]);
        assert_eq!(
            send_end_err(&mut wallet, &online, &psbt),
            Error::SendCancelled
        );
        assert!(wallet.transfer_artifacts[&txid].send_cancelled);
        mocks.iter().skip(1).for_each(|m| m.assert());
    }

    const RELEASED: &str =
        r#"{"jsonrpc":"2.0","id":null,"error":{"code":-107,"message":"released"}}"#;

    #[test]
    fn send_end_revokes_after_any_post_error() {
        const EARLIER: &str = r#"{"jsonrpc":"2.0","id":null,"result":false}"#;
        const UNKNOWN: &str =
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-104,"message":"unknown"}}"#;
        const NULL: &str = r#"{"jsonrpc":"2.0","id":null,"result":null}"#;
        // (ack.prepare, ack.clean, saved, marked)
        for (prepare_body, clean_body, saved, marked) in [
            // a refused post asks for the revocation
            (TRUE_BODY, TRUE_BODY, false, true),
            // a released TX saves the send
            (TRUE_BODY, RELEASED, true, false),
            (TRUE_BODY, UNKNOWN, false, false),
            // a send registered earlier may have its consignments
            (EARLIER, UNKNOWN, true, false),
            // only a true result shows a new registration
            (NULL, INTERNAL_ERROR, true, false),
        ] {
            let mut sender = mockito::Server::new();
            let _info = rpc_mock(&mut sender, "server.info", INFO_BODY);
            let prepare = rpc_mock(&mut sender, "ack.prepare", prepare_body);
            let clean = rpc_mock(&mut sender, "ack.clean", clean_body);
            let (mut wallet, online, psbt, txid) =
                send_to(&sender, vec![s!("http://127.0.0.1:1")], None);
            let res = block_on(wallet.send_end(online.clone(), psbt.clone()));
            clean.assert();
            assert_eq!(wallet.transfer_artifacts[&txid].send_cancelled, marked);
            let batch_transfer = wallet._get_outgoing_batch_transfer(&txid).unwrap();
            if saved {
                assert!(res.is_ok());
                assert_eq!(
                    batch_transfer.unwrap().status,
                    TransferStatus::WaitingCounterparty
                );
            } else {
                assert!(matches!(res, Err(Error::Proxy { .. })));
                assert!(batch_transfer.is_none());
            }
            if marked {
                assert_eq!(
                    send_end_err(&mut wallet, &online, &psbt),
                    Error::SendCancelled
                );
                prepare.assert();
            }
        }
    }

    #[test]
    fn send_end_checks_proxy_max_media() {
        // a proxy with a too low, a missing or an invalid max media is skipped
        for (max, expected) in [
            (Some("0"), Error::ProxyTooManyMedia),
            (None, Error::NoValidTransportEndpoint),
            (Some("x"), Error::NoValidTransportEndpoint),
        ] {
            let sender = sender_proxy();
            let (proxy, mocks) = recipient_proxy(max, 0);
            let (mut wallet, online, psbt, _) = media_send(&sender, vec![proxy.url()]);
            assert_eq!(send_end_err(&mut wallet, &online, &psbt), expected);
            mocks.iter().skip(1).for_each(|m| m.assert());
        }

        // the send falls back to a proxy that accepts the media
        let sender = sender_proxy();
        let (a, a_mocks) = recipient_proxy(Some("0"), 0);
        let (b, b_mocks) = recipient_proxy(Some("1"), 1);
        let (mut wallet, online, psbt, txid) = media_send(&sender, vec![a.url(), b.url()]);
        block_on(wallet.send_end(online, psbt)).unwrap();
        let used: Vec<bool> = wallet.transfer_artifacts[&txid].asset_infos["asset"].recipients[0]
            .transport_endpoints
            .iter()
            .map(|e| e.used)
            .collect();
        assert_eq!(used, vec![false, true]);
        a_mocks
            .iter()
            .chain(&b_mocks)
            .skip(1)
            .for_each(|m| m.assert());

        // a recipient that takes no encryption gets the media bytes as they are
        let sender = sender_proxy();
        let mut proxy = mockito::Server::new();
        let info = INFO_BODY.replace(r#""uptime":1"#, r#""uptime":1,"max_media":"1""#);
        let _info = rpc_mock(&mut proxy, "server.info", &info);
        let _post = rpc_mock(&mut proxy, "consignment.post", TRUE_BODY);
        let plain = proxy
            .mock("POST", "/")
            .match_body(mockito::Matcher::AllOf(vec![
                mockito::Matcher::Regex(s!("media.post")),
                mockito::Matcher::Regex(s!("\r\n\r\nmedia\r\n--")),
            ]))
            .with_header("content-type", "application/json")
            .with_body(TRUE_BODY)
            .expect(1)
            .create();
        let (mut wallet, online, psbt, txid) = media_send(&sender, vec![proxy.url()]);
        wallet
            .transfer_artifacts
            .get_mut(&txid)
            .unwrap()
            .asset_infos
            .get_mut("asset")
            .unwrap()
            .recipients[0]
            .encryption = Encryption::Unsupported;
        block_on(wallet.send_end(online, psbt)).unwrap();
        plain.assert();
    }

    #[test]
    fn send_end_needs_media_bytes() {
        let sender = sender_proxy();
        let (proxy, mocks) = recipient_proxy(Some("1"), 0);
        let (mut wallet, online, psbt, txid) = media_send(&sender, vec![proxy.url()]);
        wallet.media.get_mut().clear();
        assert!(matches!(
            send_end_err(&mut wallet, &online, &psbt),
            Error::IO { .. }
        ));
        mocks.iter().skip(1).for_each(|m| m.assert());
        assert!(wallet.transfer_artifacts.contains_key(&txid));

        // an out-of-band send reads no media
        let (mut wallet, online, psbt, _) = media_send(&sender, vec![]);
        wallet.media.get_mut().clear();
        block_on(wallet.send_end(online, psbt)).unwrap();
    }

    #[test]
    fn send_end_sets_broadcast_deadline() {
        let (psbt, unsigned_txid, txid) = two_txid_psbt();
        let (mut wallet, online) = setup();
        seed_asset(&mut wallet, None);
        let mut server = mockito::Server::new();
        let _info = rpc_mock(&mut server, "server.info", INFO_BODY);
        let _prepare = rpc_mock(&mut server, "ack.prepare", TRUE_BODY);
        let _post = rpc_mock(&mut server, "consignment.post", TRUE_BODY);
        let transfer = info_asset(
            TypeOfTransition::Transfer,
            vec![recipient("r1", false, true)],
            HashMap::new(),
        );
        let expiration = now().unix_timestamp() + 1000;
        let mut transfer_artifacts = artifacts(BTreeMap::from([(s!("asset"), transfer)]));
        let info = transfer_artifacts.batch_info.as_mut().unwrap();
        info.expiration_timestamp = Some(expiration);
        info.sender_transport_endpoint = Some(format!("rpc://{}", server.host_with_port()));
        transfer_artifacts
            .consignment_bytes
            .get_mut()
            .insert(s!("asset"), vec![1, 2, 3]);
        wallet
            .transfer_artifacts
            .insert(txid.clone(), transfer_artifacts);
        // the recipient proxy is the mock too
        let endpoint = server.url();
        let artifact = wallet.transfer_artifacts.get_mut(&txid).unwrap();
        artifact.asset_infos.get_mut("asset").unwrap().recipients[0].transport_endpoints[0]
            .endpoint = endpoint;

        let tx = Psbt::from_str(&psbt).unwrap().extract_tx().unwrap();
        let signed_tx = bdk_wallet::bitcoin::consensus::serialize(&tx);
        let res = block_on(wallet.send_end(online, psbt)).unwrap();
        assert_eq!(wallet.get_reserved_outpoints().unwrap(), tx_inputs(&tx));
        // the result and the batch use the unsigned TXID, the signed TX uses the signed one
        assert_eq!(res.txid, unsigned_txid);
        assert_eq!(wallet.transfer_artifacts[&txid].signed_tx, Some(signed_tx));
        let batch = wallet
            .database
            .iter_batch_transfers()
            .unwrap()
            .into_iter()
            .find(|bt| bt.txid.as_deref() == Some(unsigned_txid.as_str()))
            .unwrap();
        // the expiration plus the retention grace advertised by the sender proxy
        assert_eq!(batch.broadcast_deadline, Some(expiration + 100));
        assert_eq!(batch.status, TransferStatus::WaitingCounterparty);
    }

    #[test]
    fn dropped_send_end_after_dry_run_reserves_nothing() {
        use std::{future::poll_fn, pin::pin, task::Poll};
        let (psbt, unsigned_txid, txid) = two_txid_psbt();
        // the input is not in the DB, so the save syncs it
        let input = Psbt::from_str(&psbt).unwrap().unsigned_tx.input[0].previous_output;
        let indexer = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        indexer.set_nonblocking(true).unwrap();
        let url = format!("http://{}", indexer.local_addr().unwrap());
        let (mut wallet, online) = setup_at(&url);
        seed_asset(&mut wallet, None);
        let mut server = mockito::Server::new();
        let _info = rpc_mock(&mut server, "server.info", INFO_BODY);
        let _prepare = rpc_mock(&mut server, "ack.prepare", TRUE_BODY);
        let post = rpc_mock(&mut server, "consignment.post", TRUE_BODY);
        let mut transfer = info_asset(
            TypeOfTransition::Transfer,
            vec![recipient("r1", false, true)],
            HashMap::from([(input, vec![])]),
        );
        transfer.recipients[0].transport_endpoints[0].endpoint = server.url();
        let mut transfer_artifacts = artifacts(BTreeMap::from([(s!("asset"), transfer)]));
        let info = transfer_artifacts.batch_info.as_mut().unwrap();
        info.expiration_timestamp = Some(now().unix_timestamp() + 1000);
        info.sender_transport_endpoint = Some(format!("rpc://{}", server.host_with_port()));
        wallet
            .transfer_artifacts
            .insert(txid.clone(), transfer_artifacts);

        // drop the call once the save asks the indexer for the input
        let res = block_on(async {
            let mut fut = pin!(wallet.send_end(online, psbt));
            poll_fn(|cx| {
                if indexer.accept().is_ok() {
                    return Poll::Ready(None);
                }
                cx.waker().wake_by_ref();
                fut.as_mut().poll(cx).map(Some)
            })
            .await
        });
        assert!(res.is_none(), "{res:?}");
        assert!(post.matched());
        assert!(
            !wallet
                .database
                .iter_batch_transfers()
                .unwrap()
                .iter()
                .any(|bt| bt.txid.as_deref() == Some(unsigned_txid.as_str()))
        );
        assert!(wallet.get_reserved_outpoints().unwrap().is_empty());
    }

    #[test]
    fn invalid_ack_signature_fails_once_expired() {
        let (psbt, txid) = dummy_psbt();
        let (mut wallet, online) = setup_at(&fake_esplora(esplora_route(None)));
        let mut server = mockito::Server::new();
        // an ACK signed by another key than the one of the recipient
        let _ack = rpc_mock(&mut server, "ack.get", &ack_get_body([9; 32], true));
        let now = now().unix_timestamp();
        let idx = seed_outgoing(
            &wallet,
            &txid,
            TransferStatus::WaitingCounterparty,
            Some(now + 1000),
            None,
            &server.url(),
            None,
        );
        wallet.transfer_artifacts.insert(
            txid,
            TransferArtifacts {
                signed_tx: Some(raw_tx(&psbt)),
                ..artifacts(BTreeMap::new())
            },
        );

        let res = block_on(wallet.refresh(online.clone(), None, vec![], true)).unwrap();
        assert!(matches!(
            res[&idx].failure,
            Some(Error::InvalidContentSignature)
        ));
        assert_eq!(status(&wallet, idx), TransferStatus::WaitingCounterparty);
        let res = block_on(wallet.fail_transfers(online.clone(), Some(idx), false, true));
        assert_eq!(res, Err(Error::CannotFailBatchTransfer));

        // once the broadcast deadline passed, the transfer fails
        let mut updated: DbBatchTransferActMod = wallet
            .database
            .iter_batch_transfers()
            .unwrap()
            .pop()
            .unwrap()
            .into();
        updated.expiration = ActiveValue::Set(Some(now - 1000));
        updated.broadcast_deadline = ActiveValue::Set(Some(now - 1000));
        wallet.database.update_batch_transfer(&mut updated).unwrap();
        let res = block_on(wallet.fail_transfers(online.clone(), Some(idx), false, true));
        assert_eq!(res, Ok(true));
        assert_eq!(status(&wallet, idx), TransferStatus::Failed);

        // a denied fail does not keep the valid ACK read before the invalid signature
        let sign = |seed, id| {
            let digest = Wallet::ack_digest(id, true, &"00".repeat(32));
            hex::encode(sign_ed25519(&ed25519_from_seed(&seed), &digest))
        };
        let body = format!(
            r#"{{"jsonrpc":"2.0","id":null,"result":{{"acks":{{"transfer":true,"second":true}},"signatures":{{"transfer":"{}","second":"{}"}}}}}}"#,
            sign(RECIPIENT_SEED, "transfer"),
            sign([9; 32], "second"),
        );
        let mut server = mockito::Server::new();
        let _ack = rpc_mock(&mut server, "ack.get", &body);
        let idx = seed_outgoing(
            &wallet,
            &"22".repeat(32),
            TransferStatus::WaitingCounterparty,
            Some(now + 1000),
            None,
            &server.url(),
            None,
        );
        let first = wallet.database.iter_transfers().unwrap().pop().unwrap();
        let second = wallet
            .database
            .set_transfer(DbTransferActMod {
                asset_transfer_idx: ActiveValue::Set(first.asset_transfer_idx),
                incoming: ActiveValue::Set(false),
                recipient_id: ActiveValue::Set(Some(s!("second"))),
                proxy_transfer_id: ActiveValue::Set(Some(s!("second"))),
                consignment_hash: ActiveValue::Set(Some("00".repeat(32))),
                recipient_pubkey: ActiveValue::Set(Some(recipient_pubkey())),
                ..Default::default()
            })
            .unwrap();
        wallet
            .save_sender_transport_endpoint(second, &server.url())
            .unwrap();

        let res = block_on(wallet.fail_transfers(online, Some(idx), false, true));

        assert_eq!(res, Err(Error::CannotFailBatchTransfer));
        assert_eq!(status(&wallet, idx), TransferStatus::WaitingCounterparty);
        let first = wallet
            .database
            .iter_transfers()
            .unwrap()
            .into_iter()
            .find(|t| t.idx == first.idx)
            .unwrap();
        assert_eq!(first.ack, None);
        assert_eq!(first.ack_signature, None);
    }

    #[test]
    fn bad_ack_signature_fails_once_expired() {
        for signatures in BAD_SIGNATURES {
            bad_ack_signature(signatures, false);
        }
    }

    #[test]
    fn bad_ack_signature_completes_if_broadcast() {
        for signatures in BAD_SIGNATURES {
            bad_ack_signature(signatures, true);
        }
    }

    // missing entry, not hex, odd length, null entry, null map
    const BAD_SIGNATURES: [&str; 5] = [
        "{}",
        r#"{"transfer":"not hex"}"#,
        r#"{"transfer":"0"}"#,
        r#"{"transfer":null}"#,
        "null",
    ];

    // Begin a send of a new asset. Return the asset ID and the signed PSBT.
    fn begin_rgb_send(wallet: &mut Wallet, online: Online, dry_run: bool) -> (String, String) {
        let mut proxy = mockito::Server::new();
        let (asset_id, signed, _) = begin_rgb_send_via(wallet, online, true, dry_run, &mut proxy);
        (asset_id, signed)
    }

    // Begin a send of a new asset through `proxy`. Return the asset ID, the signed PSBT and the
    // batch transfer index.
    fn begin_rgb_send_via(
        wallet: &mut Wallet,
        online: Online,
        donation: bool,
        dry_run: bool,
        proxy: &mut mockito::ServerGuard,
    ) -> (String, String, Option<i32>) {
        let asset_id = issue_ifa(wallet, vec![], false, None);
        rpc_mock(proxy, "server.info", INFO_BODY);
        let endpoint = format!("rpc://{}", proxy.host_with_port());
        let script = new_script(wallet);
        let rid = recipient_id_from_script_buf(script, BitcoinNetwork::Regtest);
        let public_key = hex::encode(recipient_pubkey());
        let invoice_id = crate::encryption::invoice_id(&rid, &public_key);
        rpc_mock(
            proxy,
            "invoice.check",
            &format!(
                r#"{{"jsonrpc":"2.0","id":null,"result":{{"{invoice_id}":{{"status":"available","pow_difficulty":"0"}}}}}}"#
            ),
        );
        let expiration = now().unix_timestamp() as u64 + 1000;
        let recipient = Recipient {
            recipient_id: rid,
            witness_data: Some(WitnessData {
                amount_sat: 1000,
                blinding: None,
            }),
            assignment: Assignment::Fungible(10),
            transport_endpoints: vec![endpoint.clone()],
            public_key: Some(public_key),
            encryption: Encryption::Required,
            expiration_timestamp: Some(if donation {
                expiration
            } else {
                expiration + 2000
            }),
        };
        let begin = block_on(wallet.send_begin(
            online,
            HashMap::from([(asset_id.clone(), vec![recipient])]),
            donation,
            1,
            1,
            expiration,
            Some(endpoint),
            None,
            dry_run,
        ))
        .unwrap();
        let signed = wallet.sign_psbt(begin.psbt, None).unwrap();
        (asset_id, signed, begin.batch_transfer_idx)
    }

    // A send cancelled when it was ended, after every recipient ACKed.
    struct Cancelled {
        wallet: Wallet,
        online: Online,
        _proxy: mockito::ServerGuard,
        clean: mockito::Mock,
        asset_id: String,
        signed: String,
        txid: String,
        tx: BdkTransaction,
        idx: i32,
    }

    // Begin a send to a proxy that stores each consignment, then errors. End it until it is
    // cancelled. With `saved` the revoke fails: the send is saved and the recipient ACKs. Then mark
    // it cancelled.
    fn cancelled_send(saved: bool) -> Cancelled {
        let (mut wallet, online) = rgb_op_setup(2);
        let mut proxy = mockito::Server::new();
        let (asset_id, signed, idx) =
            begin_rgb_send_via(&mut wallet, online.clone(), false, false, &mut proxy);
        let idx = idx.unwrap();
        let tx = Psbt::from_str(&signed).unwrap().extract_tx().unwrap();
        let txid = tx.compute_txid().to_string();
        rpc_mock(&mut proxy, "ack.prepare", TRUE_BODY);
        // the first consignment.post request
        let posted = Arc::new(OnceLock::new());
        let store = posted.clone();
        proxy
            .mock("POST", "/")
            .match_body(mockito::Matcher::Regex(s!("consignment.post")))
            .with_header("content-type", "application/json")
            .with_body_from_request(move |req| {
                let _ = store.set(req.body().unwrap().clone());
                INTERNAL_ERROR.into()
            })
            .create();
        let revoke_reply = if saved { INTERNAL_ERROR } else { TRUE_BODY };
        let clean = rpc_mock(&mut proxy, "ack.clean", revoke_reply);
        if saved {
            assert!(block_on(wallet.send_end(online.clone(), signed.clone())).is_ok());
            assert_eq!(status(&wallet, idx), TransferStatus::WaitingCounterparty);
            assert!(!wallet.transfer_artifacts[&txid].send_cancelled);
            let row = batch_transfer_row(&wallet, idx);
            let hash = stored_consignment_hash(&posted);
            assert_eq!(row.consignment_hash.as_ref(), Some(&hash));
            let tid = row.proxy_transfer_id.unwrap();
            let digest = Wallet::ack_digest(&tid, true, &hash);
            let sig = hex::encode(sign_ed25519(&ed25519_from_seed(&RECIPIENT_SEED), &digest));
            let ack = format!(
                r#"{{"jsonrpc":"2.0","id":null,"result":{{"acks":{{"{tid}":true}},"signatures":{{"{tid}":"{sig}"}}}}}}"#
            );
            rpc_mock(&mut proxy, "ack.get", &ack);
            // a saved send cannot end again, so no call can cancel it
            wallet
                .transfer_artifacts
                .get_mut(&txid)
                .unwrap()
                .send_cancelled = true;
        } else {
            assert_eq!(
                send_end_err(&mut wallet, &online, &signed),
                Error::NoValidTransportEndpoint
            );
            assert_eq!(
                send_end_err(&mut wallet, &online, &signed),
                Error::SendCancelled
            );
            assert!(wallet.transfer_artifacts[&txid].send_cancelled);
        }
        let expected = if saved {
            TransferStatus::WaitingCounterparty
        } else {
            TransferStatus::Initiated
        };
        assert_eq!(status(&wallet, idx), expected);
        stored_consignment_hash(&posted);
        // every recipient has ACKed
        clean.remove();
        let clean = rpc_mock(&mut proxy, "ack.clean", RELEASED);
        Cancelled {
            wallet,
            online,
            _proxy: proxy,
            clean,
            asset_id,
            signed,
            txid,
            tx,
            idx,
        }
    }

    // The hash of the consignment in the `posted` request, checked as the recipient checks it.
    fn stored_consignment_hash(posted: &OnceLock<Vec<u8>>) -> String {
        let body = posted.get().unwrap();
        let text = String::from_utf8_lossy(body);
        let field = |name: &str| {
            let (_, value) = text.split_once(&format!(r#""{name}":""#)).unwrap();
            value[..64].to_string()
        };
        let hash = field("consignment_hash");
        let head: &[u8] = b"filename=\"consignment\"\r\n\r\n";
        let start = body.windows(head.len()).position(|w| w == head).unwrap() + head.len();
        let end = body.windows(4).rposition(|w| w == b"\r\n--").unwrap();
        Wallet::decrypt_blob_with_shared_key(
            body[start..end].to_vec(),
            Encryption::Required,
            &RECIPIENT_SEED,
            &field("sender_pk"),
            &hash,
        )
        .unwrap();
        hash
    }

    fn assert_reserved(c: &Cancelled) {
        let reserved = c.wallet.get_reserved_outpoints().unwrap();
        let inputs = tx_inputs(&c.tx);
        assert!(!reserved.is_empty());
        assert!(reserved.iter().all(|o| inputs.contains(o)));
    }

    fn assert_released(c: &Cancelled) {
        assert!(c.wallet.get_reserved_outpoints().unwrap().is_empty());
        let balance = c.wallet.get_asset_balance(c.asset_id.clone()).unwrap();
        assert!(balance.settled > 0);
        assert_eq!(balance.spendable, balance.settled);
    }

    #[test]
    fn send_post_error_revoked_fail_after_ack() {
        let mut c = cancelled_send(false);
        assert_reserved(&c);
        let online = c.online.clone();
        assert!(block_on(c.wallet.refresh(online.clone(), None, vec![], true)).is_ok());
        assert_eq!(status(&c.wallet, c.idx), TransferStatus::Initiated);
        assert_eq!(
            block_on(
                c.wallet
                    .fail_transfers(online.clone(), Some(c.idx), false, true)
            ),
            Ok(true)
        );
        assert_eq!(status(&c.wallet, c.idx), TransferStatus::Failed);
        c.clean.assert();
        assert_eq!(
            send_end_err(&mut c.wallet, &online, &c.signed),
            Error::CannotEndTransfer {
                txid: c.txid.clone()
            }
        );
        assert_released(&c);
    }

    #[test]
    fn send_cancelled_saved_fail_after_ack() {
        let mut c = cancelled_send(true);
        assert_reserved(&c);
        let online = c.online.clone();
        BROADCAST_TXIDS.with_borrow_mut(Vec::clear);
        assert!(block_on(c.wallet.refresh(online.clone(), None, vec![], true)).is_ok());
        assert_eq!(batch_transfer_row(&c.wallet, c.idx).ack, Some(true));
        assert_eq!(
            status(&c.wallet, c.idx),
            TransferStatus::WaitingCounterparty
        );
        assert!(BROADCAST_TXIDS.with_borrow(Vec::is_empty));
        assert_eq!(
            block_on(c.wallet.fail_transfers(online, Some(c.idx), false, true)),
            Ok(true)
        );
        assert_eq!(status(&c.wallet, c.idx), TransferStatus::Failed);
        c.clean.assert();
        assert_released(&c);
    }

    #[test]
    fn send_cancelled_saved_completes_if_on_chain() {
        for fail in [false, true] {
            let mut c = cancelled_send(true);
            let raw = bdk_wallet::bitcoin::consensus::serialize(&c.tx);
            let url = fake_esplora(esplora_route(Some(raw)));
            let online = use_esplora(&mut c.wallet, url);
            if fail {
                assert_eq!(
                    block_on(c.wallet.fail_transfers(online, Some(c.idx), false, true)),
                    Err(Error::CannotFailBatchTransfer)
                );
            } else {
                assert!(block_on(c.wallet.refresh(online, None, vec![], true)).is_ok());
            }
            assert_eq!(
                status(&c.wallet, c.idx),
                TransferStatus::WaitingConfirmations
            );
            c.clean.expect(0).assert();
        }
    }

    // The sender proxy serves an ACK with the signature map `signatures`. The TX is on-chain when
    // `broadcast` is set, else the deadlines pass.
    fn bad_ack_signature(signatures: &str, broadcast: bool) {
        let (mut wallet, online) = rgb_op_setup(2);
        let (_, signed) = begin_rgb_send(&mut wallet, online, true);
        let tx = Psbt::from_str(&signed).unwrap().extract_tx().unwrap();
        let txid = tx.compute_txid().to_string();
        let tx = bdk_wallet::bitcoin::consensus::serialize(&tx);
        wallet.transfer_artifacts.get_mut(&txid).unwrap().signed_tx = Some(tx.clone());
        let online = use_esplora(&mut wallet, fake_esplora(esplora_route(None)));
        let mut server = mockito::Server::new();
        let _ack = rpc_mock(
            &mut server,
            "ack.get",
            &format!(
                r#"{{"jsonrpc":"2.0","id":null,"result":{{"acks":{{"transfer":true}},"signatures":{signatures}}}}}"#
            ),
        );
        let now = now().unix_timestamp();
        let idx = seed_outgoing(
            &wallet,
            &txid,
            TransferStatus::WaitingCounterparty,
            Some(now + 1000),
            None,
            &server.url(),
            None,
        );
        let set = |wallet: &Wallet, expiration: i64, deadline: i64| {
            let mut batch = DbBatchTransferActMod {
                idx: ActiveValue::Set(idx),
                expiration: ActiveValue::Set(Some(expiration)),
                broadcast_deadline: ActiveValue::Set(Some(deadline)),
                ..Default::default()
            };
            wallet.database.update_batch_transfer(&mut batch).unwrap();
        };
        let assert_waiting = |wallet: &mut Wallet, online: Online| {
            let res = block_on(wallet.refresh(online, None, vec![], true)).unwrap();
            assert!(matches!(
                res[&idx].failure,
                Some(Error::InvalidContentSignature)
            ));
            let res = block_on(wallet.fail_transfers(online, Some(idx), false, true));
            assert_eq!(res, Err(Error::CannotFailBatchTransfer));
            let res = block_on(wallet.fail_transfers(online, None, false, true));
            assert_eq!(res, Ok(false));
            assert_eq!(status(wallet, idx), TransferStatus::WaitingCounterparty);
        };

        assert_waiting(&mut wallet, online);
        if broadcast {
            let online = use_esplora(&mut wallet, fake_esplora(esplora_route(Some(tx))));
            let res = block_on(wallet.refresh(online, None, vec![], true)).unwrap();
            assert!(res[&idx].failure.is_none());
            assert_eq!(
                res[&idx].updated_status,
                Some(TransferStatus::WaitingConfirmations)
            );
            assert_eq!(status(&wallet, idx), TransferStatus::WaitingConfirmations);
        } else {
            // expiration alone is not enough
            set(&wallet, now - 400, now + 1000);
            assert_waiting(&mut wallet, online);
            set(&wallet, now - 1000, now - 400);
            let res = block_on(wallet.fail_transfers(online, Some(idx), false, true));
            assert_eq!(res, Ok(true));
            assert_eq!(status(&wallet, idx), TransferStatus::Failed);
        }
    }

    #[test]
    fn wait_ack_stores_a_valid_signature() {
        let (psbt, txid) = dummy_psbt();
        let (mut wallet, online) = setup_at(&fake_esplora(esplora_route(None)));
        let mut server = mockito::Server::new();
        // a NACK signed by the recipient
        let _ack = rpc_mock(&mut server, "ack.get", &ack_get_body(RECIPIENT_SEED, false));
        let now = now().unix_timestamp();
        let idx = seed_outgoing(
            &wallet,
            &txid,
            TransferStatus::WaitingCounterparty,
            Some(now + 1000),
            None,
            &server.url(),
            None,
        );
        wallet.transfer_artifacts.insert(
            txid,
            TransferArtifacts {
                signed_tx: Some(raw_tx(&psbt)),
                ..artifacts(BTreeMap::new())
            },
        );
        let res = block_on(wallet.refresh(online, None, vec![], true)).unwrap();
        assert_eq!(res[&idx].failure, None);
        assert_eq!(res[&idx].updated_status, Some(TransferStatus::Failed));
        let transfer = wallet.database.iter_transfers().unwrap().pop().unwrap();
        assert_eq!(transfer.ack, Some(false));
        assert!(transfer.ack_signature.is_some());
    }

    // the recipient ACKed but the transfer expired on the sender side: the TX was released, so
    // the transfer cannot be failed
    #[test]
    fn sender_expired_after_recipient_ack() {
        let (psbt, txid) = dummy_psbt();
        let (mut wallet, online) = setup_at(&fake_esplora(esplora_route(None)));
        let mut server = mockito::Server::new();
        let _ack = rpc_mock(&mut server, "ack.get", &ack_get_body(RECIPIENT_SEED, true));
        let _clean = rpc_mock(&mut server, "ack.clean", ERROR_BODY);
        let now = now().unix_timestamp();
        let idx = seed_outgoing(
            &wallet,
            &txid,
            TransferStatus::WaitingCounterparty,
            Some(now - 400),
            Some(now + 1000),
            &server.url(),
            None,
        );
        let mut transfer: DbTransferActMod = wallet
            .database
            .iter_transfers()
            .unwrap()
            .pop()
            .unwrap()
            .into();
        transfer.invoice_expiration = ActiveValue::Set(Some(now - 1000));
        wallet.database.update_transfer(&mut transfer).unwrap();
        wallet.transfer_artifacts.insert(
            txid,
            TransferArtifacts {
                signed_tx: Some(raw_tx(&psbt)),
                ..artifacts(BTreeMap::new())
            },
        );
        let res = block_on(wallet.fail_transfers(online.clone(), None, false, true));
        // the ACK is signed, so the TX was released: nothing is failed, even though the TX is not
        // on-chain and the transfer has expired
        assert_eq!(res, Ok(false));
        assert_eq!(status(&wallet, idx), TransferStatus::WaitingCounterparty);

        use bdk_wallet::bitcoin::{Transaction, TxIn, TxOut};
        use bdk_wallet::chain::{ConfirmationBlockTime, TxUpdate};
        let conflict = Transaction {
            version: bdk_wallet::bitcoin::transaction::Version::TWO,
            lock_time: bdk_wallet::bitcoin::absolute::LockTime::ZERO,
            input: vec![TxIn {
                previous_output: Psbt::from_str(&psbt).unwrap().unsigned_tx.input[0]
                    .previous_output,
                ..Default::default()
            }],
            output: vec![TxOut {
                value: BdkAmount::from_sat(1000),
                script_pubkey: wallet
                    .bdk_wallet
                    .reveal_next_address(KeychainKind::External)
                    .script_pubkey(),
            }],
        };
        let anchor = ConfirmationBlockTime {
            block_id: wallet.bdk_wallet.local_chain().tip().block_id(),
            confirmation_time: 1,
        };
        let mut tx_update = TxUpdate::default();
        tx_update.anchors.insert((anchor, conflict.compute_txid()));
        tx_update.txs.push(Arc::new(conflict));
        wallet
            .bdk_wallet
            .apply_update(bdk_wallet::Update {
                tx_update,
                ..Default::default()
            })
            .unwrap();
        let res = block_on(wallet.fail_transfers(online, None, false, true));
        assert_eq!(res, Ok(true));
        assert_eq!(status(&wallet, idx), TransferStatus::Failed);
    }

    // the sender proxy lost the operation
    #[test]
    fn sender_proxy_lost_operation() {
        let (psbt, txid) = dummy_psbt();
        let (mut wallet, online) = setup_at(&fake_esplora(esplora_route(None)));
        let mut server = mockito::Server::new();
        let _ack = rpc_mock(&mut server, "ack.get", ERROR_BODY);
        let _clean = rpc_mock(&mut server, "ack.clean", ERROR_BODY);
        let now = now().unix_timestamp();
        let idx = seed_outgoing(
            &wallet,
            &txid,
            TransferStatus::WaitingCounterparty,
            Some(now + 1000),
            None,
            &server.url(),
            None,
        );
        wallet.transfer_artifacts.insert(
            txid,
            TransferArtifacts {
                signed_tx: Some(raw_tx(&psbt)),
                ..artifacts(BTreeMap::new())
            },
        );
        let set = |wallet: &Wallet, expiration, deadline| {
            let mut updated: DbBatchTransferActMod = wallet
                .database
                .iter_batch_transfers()
                .unwrap()
                .pop()
                .unwrap()
                .into();
            updated.expiration = ActiveValue::Set(Some(expiration));
            updated.broadcast_deadline = ActiveValue::Set(deadline);
            wallet.database.update_batch_transfer(&mut updated).unwrap();
        };

        // not expired: the refresh reports it and the fail is denied
        let res = block_on(wallet.refresh(online.clone(), None, vec![], true)).unwrap();
        assert!(matches!(res[&idx].failure, Some(Error::OperationNotFound)));
        assert_eq!(status(&wallet, idx), TransferStatus::WaitingCounterparty);
        assert_eq!(last_operation(&wallet), None);
        let res = block_on(wallet.fail_transfers(online.clone(), Some(idx), false, true));
        assert_eq!(res, Err(Error::CannotFailBatchTransfer));
        assert!(last_operation(&wallet).is_some());

        // expired, but the broadcast deadline is not past
        set(&wallet, now - 400, Some(now + 1000));
        let res = block_on(wallet.fail_transfers(online.clone(), Some(idx), false, true));
        assert_eq!(res, Err(Error::CannotFailBatchTransfer));
        assert_eq!(status(&wallet, idx), TransferStatus::WaitingCounterparty);

        // past the broadcast deadline
        set(&wallet, now - 1000, Some(now - 400));
        let res = block_on(wallet.fail_transfers(online, Some(idx), false, true));
        assert_eq!(res, Ok(true));
        assert_eq!(status(&wallet, idx), TransferStatus::Failed);
    }

    #[test]
    fn recipient_waits_for_the_broadcast_deadline() {
        let (_, txid) = dummy_psbt();
        let paths = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let seen = paths.clone();
        let inner = esplora_route(None);
        let url = fake_esplora(move |path| {
            seen.lock().unwrap().push(path.to_string());
            inner(path)
        });
        let (mut wallet, online) = setup_at(&url);
        let now = now().unix_timestamp();
        wallet
            .received_signed_txs
            .insert(s!("dir"), raw_tx(&dummy_psbt().0));
        for expected in [
            TransferStatus::WaitingBroadcast,
            TransferStatus::WaitingConfirmations,
        ] {
            let idx = seed_batch(&wallet, &txid, expected, true, Some(now + 5000));
            set_receive_dir(&wallet, idx, "dir");
            let mut updated: DbBatchTransferActMod = wallet
                .database
                .iter_batch_transfers()
                .unwrap()
                .into_iter()
                .find(|bt| bt.idx == idx)
                .unwrap()
                .into();
            updated.broadcast_deadline = ActiveValue::Set(Some(now + 1000));
            wallet.database.update_batch_transfer(&mut updated).unwrap();
            paths.lock().unwrap().clear();
            let res = block_on(wallet.refresh(online.clone(), None, vec![], true)).unwrap();
            assert_eq!(res[&idx].updated_status, None);
            assert_eq!(status(&wallet, idx), expected);
            // the TX is unknown to the indexer, so it is broadcast again
            assert!(paths.lock().unwrap().iter().any(|p| p.ends_with("/tx")));
            let mut updated: DbBatchTransferActMod = wallet
                .database
                .iter_batch_transfers()
                .unwrap()
                .into_iter()
                .find(|bt| bt.idx == idx)
                .unwrap()
                .into();
            updated.status = ActiveValue::Set(TransferStatus::Failed);
            wallet.database.update_batch_transfer(&mut updated).unwrap();
        }
    }

    #[test]
    fn recipient_fails_unconfirmed_past_the_deadline() {
        let (_, txid) = dummy_psbt();
        for (initial, route_raw) in [
            (TransferStatus::WaitingBroadcast, false),
            (TransferStatus::WaitingConfirmations, true),
        ] {
            let raw = route_raw.then(|| raw_tx(&dummy_psbt().0));
            let (mut wallet, online) = setup_at(&fake_esplora(esplora_route(raw)));
            let now = now().unix_timestamp();
            let idx = seed_batch(&wallet, &txid, initial, true, Some(now - 100_000));
            let mut updated: DbBatchTransferActMod = wallet
                .database
                .iter_batch_transfers()
                .unwrap()
                .pop()
                .unwrap()
                .into();
            updated.broadcast_deadline =
                ActiveValue::Set(Some(now - i64::from(CONFIRMATION_MARGIN_SECS) - 10));
            wallet.database.update_batch_transfer(&mut updated).unwrap();
            let res = block_on(wallet.refresh(online, None, vec![], true)).unwrap();
            assert_eq!(res[&idx].updated_status, Some(TransferStatus::Failed));
            assert_eq!(status(&wallet, idx), TransferStatus::Failed);
        }
    }

    // an out-of-band receive in WaitingBroadcast does not call a sender proxy
    #[test]
    fn out_of_band_waiting_broadcast_watches_the_chain_only() {
        let (mut wallet, online) = setup_at(&fake_esplora(esplora_route(None)));
        let mut server = mockito::Server::new();
        let proxy = server.mock("POST", "/").expect(0).create();
        let exp = (now().unix_timestamp() + 3600) as u64;
        let data = block_on(wallet.witness_receive(
            None,
            None,
            Assignment::Any,
            ReceiveAmountPolicy::Whatever,
            exp,
            vec![],
            1,
            None,
            None,
            None,
        ))
        .unwrap();
        let idx = data.batch_transfer_idx;
        let mut batch = DbBatchTransferActMod {
            idx: ActiveValue::Set(idx),
            txid: ActiveValue::Set(Some("44".repeat(32))),
            status: ActiveValue::Set(TransferStatus::WaitingBroadcast),
            ..Default::default()
        };
        wallet.database.update_batch_transfer(&mut batch).unwrap();
        let transfer = batch_transfer_row(&wallet, idx);
        let mut updated: DbTransferActMod = transfer.clone().into();
        updated.proxy_transfer_id = ActiveValue::Set(Some(s!("transfer")));
        updated.consignment_hash = ActiveValue::Set(Some("00".repeat(32)));
        wallet.database.update_transfer(&mut updated).unwrap();
        wallet
            .save_sender_transport_endpoint(transfer.idx, &server.url())
            .unwrap();
        let res = block_on(wallet.refresh(online, None, vec![], true)).unwrap();
        assert_eq!(res[&idx].updated_status, None);
        assert_eq!(res[&idx].failure, None);
        assert_eq!(status(&wallet, idx), TransferStatus::WaitingBroadcast);
        proxy.assert();
    }

    fn insert_sender_meta(wallet: &mut Wallet, transfer: &DbTransfer, url: &str) {
        wallet.received_consignment_meta.insert(
            wallet.get_receive_dir(transfer),
            ReceivedConsignmentMeta {
                proxy_url: Some(url.into()),
                transfer_id: Some(s!("transfer")),
                sender_transport_endpoint: url.into(),
                sender_pubkey: sender_pk(),
                consignment_hash: "00".repeat(32),
                batch: false,
            },
        );
    }

    // the ACK refresh takes no broadcast deadline from an expires_at outside the invoice validity
    #[test]
    fn wait_broadcast_refuses_untrusted_expires_at() {
        let now = now().unix_timestamp();
        let expiration = now + 3600;
        let accepted = expiration - i64::from(INVOICE_EXPIRATION_MARGIN_SECS);
        let (none, good) = (s!(""), released_fields());
        let other = hostile_fields(HostileRelease::OtherTx);
        // (release, expires_at, stored deadline, expected deadline)
        for (release, expires_at, stored, expected) in [
            (&none, accepted, None, Some(accepted + 100)),
            (&none, expiration + 1, None, None),
            (&none, i64::MAX - 100, None, None),
            (&other, accepted, None, Some(accepted + 100)),
            (&good, accepted, None, Some(accepted + 100)),
            (&good, expiration + 1, Some(now + 1000), Some(now + 1000)),
            (&good, expiration + 1, None, None),
        ] {
            let released = release == &good;
            let (mut wallet, online) = setup_at(&fee_refusing_esplora());
            let mut server = mockito::Server::new();
            let _info = rpc_mock(&mut server, "server.info", INFO_BODY);
            let ack = rpc_mock(
                &mut server,
                "ack.post",
                &format!(
                    r#"{{"jsonrpc":"2.0","id":null,"result":{{"result":true,"expires_at":"{expires_at}"{release}}}}}"#
                ),
            );
            let idx = seed_batch(
                &wallet,
                &dummy_psbt().1,
                TransferStatus::WaitingBroadcast,
                true,
                Some(expiration),
            );
            let mut batch = DbBatchTransferActMod {
                idx: ActiveValue::Set(idx),
                operation_secret_key: ActiveValue::Set(Some(RECIPIENT_SEED.to_vec())),
                broadcast_deadline: ActiveValue::Set(stored),
                ..Default::default()
            };
            wallet.database.update_batch_transfer(&mut batch).unwrap();
            let transfer = wallet.database.iter_transfers().unwrap().pop().unwrap();
            let mut updated: DbTransferActMod = transfer.clone().into();
            updated.proxy_transfer_id = ActiveValue::Set(Some(s!("transfer")));
            updated.consignment_hash = ActiveValue::Set(Some("00".repeat(32)));
            wallet.database.update_transfer(&mut updated).unwrap();
            wallet
                .save_sender_transport_endpoint(transfer.idx, &server.url())
                .unwrap();
            insert_sender_meta(&mut wallet, &transfer, &server.url());
            BROADCAST_TXIDS.with_borrow_mut(Vec::clear);
            let res = block_on(wallet.refresh(online, None, vec![], true)).unwrap();
            let saved = batch_row(&wallet, idx).broadcast_deadline;
            assert_eq!(saved, expected, "expires_at {expires_at}");
            // with a deadline, the refused broadcast of the released TX is retried until then
            if released && expected.is_some() {
                assert_eq!(
                    res[&idx],
                    RefreshedTransfer {
                        updated_status: Some(TransferStatus::WaitingConfirmations),
                        failure: None,
                    }
                );
                assert_eq!(status(&wallet, idx), TransferStatus::WaitingConfirmations);
                assert!(
                    wallet
                        .received_signed_txs
                        .contains_key(&wallet.get_receive_dir(&transfer))
                );
                continue;
            }
            assert_eq!(res[&idx].updated_status, None);
            assert_eq!(status(&wallet, idx), TransferStatus::WaitingBroadcast);
            if released {
                assert!(
                    matches!(res[&idx].failure, Some(Error::MaxFeeExceeded { .. })),
                    "{res:?}"
                );
                continue;
            }
            assert_eq!(res[&idx].failure, None);
            assert!(wallet.received_signed_txs.is_empty());
            assert!(BROADCAST_TXIDS.with_borrow(Vec::is_empty));
            if expected.is_some() {
                continue;
            }

            // a hostile sender proxy cannot keep the receive waiting
            let res = block_on(wallet.refresh(online, None, vec![], true)).unwrap();
            assert_eq!(res[&idx].failure, None);
            assert_eq!(res[&idx].updated_status, None);
            let res = block_on(wallet.fail_transfers(online, Some(idx), false, true));
            assert_eq!(res, Err(Error::CannotFailBatchTransfer));
            assert_eq!(status(&wallet, idx), TransferStatus::WaitingBroadcast);
            ack.remove();
            let _expired = rpc_mock(
                &mut server,
                "ack.post",
                r#"{"jsonrpc":"2.0","id":null,"error":{"code":-105,"message":"expired"}}"#,
            );
            let res = block_on(wallet.refresh(online, None, vec![], true)).unwrap();
            assert_eq!(res[&idx].updated_status, Some(TransferStatus::Failed));
            assert_eq!(res[&idx].failure, None);
        }
    }

    // the first ACK takes no broadcast deadline from an expires_at outside the invoice validity
    #[test]
    fn ack_consignment_refuses_untrusted_expires_at() {
        let now = now().unix_timestamp();
        let expiration = now + 3600;
        let accepted = expiration - i64::from(INVOICE_EXPIRATION_MARGIN_SECS);
        // (released, expires_at, invoice expiration, expected deadline)
        for (released, expires_at, invoice_expiration, expected) in [
            (false, accepted, Some(expiration), Some(accepted + 100)),
            (false, expiration + 1, Some(expiration), None),
            (false, accepted, None, None),
            (true, accepted, Some(expiration), Some(accepted + 100)),
            (true, expiration + 1, Some(expiration), None),
        ] {
            let (mut wallet, _) = setup_at(&fee_refusing_esplora());
            let mut server = mockito::Server::new();
            let release = if released { released_fields() } else { s!("") };
            let _ack = rpc_mock(
                &mut server,
                "ack.post",
                &format!(
                    r#"{{"jsonrpc":"2.0","id":null,"result":{{"result":true,"expires_at":"{expires_at}"{release}}}}}"#
                ),
            );
            let idx = seed_batch(
                &wallet,
                &dummy_psbt().1,
                TransferStatus::WaitingCounterparty,
                true,
                invoice_expiration,
            );
            let batch = wallet
                .database
                .iter_batch_transfers()
                .unwrap()
                .into_iter()
                .find(|bt| bt.idx == idx)
                .unwrap();
            let transfer = wallet.database.iter_transfers().unwrap().pop().unwrap();
            let data = ProxyReceiveData {
                proxy_url: server.url(),
                transfer_id: s!("transfer"),
                sender_proxy: server.url(),
                sender_pubkey: sender_pk(),
                consignment_hash: "00".repeat(32),
                recipient_encryption: Encryption::Optional,
                batch: true,
            };
            let mut updated: DbBatchTransferActMod = batch.clone().into();
            let res = block_on(wallet.ack_consignment(
                &batch,
                &transfer,
                &mut updated,
                &data,
                &RECIPIENT_SEED,
                Some(100),
                None,
            ));
            // the proxy accepts the ACK and releases the TX, the broadcast fails, and without a
            // deadline ack_consignment returns the error
            if released && expected.is_none() {
                assert!(matches!(res, Err(Error::MaxFeeExceeded { .. })), "{res:?}");
                continue;
            }
            let res = res.unwrap().unwrap();
            let status = if released {
                TransferStatus::WaitingConfirmations
            } else {
                TransferStatus::WaitingBroadcast
            };
            assert_eq!(res.status, status);
            assert_eq!(
                res.broadcast_deadline, expected,
                "expires_at {expires_at}, invoice expiration {invoice_expiration:?}"
            );
        }
    }

    // an abort that cuts the broadcast of a released TX keeps the receive, which sends it again
    #[test]
    fn released_tx_kept_when_an_abort_cuts_its_broadcast() {
        let paths = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let recorded = paths.clone();
        let route = esplora_route(None);
        let (mut wallet, online) = setup_at(&fake_esplora(move |p| {
            recorded.lock().unwrap().push(p.to_string());
            if p.ends_with("/tx") {
                ("200 OK", b"ok".to_vec())
            } else {
                route(p)
            }
        }));
        let now = now().unix_timestamp();
        let mut server = mockito::Server::new();
        let _info = rpc_mock(&mut server, "server.info", INFO_BODY);
        let _ack = rpc_mock(
            &mut server,
            "ack.post",
            &format!(
                r#"{{"jsonrpc":"2.0","id":null,"result":{{"result":true{}}}}}"#,
                released_fields()
            ),
        );
        let idx = seed_batch(
            &wallet,
            &dummy_psbt().1,
            TransferStatus::WaitingBroadcast,
            true,
            Some(now + 3600),
        );
        let mut batch = DbBatchTransferActMod {
            idx: ActiveValue::Set(idx),
            operation_secret_key: ActiveValue::Set(Some(RECIPIENT_SEED.to_vec())),
            broadcast_deadline: ActiveValue::Set(Some(now + 1000)),
            ..Default::default()
        };
        wallet.database.update_batch_transfer(&mut batch).unwrap();
        let transfer = wallet.database.iter_transfers().unwrap().pop().unwrap();
        let mut updated: DbTransferActMod = transfer.clone().into();
        updated.proxy_transfer_id = ActiveValue::Set(Some(s!("transfer")));
        updated.consignment_hash = ActiveValue::Set(Some("00".repeat(32)));
        wallet.database.update_transfer(&mut updated).unwrap();
        wallet
            .save_sender_transport_endpoint(transfer.idx, &server.url())
            .unwrap();
        insert_sender_meta(&mut wallet, &transfer, &server.url());
        let sent = |paths: &Arc<std::sync::Mutex<Vec<String>>>| {
            paths.lock().unwrap().iter().any(|p| p.ends_with("/tx"))
        };

        let c = std::rc::Rc::new(crate::AbortController::new());
        crate::utils::ABORT_AT.with_borrow_mut(|a| *a = Some(("broadcast", c.clone())));
        let res = block_on(wallet.with_abort(Some(c.signal()), async |w| {
            w.refresh(online, None, vec![], true).await
        }));
        crate::utils::ABORT_AT.with_borrow_mut(|a| *a = None);
        assert!(c.signal().aborted());
        assert_eq!(res, Err(Error::Aborted));
        assert_eq!(status(&wallet, idx), TransferStatus::WaitingConfirmations);
        assert!(
            wallet
                .received_signed_txs
                .contains_key(&wallet.get_receive_dir(&transfer))
        );
        assert!(!sent(&paths));

        paths.lock().unwrap().clear();
        let res = block_on(wallet.refresh(online, None, vec![], true)).unwrap();
        assert_eq!(
            res[&idx],
            RefreshedTransfer {
                updated_status: None,
                failure: None,
            }
        );
        assert!(sent(&paths));
    }

    #[test]
    fn blind_receive_waits_for_the_retention_grace() {
        let (wallet, _) = setup();
        let now = now().unix_timestamp();
        let idx = seed_batch(
            &wallet,
            "t",
            TransferStatus::WaitingCounterparty,
            true,
            Some(now - 100),
        );
        let transfer = wallet.database.iter_transfers().unwrap().pop().unwrap();
        let mut updated_transfer: DbTransferActMod = transfer.clone().into();
        updated_transfer.recipient_pubkey = ActiveValue::Set(Some(recipient_pubkey()));
        wallet
            .database
            .update_transfer(&mut updated_transfer)
            .unwrap();
        // the recipient proxy is unavailable
        wallet
            .save_transfer_transport_endpoint(
                transfer.idx,
                &LocalTransportEndpoint {
                    transport_type: TransportType::JsonRpc,
                    endpoint: ENDPOINT.to_string(),
                    used: false,
                    usable: true,
                },
            )
            .unwrap();
        let set = |expiration: i64, retention_deadline: i64| {
            let mut updated: DbBatchTransferActMod = wallet
                .database
                .iter_batch_transfers()
                .unwrap()
                .pop()
                .unwrap()
                .into();
            updated.expiration = ActiveValue::Set(Some(expiration));
            updated.retention_deadline = ActiveValue::Set(Some(retention_deadline));
            updated.operation_secret_key = ActiveValue::Set(Some(OPERATION_SEED.to_vec()));
            wallet.database.update_batch_transfer(&mut updated).unwrap();
        };
        let check = || {
            let db_data = wallet.database.get_db_data(false).unwrap();
            let batch = db_data
                .batch_transfers
                .iter()
                .find(|bt| bt.idx == idx)
                .unwrap();
            block_on(wallet.blind_receive_may_be_failed(batch, &db_data)).unwrap()
        };
        // the invoice expired, but not on the clocks of the proxies
        set(now - 100, now + 1000);
        assert!(!check());
        // expired beyond the skew margin, the proxy cannot answer before the retention deadline
        set(now - 400, now + 1000);
        assert!(!check());
        // past the retention deadline, but not beyond the skew margin
        set(now - 1000, now - 200);
        assert!(!check());
        // a retention deadline at the end of time
        set(now - 1000, i64::MAX);
        assert!(!check());
        // past the retention deadline beyond the skew margin
        set(now - 1000, now - 400);
        assert!(check());
    }

    #[test]
    fn blind_receive_waits_for_the_proxy() {
        let (wallet, _) = setup();
        let now = now().unix_timestamp();
        let mut server = mockito::Server::new();
        let idx = seed_batch(
            &wallet,
            "t",
            TransferStatus::WaitingCounterparty,
            true,
            Some(now - 400),
        );
        let mut updated: DbBatchTransferActMod = wallet
            .database
            .iter_batch_transfers()
            .unwrap()
            .pop()
            .unwrap()
            .into();
        updated.retention_deadline = ActiveValue::Set(Some(now + 1000));
        updated.operation_secret_key = ActiveValue::Set(Some(OPERATION_SEED.to_vec()));
        wallet.database.update_batch_transfer(&mut updated).unwrap();
        let transfer = wallet.database.iter_transfers().unwrap().pop().unwrap();
        let mut updated_transfer: DbTransferActMod = transfer.clone().into();
        updated_transfer.recipient_pubkey = ActiveValue::Set(Some(recipient_pubkey()));
        wallet
            .database
            .update_transfer(&mut updated_transfer)
            .unwrap();
        wallet
            .save_transfer_transport_endpoint(
                transfer.idx,
                &LocalTransportEndpoint {
                    transport_type: TransportType::JsonRpc,
                    endpoint: server.url(),
                    used: false,
                    usable: true,
                },
            )
            .unwrap();
        let check = |wallet: &Wallet| {
            let db_data = wallet.database.get_db_data(false).unwrap();
            let batch = db_data
                .batch_transfers
                .iter()
                .find(|bt| bt.idx == idx)
                .unwrap();
            block_on(wallet.blind_receive_may_be_failed(batch, &db_data)).unwrap()
        };
        // a transfer to the invoice is pending on the proxy
        let pending = rpc_mock(
            &mut server,
            "transfer.list",
            r#"{"jsonrpc":"2.0","id":null,"result":{"transfer":"pending"}}"#,
        );
        assert!(!check(&wallet));
        pending.remove();
        // nothing is pending
        let _empty = rpc_mock(
            &mut server,
            "transfer.list",
            r#"{"jsonrpc":"2.0","id":null,"result":{}}"#,
        );
        assert!(check(&wallet));
    }

    #[test]
    fn transport_endpoint_kinds() {
        let (psbt, txid) = dummy_psbt();
        let (mut wallet, online) = setup_at(&fake_esplora(esplora_route(None)));
        let mut sender_proxy = mockito::Server::new();
        let ack = rpc_mock(&mut sender_proxy, "ack.get", ACK_GET_EMPTY);
        let now = now().unix_timestamp();
        let idx = seed_outgoing(
            &wallet,
            &txid,
            TransferStatus::WaitingCounterparty,
            Some(now + 1000),
            None,
            &sender_proxy.url(),
            None,
        );
        let transfer = wallet.database.iter_transfers().unwrap().pop().unwrap();
        wallet
            .save_transfer_transport_endpoint(
                transfer.idx,
                &LocalTransportEndpoint {
                    transport_type: TransportType::JsonRpc,
                    endpoint: ENDPOINT.to_string(),
                    used: true,
                    usable: true,
                },
            )
            .unwrap();
        wallet.transfer_artifacts.insert(
            txid,
            TransferArtifacts {
                signed_tx: Some(raw_tx(&psbt)),
                ..artifacts(BTreeMap::new())
            },
        );

        // the listing tells the two apart
        let listed = wallet
            .list_transfers(AssetFilter::AnyOrNone, TransferScope::All)
            .unwrap()
            .into_iter()
            .find(|t| t.batch_transfer_idx == idx)
            .unwrap();
        assert_eq!(listed.transport_endpoints.len(), 1);
        assert_eq!(listed.transport_endpoints[0].endpoint, ENDPOINT);
        assert_eq!(listed.sender_transport_endpoint, Some(sender_proxy.url()));

        // the ACKs are polled on the sender proxy, not on the recipient one
        block_on(wallet.refresh(online, None, vec![], true)).unwrap();
        ack.assert();
    }

    #[test]
    fn refresh_rolls_back_only_the_failed_transfer() {
        let (psbt, txid) = dummy_psbt();
        let (mut wallet, online) = setup_at(&fake_esplora(esplora_route(None)));
        let mut nack_server = mockito::Server::new();
        let _nack = rpc_mock(
            &mut nack_server,
            "ack.get",
            &ack_get_body(RECIPIENT_SEED, false),
        );
        let mut ack_server = mockito::Server::new();
        let _ack = rpc_mock(
            &mut ack_server,
            "ack.get",
            &ack_get_body(RECIPIENT_SEED, true),
        );
        let expiration = Some(now().unix_timestamp() + 1000);
        let status_before = TransferStatus::WaitingCounterparty;
        let seed = |txid: &str, url: &str| {
            seed_outgoing(&wallet, txid, status_before, expiration, None, url, None)
        };
        let first = seed(&"11".repeat(32), &nack_server.url());
        let second = seed(&txid, &ack_server.url());
        let third = seed(&"22".repeat(32), &nack_server.url());
        wallet.transfer_artifacts.insert(
            txid.clone(),
            TransferArtifacts {
                signed_tx: Some(raw_tx(&psbt)),
                ..artifacts(BTreeMap::new())
            },
        );

        let res = block_on(wallet.refresh(online, None, vec![], true)).unwrap();

        assert!(matches!(
            res[&second].failure,
            Some(Error::FailedBroadcast { .. })
        ));
        assert_eq!(status(&wallet, second), status_before);
        let transfer = batch_transfer_row(&wallet, second);
        assert_eq!(transfer.ack, None);
        assert_eq!(transfer.ack_signature, None);
        assert!(wallet.transfer_artifacts.contains_key(&txid));
        for idx in [first, third] {
            assert_eq!(res[&idx].failure, None);
            assert_eq!(status(&wallet, idx), TransferStatus::Failed);
            assert_eq!(batch_transfer_row(&wallet, idx).ack, Some(false));
        }
    }

    #[test]
    fn refresh_rolls_back_a_receive_and_keeps_its_consignment() {
        let (mut wallet, online) = setup();
        let mut server = mockito::Server::new();
        let _ack = rpc_mock(&mut server, "ack.post", "not valid json");
        let expiration = now().unix_timestamp() + 3600;
        let idx = seed_receive_with_consignment(&mut wallet, &server.url(), expiration);

        let res = block_on(wallet.refresh(online, None, vec![], true)).unwrap();

        assert!(matches!(res[&idx].failure, Some(Error::Proxy { .. })));
        assert_receive_rolled_back(&wallet, idx);
    }

    fn set_receive_dir(wallet: &Wallet, batch_idx: i32, dir: &str) {
        let mut transfer: DbTransferActMod = batch_transfer_row(wallet, batch_idx).into();
        transfer.receive_dir = ActiveValue::Set(Some(dir.to_string()));
        wallet.database.update_transfer(&mut transfer).unwrap();
    }

    fn received_mint(n: u64) -> ReceivedMint {
        ReceivedMint {
            opid: format!("opid{n}"),
            lock_id: s!("lock"),
            amount: n,
            before_block: 1,
            evm_chain_id: 1,
            bridge_contract: s!("bridge"),
        }
    }

    #[test]
    fn get_received_mint_lists_each_transfer() {
        let (mut wallet, _) = setup();
        let rcv_status = TransferStatus::WaitingCounterparty;
        let i1 = seed_batch(&wallet, &"11".repeat(32), rcv_status, true, None);
        let i2 = seed_batch(&wallet, &"22".repeat(32), rcv_status, true, None);
        seed_batch(&wallet, &"44".repeat(32), rcv_status, false, None);
        set_receive_dir(&wallet, i1, "dir_1");
        set_receive_dir(&wallet, i2, "dir_2");
        let (m1, m2) = (received_mint(1), received_mint(2));
        wallet.received_mints.insert(s!("dir_1"), m1.clone());
        wallet.received_mints.insert(s!("dir_2"), m2.clone());
        // the key of the outgoing transfer
        wallet
            .received_mints
            .insert(s!("recipient"), received_mint(3));
        let mints = |w: &Wallet, rid: &str| w.get_received_mint(rid.to_string()).unwrap();

        assert_eq!(mints(&wallet, "recipient"), vec![m1, m2]);
        assert!(mints(&wallet, "unknown").is_empty());
        assert!(mints(&wallet, "dir_1").is_empty());
    }

    #[test]
    fn received_data_kept_per_transfer() {
        let (mut wallet, _) = setup();
        let server = mockito::Server::new();
        let expiration = now().unix_timestamp() + 3600;
        let script = new_script(&mut wallet);
        let rid = recipient_id_from_script_buf(script, BitcoinNetwork::Regtest);
        let mut seed = |dir: &str, transfer_id: &str| {
            let idx = seed_receive_with_consignment(&mut wallet, &server.url(), expiration);
            let mut transfer: DbTransferActMod = batch_transfer_row(&wallet, idx).into();
            transfer.recipient_id = ActiveValue::Set(Some(rid.clone()));
            transfer.receive_dir = ActiveValue::Set(Some(dir.to_string()));
            wallet.database.update_transfer(&mut transfer).unwrap();
            let consignment = wallet.received_consignments.remove("recipient").unwrap();
            wallet
                .received_consignments
                .insert(dir.to_string(), consignment);
            let mut meta = wallet
                .received_consignment_meta
                .remove("recipient")
                .unwrap();
            meta.transfer_id = Some(transfer_id.to_string());
            wallet
                .received_consignment_meta
                .insert(dir.to_string(), meta);
            idx
        };
        let i1 = seed("dir_1", "transfer_1");
        let i2 = seed("dir_2", "transfer_2");
        wallet
            .received_consignments
            .insert(s!("dir_2"), b"other".to_vec());
        wallet.received_signed_txs.insert(s!("dir_2"), vec![2]);
        // the digest does not match, so the locks are ignored
        wallet
            .pending_mint_locks
            .insert(s!("dir_2"), pending_mint_locks());
        // a known mint gets no NACK
        let (m1, m2) = (received_mint(1), received_mint(2));
        wallet.received_mints.insert(s!("dir_1"), m1.clone());
        wallet.received_mints.insert(s!("dir_2"), m2.clone());
        assert_eq!(
            wallet.get_received_mint(rid.clone()).unwrap(),
            vec![m1, m2.clone()]
        );
        let wait = |wallet: &mut Wallet, idx: i32| {
            let db_data = wallet.database.get_db_data(false).unwrap();
            let bt = db_data
                .batch_transfers
                .iter()
                .find(|bt| bt.idx == idx)
                .unwrap()
                .clone();
            block_on(wallet._wait_consignment_async(&bt, &db_data)).unwrap();
        };

        // the refusal of one transfer keeps the data of the other
        wait(&mut wallet, i1);
        assert_eq!(status(&wallet, i1), TransferStatus::Failed);
        assert_eq!(
            batch_transfer_row(&wallet, i1).proxy_transfer_id,
            Some(s!("transfer_1"))
        );
        assert!(!wallet.received_consignments.contains_key("dir_1"));
        assert!(!wallet.received_consignment_meta.contains_key("dir_1"));
        assert_eq!(wallet.received_consignments["dir_2"], b"other");
        assert_eq!(
            wallet.received_consignment_meta["dir_2"].transfer_id,
            Some(s!("transfer_2"))
        );
        assert!(wallet.received_signed_txs.contains_key("dir_2"));
        assert!(wallet.pending_mint_locks.contains_key("dir_2"));
        assert_eq!(status(&wallet, i2), TransferStatus::WaitingCounterparty);
        assert_eq!(batch_transfer_row(&wallet, i2).proxy_transfer_id, None);
        assert_eq!(wallet.get_received_mint(rid.clone()).unwrap(), vec![m2]);

        wait(&mut wallet, i2);
        assert_eq!(status(&wallet, i2), TransferStatus::Failed);
        assert_eq!(
            batch_transfer_row(&wallet, i2).proxy_transfer_id,
            Some(s!("transfer_2"))
        );
        assert!(!wallet.received_consignments.contains_key("dir_2"));
        assert!(!wallet.received_consignment_meta.contains_key("dir_2"));
        assert!(!wallet.received_signed_txs.contains_key("dir_2"));
        assert!(!wallet.pending_mint_locks.contains_key("dir_2"));
        assert!(wallet.get_received_mint(rid.clone()).unwrap().is_empty());

        // a transfer with no receive dir keeps its data under its raw recipient ID
        let mut transfer = batch_transfer_row(&wallet, i2);
        transfer.receive_dir = None;
        assert_eq!(wallet.get_receive_dir(&transfer), rid);
        // data under the normalized recipient ID belongs to no transfer
        let normalized = wallet.normalize_recipient_id(&rid);
        assert_ne!(normalized, rid);
        wallet
            .received_signed_txs
            .insert(normalized.clone(), vec![3]);
        wallet.clear_received_data(&transfer);
        assert!(wallet.received_signed_txs.contains_key(&normalized));
    }

    #[test]
    fn fail_transfers_expired_send_with_failing_ack() {
        let (mut wallet, online) = setup_at(&fake_esplora(esplora_route(None)));
        let mut server = mockito::Server::new();
        let _ack = rpc_mock(&mut server, "ack.get", "not valid json");
        let _clean = rpc_mock(&mut server, "ack.clean", TRUE_BODY);
        let now = now().unix_timestamp();
        let status_before = TransferStatus::WaitingCounterparty;
        let seed = |txid: &str| {
            seed_outgoing(
                &wallet,
                txid,
                status_before,
                Some(now + 1000),
                None,
                &server.url(),
                None,
            )
        };
        let single = seed(&"11".repeat(32));
        let all = seed(&"22".repeat(32));

        // before the expiration the error can be transient
        let res = block_on(wallet.refresh(online.clone(), None, vec![], true)).unwrap();
        assert!(matches!(res[&single].failure, Some(Error::Proxy { .. })));
        assert!(matches!(res[&all].failure, Some(Error::Proxy { .. })));
        let res = block_on(wallet.fail_transfers(online.clone(), Some(single), false, true));
        assert!(matches!(res, Err(Error::Proxy { .. })));
        let res = block_on(wallet.fail_transfers(online.clone(), None, false, true));
        assert_eq!(res, Ok(false));
        assert_eq!(status(&wallet, single), status_before);
        assert_eq!(status(&wallet, all), status_before);

        let expired = now - i64::from(PROXY_CLOCK_SKEW_MARGIN_SECS) - 1;
        set_expiration(&wallet, single, expired);
        set_expiration(&wallet, all, expired);
        let res = block_on(wallet.fail_transfers(online.clone(), Some(single), false, true));
        assert_eq!(res, Ok(true));
        assert_eq!(status(&wallet, single), TransferStatus::Failed);
        assert_eq!(status(&wallet, all), status_before);
        let res = block_on(wallet.fail_transfers(online, None, false, true));
        assert_eq!(res, Ok(true));
        assert_eq!(status(&wallet, all), TransferStatus::Failed);
    }

    // an issuance does not use the inputs of a pending send
    #[test]
    fn no_issue_on_pending_send() {
        let nia_ifa_wallet = || {
            let tw = make_test_wallet();
            let mut wd = tw.get_wallet_data();
            wd.supported_schemas = vec![AssetSchema::Nia, AssetSchema::Ifa];
            Wallet::build(wd, tw.get_keys()).unwrap()
        };
        let txos_of = |w: &Wallet, asset_id: &str| -> HashSet<i32> {
            asset_colorings(w, asset_id)
                .into_iter()
                .map(|(t, _)| t)
                .collect()
        };
        let txid = "11".repeat(32);
        let issue_nia =
            |w: &Wallet, amount| w.issue_asset_nia(s!("NIA"), s!("Nia"), 0, vec![amount]);
        let issue_ifa = |w: &Wallet, amount, inflation: Vec<u64>| {
            w.issue_asset_ifa(
                Some(s!("IFA")),
                s!("Ifa"),
                0,
                vec![amount],
                inflation,
                None,
                false,
                None,
                false,
            )
        };

        // NIA
        let w = nia_ifa_wallet();
        let vout0 = seed_txo(&w, &txid, 0);
        let asset_1 = issue_nia(&w, 1000).unwrap().asset_id;
        assert_eq!(txos_of(&w, &asset_1), HashSet::from([vout0]));
        let batch = pending_send_on(&w, &[(vout0, Assignment::Fungible(1000))]);
        assert!(matches!(
            issue_nia(&w, 2000),
            Err(Error::InsufficientAllocationSlots)
        ));
        let vout1 = seed_txo(&w, &txid, 1);
        let asset_2 = issue_nia(&w, 2000).unwrap().asset_id;
        assert_eq!(txos_of(&w, &asset_2), HashSet::from([vout1]));
        confirm(&w, batch, &[vout0]);
        let asset_3 = issue_nia(&w, 3000).unwrap().asset_id;
        assert!(!txos_of(&w, &asset_3).contains(&vout0));

        // IFA, with the fungible and the inflation inputs pending
        let w = nia_ifa_wallet();
        seed_txo(&w, &txid, 0);
        seed_txo(&w, &txid, 1);
        let asset_1 = issue_ifa(&w, 1000, vec![500]).unwrap().asset_id;
        let inputs = asset_colorings(&w, &asset_1);
        assert_eq!(txos_of(&w, &asset_1).len(), 2);
        let mut assignments: Vec<Assignment> = inputs.iter().map(|(_, a)| a.clone()).collect();
        assignments.sort_by_key(|a| a.main_amount());
        assert_eq!(
            assignments,
            vec![Assignment::InflationRight(500), Assignment::Fungible(1000)]
        );
        let batch = pending_send_on(&w, &inputs);
        assert!(matches!(
            issue_ifa(&w, 2000, vec![]),
            Err(Error::InsufficientAllocationSlots)
        ));
        let vout2 = seed_txo(&w, &txid, 2);
        let asset_2 = issue_ifa(&w, 2000, vec![]).unwrap().asset_id;
        assert_eq!(txos_of(&w, &asset_2), HashSet::from([vout2]));
        let input_txos: Vec<i32> = inputs.iter().map(|(t, _)| *t).collect();
        confirm(&w, batch, &input_txos);
        let asset_3 = issue_ifa(&w, 3000, vec![]).unwrap().asset_id;
        assert_eq!(txos_of(&w, &asset_3), HashSet::from([vout2]));

        // CFA and UDA, with a NIA input pending
        let tw = make_test_wallet();
        let mut wd = tw.get_wallet_data();
        wd.supported_schemas = vec![AssetSchema::Nia, AssetSchema::Cfa, AssetSchema::Uda];
        let w = Wallet::build(wd, tw.get_keys()).unwrap();
        let issue_cfa = |w: &Wallet| w.issue_asset_cfa(s!("Cfa"), None, 0, vec![1000], None);
        let issue_uda = |w: &Wallet| w.issue_asset_uda(s!("UDA"), s!("Uda"), None, 0, None, vec![]);
        let vout0 = seed_txo(&w, &txid, 0);
        issue_nia(&w, 1000).unwrap();
        let batch = pending_send_on(&w, &[(vout0, Assignment::Fungible(1000))]);
        assert!(matches!(
            issue_cfa(&w),
            Err(Error::InsufficientAllocationSlots)
        ));
        assert!(matches!(
            issue_uda(&w),
            Err(Error::InsufficientAllocationSlots)
        ));
        let vout1 = seed_txo(&w, &txid, 1);
        let cfa = issue_cfa(&w).unwrap().asset_id;
        assert_eq!(txos_of(&w, &cfa), HashSet::from([vout1]));
        confirm(&w, batch, &[vout0]);
        let uda = issue_uda(&w).unwrap().asset_id;
        assert_eq!(txos_of(&w, &uda), HashSet::from([vout1]));
    }

    // An outgoing batch of two proxy recipients: `transfer` and `second`.
    fn seed_two_recipients(
        wallet: &Wallet,
        txid: &str,
        status: TransferStatus,
        expiration: Option<i64>,
        sender_proxy: &str,
    ) -> i32 {
        let idx = seed_outgoing(wallet, txid, status, expiration, None, sender_proxy, None);
        let first = batch_transfer_row(wallet, idx);
        let second = wallet
            .database
            .set_transfer(DbTransferActMod {
                asset_transfer_idx: ActiveValue::Set(first.asset_transfer_idx),
                incoming: ActiveValue::Set(false),
                recipient_id: ActiveValue::Set(Some(s!("second"))),
                proxy_transfer_id: ActiveValue::Set(Some(s!("second"))),
                consignment_hash: ActiveValue::Set(Some("00".repeat(32))),
                recipient_pubkey: ActiveValue::Set(Some(recipient_pubkey())),
                ..Default::default()
            })
            .unwrap();
        wallet
            .save_sender_transport_endpoint(second, sender_proxy)
            .unwrap();
        idx
    }

    // a batch that waits for some ACKs can be failed, unless its TX was released
    #[test]
    fn fail_transfers_fails_partially_acked_batch() {
        let expiration = Some(now().unix_timestamp() + 1000);
        for (txid, ack_body, clean_body, expected_res, expected) in [
            (
                "11".repeat(32),
                ACK_GET_EMPTY.to_string(),
                TRUE_BODY,
                Ok(true),
                vec![None, None],
            ),
            (
                "22".repeat(32),
                ack_get_body(RECIPIENT_SEED, true),
                TRUE_BODY,
                Ok(true),
                vec![Some(true), None],
            ),
            (
                "33".repeat(32),
                ACK_GET_EMPTY.to_string(),
                RELEASED,
                Err(Error::CannotFailBatchTransfer),
                vec![None, None],
            ),
        ] {
            let (mut wallet, online) = setup_at(&fake_esplora(esplora_route(None)));
            let mut server = mockito::Server::new();
            let _ack = rpc_mock(&mut server, "ack.get", &ack_body);
            let clean = rpc_mock(&mut server, "ack.clean", clean_body);
            let idx = seed_two_recipients(
                &wallet,
                &txid,
                TransferStatus::WaitingCounterparty,
                expiration,
                &server.url(),
            );

            let res = block_on(wallet.fail_transfers(online, Some(idx), false, true));

            let expected_status = if expected_res.is_ok() {
                TransferStatus::Failed
            } else {
                TransferStatus::WaitingCounterparty
            };
            assert_eq!(res, expected_res);
            assert_eq!(status(&wallet, idx), expected_status);
            clean.assert();
            let acks: Vec<Option<bool>> = wallet
                .database
                .iter_transfers()
                .unwrap()
                .into_iter()
                .map(|t| t.ack)
                .collect();
            assert_eq!(acks, expected);
        }
    }

    // a batch whose TX waits for confirmations cannot be failed
    #[test]
    fn fail_transfers_refuses_confirming_batch() {
        let (mut wallet, online) = setup_at(&fake_esplora(esplora_route(None)));
        let server = mockito::Server::new();
        let idx = seed_two_recipients(
            &wallet,
            &"11".repeat(32),
            TransferStatus::WaitingConfirmations,
            Some(now().unix_timestamp() + 1000),
            &server.url(),
        );

        let res = block_on(wallet.fail_transfers(online, Some(idx), false, true));

        assert_eq!(res, Err(Error::CannotFailBatchTransfer));
        assert_eq!(status(&wallet, idx), TransferStatus::WaitingConfirmations);
    }

    // deleting a failed batch deletes all its transfers
    #[test]
    fn delete_transfers_deletes_whole_batch() {
        let (wallet, _) = setup();
        seed_batch(
            &wallet,
            &"11".repeat(32),
            TransferStatus::Settled,
            true,
            None,
        );
        let kept = wallet.database.get_db_data(false).unwrap();
        let idx = seed_two_recipients(
            &wallet,
            &"22".repeat(32),
            TransferStatus::Failed,
            None,
            "http://127.0.0.1:1",
        );
        assert_eq!(wallet.database.iter_batch_transfers().unwrap().len(), 2);

        assert_eq!(wallet.delete_transfers(Some(idx), false), Ok(true));

        let after = wallet.database.get_db_data(false).unwrap();
        assert_eq!(after.batch_transfers, kept.batch_transfers);
        assert_eq!(after.asset_transfers, kept.asset_transfers);
        assert_eq!(after.transfers, kept.transfers);
    }

    #[test]
    fn fail_transfers_expired_receive_with_failing_ack() {
        for all in [false, true] {
            let (mut wallet, online) = setup();
            let mut server = mockito::Server::new();
            let _ack = rpc_mock(&mut server, "ack.post", "not valid json");
            let now = now().unix_timestamp();
            let idx = seed_receive_with_consignment(&mut wallet, &server.url(), now + 3600);
            let target = (!all).then_some(idx);

            // before the expiration the error can be transient
            let res = block_on(wallet.fail_transfers(online.clone(), target, false, true));
            if all {
                assert_eq!(res, Ok(false));
            } else {
                assert!(matches!(res, Err(Error::Proxy { .. })));
            }
            assert_eq!(status(&wallet, idx), TransferStatus::WaitingCounterparty);
            assert_receive_rolled_back(&wallet, idx);

            set_expiration(&wallet, idx, now - 1);
            let res = block_on(wallet.fail_transfers(online, target, false, true));
            assert_eq!(res, Ok(true));
            assert_eq!(status(&wallet, idx), TransferStatus::Failed);
            assert_eq!(ttes_used(&wallet, idx), vec![false]);

            // a failed receive does not expose the bytes it did not validate
            let mut transfer: DbTransferActMod = batch_transfer_row(&wallet, idx).into();
            transfer.recipient_type =
                ActiveValue::Set(Some(RecipientTypeFull::Witness { vout: None }));
            wallet.database.update_transfer(&mut transfer).unwrap();
            assert!(wallet.received_consignments.contains_key("recipient"));
            let transfer_idx = batch_transfer_row(&wallet, idx).idx;
            assert_eq!(wallet.get_consignment(transfer_idx), Ok(None));
        }
    }

    // the ACKs stored by the refresh tell that the TX was released
    #[test]
    fn fail_transfers_keeps_acks_of_a_failed_broadcast() {
        let (psbt, txid) = dummy_psbt();
        for (rejection, expected) in [
            ("", None),
            (
                "min relay fee not met",
                Some(Error::MinFeeNotMet { txid: txid.clone() }),
            ),
            (
                "Fee exceeds maximum configured by user (maxfeerate)",
                Some(Error::MaxFeeExceeded { txid: txid.clone() }),
            ),
        ] {
            let route = esplora_route(None);
            let url = fake_esplora(move |path| {
                if path.ends_with("/tx") {
                    return ("400 Bad Request", rejection.as_bytes().to_vec());
                }
                route(path)
            });
            let (mut wallet, online) = setup_at(&url);
            let mut server = mockito::Server::new();
            let _ack = rpc_mock(&mut server, "ack.get", &ack_get_body(RECIPIENT_SEED, true));
            let expired = now().unix_timestamp() - i64::from(PROXY_CLOCK_SKEW_MARGIN_SECS) - 1;
            let idx = seed_outgoing(
                &wallet,
                &txid,
                TransferStatus::WaitingCounterparty,
                Some(expired),
                None,
                &server.url(),
                None,
            );
            wallet.transfer_artifacts.insert(
                txid.clone(),
                TransferArtifacts {
                    signed_tx: Some(raw_tx(&psbt)),
                    ..artifacts(BTreeMap::new())
                },
            );

            let res = block_on(wallet.fail_transfers(online.clone(), None, false, true));

            assert_eq!(res, Ok(false));
            assert_eq!(status(&wallet, idx), TransferStatus::WaitingCounterparty);
            assert_eq!(batch_transfer_row(&wallet, idx).ack, Some(true));
            let Some(expected) = expected else {
                continue;
            };
            let res = block_on(wallet.fail_transfers(online.clone(), Some(idx), false, true));
            assert_eq!(res, Err(Error::CannotFailBatchTransfer));

            // the refresh reports the fee error and keeps the status
            let res = block_on(wallet.refresh(online, None, vec![], true)).unwrap();
            assert_eq!(
                res[&idx],
                RefreshedTransfer {
                    updated_status: None,
                    failure: Some(expected),
                }
            );
        }
    }

    // a send that lost its signed TX keeps waiting: the call returns the read error
    #[test]
    fn fail_transfers_keeps_a_send_missing_its_signed_tx() {
        let (_, txid) = dummy_psbt();
        let (mut wallet, online) = setup_at(&fake_esplora(esplora_route(None)));
        let mut server = mockito::Server::new();
        let _ack = rpc_mock(&mut server, "ack.get", &ack_get_body(RECIPIENT_SEED, true));
        let expiration = Some(now().unix_timestamp() + 1000);
        let status_before = TransferStatus::WaitingCounterparty;
        let idx = seed_outgoing(
            &wallet,
            &txid,
            status_before,
            expiration,
            None,
            &server.url(),
            None,
        );
        let before = last_operation(&wallet);

        let res = block_on(wallet.fail_transfers(online.clone(), Some(idx), false, true));

        assert_eq!(res, Err(Error::MissingTransferArtifacts { txid }));
        assert_eq!(status(&wallet, idx), status_before);
        let row = batch_transfer_row(&wallet, idx);
        assert_eq!((row.ack, row.ack_signature), (None, None));
        assert_eq!(last_operation(&wallet), before);

        let res = block_on(wallet.refresh(online, None, vec![], true)).unwrap();

        assert_eq!(res[&idx].updated_status, None);
        assert!(matches!(
            res[&idx].failure,
            Some(Error::MissingTransferArtifacts { .. })
        ));
        assert_eq!(status(&wallet, idx), status_before);
        let row = batch_transfer_row(&wallet, idx);
        assert_eq!((row.ack, row.ack_signature), (None, None));
    }

    // an expired send with every ACK and no TX on chain cannot be failed: the ACKs stay
    #[test]
    fn fail_transfers_denies_an_expired_send_missing_its_signed_tx() {
        let (_, txid) = dummy_psbt();
        let (mut wallet, online) = setup_at(&fake_esplora(esplora_route(None)));
        let mut server = mockito::Server::new();
        let _ack = rpc_mock(&mut server, "ack.get", &ack_get_body(RECIPIENT_SEED, true));
        let expiration = Some(now().unix_timestamp() - PROXY_CLOCK_SKEW_MARGIN_SECS as i64 - 1);
        let idx = seed_outgoing(
            &wallet,
            &txid,
            TransferStatus::WaitingCounterparty,
            expiration,
            None,
            &server.url(),
            None,
        );
        set_invoice_expiration(&wallet, idx, now().unix_timestamp() + 1000);

        let res = block_on(wallet.fail_transfers(online, Some(idx), false, true));

        assert_eq!(res, Err(Error::CannotFailBatchTransfer));
        assert_eq!(status(&wallet, idx), TransferStatus::WaitingCounterparty);
        let row = batch_transfer_row(&wallet, idx);
        assert_eq!(row.ack, Some(true));
        assert!(row.ack_signature.is_some());
    }

    // a recipient broadcast the TX: the broadcast reads the missing TX and the call rolls back
    #[test]
    fn fail_transfers_rolls_back_a_send_broadcast_without_its_signed_tx() {
        let (psbt, txid) = dummy_psbt();
        let (mut wallet, online) = setup_at(&fake_esplora(esplora_route(Some(raw_tx(&psbt)))));
        let mut server = mockito::Server::new();
        let _ack = rpc_mock(&mut server, "ack.get", &ack_get_body(RECIPIENT_SEED, true));
        let expiration = Some(now().unix_timestamp() - PROXY_CLOCK_SKEW_MARGIN_SECS as i64 - 1);
        let idx = seed_outgoing(
            &wallet,
            &txid,
            TransferStatus::WaitingCounterparty,
            expiration,
            None,
            &server.url(),
            None,
        );
        set_invoice_expiration(&wallet, idx, now().unix_timestamp() + 1000);
        let before = last_operation(&wallet);

        let res = block_on(wallet.fail_transfers(online, Some(idx), false, true));

        assert_eq!(res, Err(Error::MissingTransferArtifacts { txid }));
        assert_eq!(status(&wallet, idx), TransferStatus::WaitingCounterparty);
        let row = batch_transfer_row(&wallet, idx);
        assert_eq!((row.ack, row.ack_signature), (None, None));
        assert_eq!(last_operation(&wallet), before);
    }

    // the spent check of a released send reads its signed TX: a missing or bad one is an error
    #[test]
    fn refresh_errs_when_spent_check_has_no_signed_tx() {
        let (_, txid) = dummy_psbt();
        let (mut wallet, online) = setup_at(&fake_esplora(esplora_route(None)));
        let mut server = mockito::Server::new();
        let _ack = rpc_mock(&mut server, "ack.get", &ack_get_body(RECIPIENT_SEED, true));
        let now = now().unix_timestamp();
        let idx = seed_outgoing(
            &wallet,
            &txid,
            TransferStatus::WaitingCounterparty,
            Some(now + 1000),
            None,
            &server.url(),
            None,
        );
        set_invoice_expiration(&wallet, idx, now - 1000);

        let res = block_on(wallet.refresh(online.clone(), None, vec![], true)).unwrap();

        assert_eq!(res[&idx].updated_status, None);
        assert_eq!(
            res[&idx].failure,
            Some(Error::MissingTransferArtifacts { txid: txid.clone() })
        );
        assert_eq!(status(&wallet, idx), TransferStatus::WaitingCounterparty);

        wallet.transfer_artifacts.insert(
            txid,
            TransferArtifacts {
                signed_tx: Some(vec![0]),
                ..artifacts(BTreeMap::new())
            },
        );

        let res = block_on(wallet.refresh(online, None, vec![], true)).unwrap();

        assert_eq!(res[&idx].updated_status, None);
        assert!(matches!(
            &res[&idx].failure,
            Some(Error::Internal { details }) if details.starts_with("invalid signed TX")
        ));
        assert_eq!(status(&wallet, idx), TransferStatus::WaitingCounterparty);
    }

    #[test]
    fn broadcast_received_tx_rejects_bad_base64() {
        let (mut wallet, _) = setup();
        let script = wallet
            .bdk_wallet
            .reveal_next_address(KeychainKind::External)
            .script_pubkey();
        let idx = seed_witness_receive(
            &wallet,
            &"44".repeat(32),
            TransferStatus::WaitingCounterparty,
            Some(0),
            &script,
        );
        let transfer = batch_transfer_row(&wallet, idx);
        let pk_hex = hex::encode(recipient_pubkey());

        BROADCAST_TXIDS.with_borrow_mut(Vec::clear);

        let res = block_on(wallet.broadcast_received_tx(
            &transfer,
            &dummy_psbt().1,
            "!",
            &"00".repeat(32),
            &pk_hex,
            &[1; 32],
            false,
        ));

        assert_eq!(res, Ok(false));
        assert!(wallet.received_signed_txs.is_empty());
        assert!(BROADCAST_TXIDS.with_borrow(Vec::is_empty));

        // an invalid local key fails before the payload is read
        for (seed, pk, msg) in [
            (&[][..], pk_hex.as_str(), "invalid own secret key"),
            (&[1; 32][..], "invalid", "invalid counterparty pubkey"),
        ] {
            let res = block_on(wallet.broadcast_received_tx(
                &transfer,
                &dummy_psbt().1,
                "!",
                &"00".repeat(32),
                pk,
                seed,
                false,
            ));
            assert!(
                matches!(&res, Err(Error::Internal { details }) if details == msg),
                "{res:?}"
            );
        }
    }

    // A refused witness consignment releases the TXO that paid it.
    // A shared script is not released.
    #[test]
    fn refusing_a_consignment_clears_pending_witness_txo() {
        // (reusable invoice, shared address)
        for (reusable, shared) in [(false, false), (true, true), (false, true)] {
            let (mut wallet, online) = setup();
            let mut server = mockito::Server::new();
            let _ack = rpc_mock(
                &mut server,
                "ack.post",
                r#"{"jsonrpc":"2.0","id":null,"result":{"result":true}}"#,
            );
            let idx = seed_receive_with_consignment(
                &mut wallet,
                &server.url(),
                now().unix_timestamp() + 3600,
            );
            let script = new_script(&mut wallet);
            let rid = recipient_id_from_script_buf(script.clone(), BitcoinNetwork::Regtest);
            let mut transfer: DbTransferActMod = batch_transfer_row(&wallet, idx).into();
            transfer.recipient_type =
                ActiveValue::Set(Some(RecipientTypeFull::Witness { vout: None }));
            transfer.recipient_id = ActiveValue::Set(Some(rid.clone()));
            wallet.database.update_transfer(&mut transfer).unwrap();
            let key = if shared {
                wallet.normalize_recipient_id(&rid)
            } else {
                rid.clone()
            };
            if reusable {
                link_invoice(&wallet, idx, 2, now().unix_timestamp() + 3600);
            }
            if shared {
                set_receive_dir(&wallet, idx, &key);
            }
            let consignment = wallet.received_consignments.remove("recipient").unwrap();
            wallet
                .received_consignments
                .insert(key.clone(), consignment);
            let meta = wallet
                .received_consignment_meta
                .remove("recipient")
                .unwrap();
            wallet.received_consignment_meta.insert(key.clone(), meta);
            wallet
                .received_signed_txs
                .insert(key.clone(), raw_tx(&dummy_psbt().0));
            wallet
                .pending_mint_locks
                .insert(key.clone(), pending_mint_locks());
            let txid = apply_tx_paying(&mut wallet, &[script]);
            let paid_txo = seed_pending_witness_txo(&wallet, &txid, 0);
            let unrelated_txo = seed_pending_witness_txo(&wallet, &"22".repeat(32), 0);
            let kept = |w: &Wallet| {
                [
                    w.received_consignments.contains_key(&key),
                    w.received_consignment_meta.contains_key(&key),
                    w.received_signed_txs.contains_key(&key),
                    w.pending_mint_locks.contains_key(&key),
                ]
            };

            // A failed refresh restores the data it cleared.
            block_on(assert_no_partial_change(
                &mut wallet,
                "refresh",
                0,
                async |w| w.refresh(online.clone(), None, vec![], true).await,
            ));
            assert_eq!(kept(&wallet), [true; 4]);
            let res = block_on(wallet.refresh(online, None, vec![], true)).unwrap();

            assert_eq!(res[&idx].updated_status, Some(TransferStatus::Failed));
            assert_eq!(kept(&wallet), [false; 4]);
            assert_eq!(pending_witness(&wallet, paid_txo), shared);
            assert!(pending_witness(&wallet, unrelated_txo));
        }
    }

    #[test]
    fn fail_clears_pending_witness_txo() {
        let (mut wallet, _) = setup();
        let status_before = TransferStatus::WaitingCounterparty;

        // the TXO an accepted consignment registered
        let txid = "11".repeat(32);
        let script = new_script(&mut wallet);
        let by_outpoint = seed_witness_receive(&wallet, &txid, status_before, Some(0), &script);
        let outpoint_txo = seed_pending_witness_txo(&wallet, &txid, 0);

        // the TXO a sync flagged before any consignment
        let script = new_script(&mut wallet);
        let by_script = seed_witness_receive(&wallet, "", status_before, None, &script);
        let txid = apply_tx_paying(&mut wallet, &[script]);
        let script_txo = seed_pending_witness_txo(&wallet, &txid, 0);

        // A shared script stays flagged.
        let script = new_script(&mut wallet);
        let reusable = seed_witness_receive(&wallet, "", status_before, None, &script);
        link_invoice(&wallet, reusable, 2, now().unix_timestamp() + 3600);
        set_receive_dir(&wallet, reusable, "dir");
        let txid = apply_tx_paying(&mut wallet, &[script]);
        let shared_txo = seed_pending_witness_txo(&wallet, &txid, 0);

        // A reused address stays flagged while another receive on it is pending.
        let script = new_script(&mut wallet);
        let reused = seed_witness_receive(&wallet, "", status_before, None, &script);
        let pending = seed_witness_receive(&wallet, "", status_before, None, &script);
        set_receive_dir(&wallet, reused, "dir_a");
        set_receive_dir(&wallet, pending, "dir_b");
        let txid = apply_tx_paying(&mut wallet, &[script]);
        let reused_txo = seed_pending_witness_txo(&wallet, &txid, 0);

        let unrelated_txo = seed_pending_witness_txo(&wallet, &"22".repeat(32), 0);

        for idx in [by_outpoint, by_script, reusable, reused] {
            let batch_transfer = wallet
                .database
                .iter_batch_transfers()
                .unwrap()
                .into_iter()
                .find(|bt| bt.idx == idx)
                .unwrap();
            wallet._fail_batch_transfer(&batch_transfer).unwrap();
        }

        assert!(!pending_witness(&wallet, outpoint_txo));
        assert!(!pending_witness(&wallet, script_txo));
        assert!(pending_witness(&wallet, shared_txo));
        assert!(pending_witness(&wallet, reused_txo));
        assert!(pending_witness(&wallet, unrelated_txo));
    }

    fn watched(pending: bool) -> WatchedWitnessScript {
        WatchedWitnessScript {
            pending,
            shared: false,
        }
    }

    fn set_pending_witness_scripts(wallet: &Wallet, scripts: &[&ScriptBuf]) {
        for script in scripts {
            wallet
                .database
                .set_pending_witness_script(DbPendingWitnessScriptActMod {
                    script: ActiveValue::Set(script.to_hex_string()),
                    ..Default::default()
                })
                .unwrap();
        }
    }

    fn fail_receive(wallet: &mut Wallet, batch_idx: i32) {
        let batch_transfer = wallet
            .database
            .iter_batch_transfers()
            .unwrap()
            .into_iter()
            .find(|b| b.idx == batch_idx)
            .unwrap();
        wallet._fail_batch_transfer(&batch_transfer).unwrap();
    }

    fn db_pending_witness_scripts(wallet: &Wallet) -> HashSet<String> {
        wallet
            .database
            .iter_pending_witness_scripts()
            .unwrap()
            .into_iter()
            .map(|s| s.script)
            .collect()
    }

    // Make the wallet know an unconfirmed TX that spends `prev` and pays 1000 sat to each script.
    fn pay_from(
        wallet: &mut Wallet,
        prev: OutPoint,
        scripts: &[ScriptBuf],
        last_seen: u64,
    ) -> Txid {
        let tx = BdkTransaction {
            version: BdkTxVersion::TWO,
            lock_time: BdkLockTime::ZERO,
            input: vec![TxIn {
                previous_output: prev,
                ..Default::default()
            }],
            output: scripts
                .iter()
                .map(|script| TxOut {
                    value: BdkAmount::from_sat(1000),
                    script_pubkey: script.clone(),
                })
                .collect(),
        };
        let txid = tx.compute_txid();
        let tx = sign_tx(wallet, tx);
        wallet.bdk_wallet.apply_unconfirmed_txs([(tx, last_seen)]);
        txid
    }

    // An unconfirmed TX from outside the wallet. A distinct `prev` per TX avoids conflicts.
    fn incoming(wallet: &mut Wallet, prev: u8, scripts: &[ScriptBuf], last_seen: u64) -> Txid {
        let prev = OutPoint::new(Txid::from_byte_array([prev; 32]), 0);
        pay_from(wallet, prev, scripts, last_seen)
    }

    fn vanilla_script(wallet: &mut Wallet) -> ScriptBuf {
        wallet
            .bdk_wallet
            .reveal_next_address(KeychainKind::Internal)
            .address
            .script_pubkey()
    }

    // Confirm a TX of the wallet at the chain tip.
    fn confirm_tx(wallet: &mut Wallet, txid: Txid) {
        use bdk_wallet::chain::{ConfirmationBlockTime, TxUpdate};
        let anchor = ConfirmationBlockTime {
            block_id: wallet.bdk_wallet.local_chain().tip().block_id(),
            confirmation_time: 1,
        };
        let mut tx_update = TxUpdate::default();
        tx_update.anchors.insert((anchor, txid));
        wallet
            .bdk_wallet
            .apply_update(bdk_wallet::Update {
                tx_update,
                ..Default::default()
            })
            .unwrap();
    }

    // A confirmed vanilla output of the wallet.
    pub(super) fn confirmed_vanilla(wallet: &mut Wallet) -> OutPoint {
        let script = vanilla_script(wallet);
        let txid = incoming(wallet, 8, &[script], 1);
        confirm_tx(wallet, txid);
        OutPoint::new(txid, 0)
    }

    fn db_txo(wallet: &Wallet, txid: Txid, vout: u32) -> Option<DbTxo> {
        let outpoint = Outpoint {
            txid: txid.to_string(),
            vout,
        };
        wallet.database.get_txo(&outpoint).unwrap()
    }

    #[test]
    fn non_canonical_txs_spks_watched_for_14_days() {
        let (mut wallet, _) = setup_at(INDEXER_URL);
        let [c1, c2, c3, c4, c5, c6, c7] = [(); 7].map(|_| new_script(&mut wallet));
        let v = vanilla_script(&mut wallet);
        let now = now().unix_timestamp() as u64;
        let old = now - DROPPED_TX_WATCH_SECS - 10;
        let t1 = incoming(&mut wallet, 4, &[c1.clone()], 1);
        let t2 = incoming(&mut wallet, 5, &[c2], old);
        let t3 = incoming(&mut wallet, 6, &[v.clone()], 1);
        incoming(&mut wallet, 7, &[c3], 1);
        // a TX that conflicts with a confirmed TX, and its child
        confirmed_vanilla(&mut wallet);
        let conflict = incoming(&mut wallet, 8, &[c4], now);
        pay_from(&mut wallet, OutPoint::new(conflict, 0), &[c5], now);
        // a TX replaced by a TX seen later, with no eviction
        incoming(&mut wallet, 9, &[c6.clone()], now - 10);
        incoming(&mut wallet, 9, &[c7], now);
        wallet
            .bdk_wallet
            .apply_evicted_txs([(t1, now), (t2, old + 5), (t3, now)]);
        assert_eq!(
            wallet.non_canonical_txs_spks(KeychainKind::External),
            HashSet::from([c1, c6])
        );
        assert_eq!(
            wallet.non_canonical_txs_spks(KeychainKind::Internal),
            HashSet::from([v])
        );
    }

    #[test]
    fn replaced_tx_txos_dropped_or_marked() {
        let (mut wallet, _) = setup_at(INDEXER_URL);
        let [s0, s1, s2, s3, s4, s5] = [(); 6].map(|_| new_script(&mut wallet));
        let t = incoming(&mut wallet, 4, &[s0, s1, s2.clone(), s3, s4.clone()], 1);
        let k = incoming(&mut wallet, 7, &[s5], 1);
        wallet
            .update_db_colored_txos_from_bdk(false, &HashMap::new())
            .unwrap();
        let idx = |vout| db_txo(&wallet, t, vout).unwrap().idx;
        let (receive, issue, uncolored, spent, shared) = (idx(0), idx(1), idx(2), idx(3), idx(4));
        for (txo_idx, r#type) in [
            (receive, ColoringType::Receive),
            (issue, ColoringType::Receive),
            (issue, ColoringType::Issue),
        ] {
            wallet
                .database
                .set_coloring(DbColoringActMod {
                    txo_idx: ActiveValue::Set(txo_idx),
                    asset_transfer_idx: ActiveValue::Set(1),
                    r#type: ActiveValue::Set(r#type),
                    assignment: ActiveValue::Set(Assignment::Fungible(1)),
                    ..Default::default()
                })
                .unwrap();
        }
        for (txo_idx, pending_witness, spent) in [
            (uncolored, true, false),
            (spent, false, true),
            (shared, true, false),
        ] {
            wallet
                .database
                .update_txo(DbTxoActMod {
                    idx: ActiveValue::Set(txo_idx),
                    pending_witness: ActiveValue::Set(pending_witness),
                    spent: ActiveValue::Set(spent),
                    ..Default::default()
                })
                .unwrap();
        }
        wallet.bdk_wallet.apply_evicted_txs([(t, 2)]);

        let shared_script = s4.to_hex_string();
        let shared_entry = WatchedWitnessScript {
            pending: true,
            shared: true,
        };
        let mut scripts = HashMap::from([(shared_script.clone(), shared_entry)]);
        wallet.drop_db_txos_of_replaced_txs(&mut scripts).unwrap();

        assert!(!db_txo(&wallet, t, 0).unwrap().exists);
        assert!(db_txo(&wallet, t, 1).unwrap().exists);
        assert!(db_txo(&wallet, t, 2).is_none());
        assert!(db_txo(&wallet, t, 3).is_some());
        assert!(db_txo(&wallet, t, 4).is_none());
        let script = s2.to_hex_string();
        assert!(db_pending_witness_scripts(&wallet).contains(&script));
        assert_eq!(
            scripts,
            HashMap::from([(script, watched(true)), (shared_script, shared_entry)])
        );
        assert!(db_txo(&wallet, k, 0).unwrap().exists);
        assert!(wallet.bdk_dropped_tx(&t.to_string()));
        assert!(!wallet.bdk_dropped_tx(&k.to_string()));
        assert!(!wallet.bdk_dropped_tx(&Txid::from_byte_array([9; 32]).to_string()));
    }

    // A colored sync keeps an unconfirmed spend of a wallet output that has a foreign input only
    // when the spend is signed and esplora reports the foreign prevout.
    #[test]
    fn colored_sync_keeps_only_verified_spends() {
        for (signed, foreign_prevout, kept) in [
            (true, true, true),
            (true, false, false),
            (false, true, false),
        ] {
            let (mut wallet, _) = setup_at(INDEXER_URL);
            let funded = new_script(&mut wallet);
            let paid = new_script(&mut wallet);
            let funding = incoming(&mut wallet, 8, &[funded.clone()], 1);
            confirm_tx(&mut wallet, funding);
            let foreign = OutPoint::new(Txid::from_byte_array([5; 32]), 0);
            let foreign_txout = TxOut {
                value: BdkAmount::from_sat(5000),
                script_pubkey: ScriptBuf::new(),
            };
            let spend = BdkTransaction {
                version: BdkTxVersion::TWO,
                lock_time: BdkLockTime::ZERO,
                input: [OutPoint::new(funding, 0), foreign]
                    .map(|previous_output| TxIn {
                        previous_output,
                        ..Default::default()
                    })
                    .to_vec(),
                output: vec![TxOut {
                    value: BdkAmount::from_sat(5500),
                    script_pubkey: paid.clone(),
                }],
            };
            let spend_txid = spend.compute_txid();
            let mut psbt = Psbt::from_unsigned_tx(spend).unwrap();
            psbt.inputs[1].witness_utxo = Some(foreign_txout.clone());
            if signed {
                sign_own_inputs(&wallet, &mut psbt);
            }
            let spend = psbt.extract_tx_unchecked_fee_rate();
            let funding_txout = wallet
                .bdk_wallet
                .tx_graph()
                .get_txout(OutPoint::new(funding, 0))
                .cloned();
            let prevouts = [funding_txout, foreign_prevout.then_some(foreign_txout)];
            let vin: Vec<_> = spend
                .input
                .iter()
                .zip(prevouts)
                .map(|(txin, prevout)| {
                    serde_json::json!({
                        "txid": txin.previous_output.txid,
                        "vout": txin.previous_output.vout,
                        "prevout": prevout.map(|p| serde_json::json!({
                            "value": p.value.to_sat(),
                            "scriptpubkey": p.script_pubkey,
                        })),
                        "scriptsig": txin.script_sig,
                        "witness": txin.witness,
                        "sequence": txin.sequence.0,
                        "is_coinbase": false,
                    })
                })
                .collect();
            let body = serde_json::to_vec(&[serde_json::json!({
                "txid": spend_txid,
                "version": spend.version.0,
                "locktime": spend.lock_time.to_consensus_u32(),
                "vin": vin,
                "vout": [{ "value": 5500, "scriptpubkey": paid }],
                "size": spend.total_size(),
                "weight": spend.weight().to_wu(),
                "status": { "confirmed": false },
                "fee": 1000,
            })])
            .unwrap();
            let hash = <sha256::Hash as Sha256Hash>::hash(paid.as_bytes());
            let paid_path = format!("/scripthash/{hash:x}/txs");
            let url = fake_esplora(move |path| {
                if path == paid_path {
                    ("200 OK", body.clone())
                } else {
                    super::abort_tests::scan_route(path)
                }
            });
            wallet.online_data = Some(OnlineData::for_test(&url));

            let options = SyncOptions {
                keychain: SyncKeychain::Colored,
                strategy: SyncStrategy::FullSync,
            };
            block_on(wallet.sync_wallet(options, false)).unwrap();

            let msg = format!("signed: {signed}, foreign prevout: {foreign_prevout}");
            assert_eq!(
                wallet.bdk_wallet.get_tx(spend_txid).is_some(),
                kept,
                "{msg}"
            );
            assert_eq!(db_txo(&wallet, spend_txid, 0).is_some(), kept, "{msg}");
        }
    }

    #[test]
    fn sync_evicts_unreported_incoming_txs() {
        for strategy in [SyncStrategy::FullSync, SyncStrategy::FastSync] {
            let (mut wallet, _) = setup_at(&fake_esplora(super::abort_tests::scan_route));
            let c = new_script(&mut wallet);
            let c2 = new_script(&mut wallet);
            let v = vanilla_script(&mut wallet);
            let f = confirmed_vanilla(&mut wallet);
            let tc = incoming(&mut wallet, 4, &[c.clone()], 1);
            let tv = incoming(&mut wallet, 6, &[v.clone()], 1);
            let o = pay_from(&mut wallet, f, &[c2], 1);
            wallet
                .update_db_colored_txos_from_bdk(false, &HashMap::new())
                .unwrap();
            assert!(db_txo(&wallet, tc, 0).is_some());
            assert!(db_txo(&wallet, o, 0).is_some());

            for keychain in [
                SyncKeychain::Colored,
                SyncKeychain::Vanilla { lookback: 20 },
            ] {
                block_on(wallet.sync_wallet(SyncOptions { keychain, strategy }, false)).unwrap();
            }

            let msg = format!("{strategy:?}");
            assert!(wallet.bdk_wallet.get_tx(tc).is_none(), "{msg}");
            assert!(wallet.bdk_wallet.get_tx(tv).is_none(), "{msg}");
            assert!(wallet.bdk_wallet.get_tx(o).is_some(), "{msg}");
            assert!(db_txo(&wallet, tc, 0).is_none(), "{msg}");
            assert!(db_txo(&wallet, o, 0).unwrap().exists, "{msg}");
            assert!(
                wallet
                    .non_canonical_txs_spks(KeychainKind::External)
                    .contains(&c),
                "{msg}"
            );
            assert!(
                wallet
                    .non_canonical_txs_spks(KeychainKind::Internal)
                    .contains(&v),
                "{msg}"
            );
        }
    }

    #[test]
    fn colored_fast_sync_requests_pending_witness_and_unconfirmed_input_scripts() {
        let paths = Arc::new(std::sync::Mutex::new(vec![]));
        let seen = paths.clone();
        let url = fake_esplora(move |path| {
            seen.lock().unwrap().push(path.to_string());
            match path {
                "/blocks" => ("200 OK", REGTEST_GENESIS_INFO.to_vec()),
                p if p.starts_with("/scripthash/") => ("200 OK", b"[]".to_vec()),
                _ => ("404 Not Found", vec![]),
            }
        });
        let (mut wallet, _) = setup_at(&url);
        let pending = new_script(&mut wallet);
        let funded = new_script(&mut wallet);
        let unrelated = new_script(&mut wallet);
        seed_witness_receive(
            &wallet,
            "",
            TransferStatus::WaitingCounterparty,
            None,
            &pending,
        );
        set_pending_witness_scripts(&wallet, &[&pending]);
        let _ = wallet
            .bdk_wallet
            .reveal_addresses_to(KeychainKind::Internal, 3)
            .count();
        let vanilla = wallet
            .bdk_wallet
            .peek_address(KeychainKind::Internal, 0)
            .script_pubkey();
        let tx = |prev: OutPoint, output: Vec<TxOut>| BdkTransaction {
            version: bdk_wallet::bitcoin::transaction::Version::TWO,
            lock_time: bdk_wallet::bitcoin::absolute::LockTime::ZERO,
            input: vec![bdk_wallet::bitcoin::TxIn {
                previous_output: prev,
                ..Default::default()
            }],
            output,
        };
        let funding_txid = apply_tx_paying(&mut wallet, &[funded.clone()]);
        // confirmed, so only the unconfirmed spender makes the sync request `funded`
        confirm_tx(&mut wallet, Txid::from_str(&funding_txid).unwrap());
        let vanilla_funding = tx(
            OutPoint::new(Txid::from_byte_array([3; 32]), 0),
            vec![TxOut {
                value: BdkAmount::from_sat(1000),
                script_pubkey: vanilla.clone(),
            }],
        );
        let vanilla_txid = vanilla_funding.compute_txid();
        // unconfirmed TXs: one spends a colored output, one a vanilla output
        wallet
            .bdk_wallet
            .apply_unconfirmed_txs([(vanilla_funding, 0)]);
        let spends = [
            tx(
                OutPoint::new(Txid::from_str(&funding_txid).unwrap(), 0),
                vec![],
            ),
            tx(OutPoint::new(vanilla_txid, 0), vec![]),
        ]
        .map(|spend| (sign_tx(&wallet, spend), 0));
        wallet.bdk_wallet.apply_unconfirmed_txs(spends);

        let _ = block_on(wallet.fast_sync(true));

        let requested = |script: &ScriptBuf| {
            let hash = <sha256::Hash as Sha256Hash>::hash(script.as_bytes());
            paths
                .lock()
                .unwrap()
                .iter()
                .any(|p| p.starts_with(&format!("/scripthash/{hash:x}/txs")))
        };
        assert!(requested(&pending));
        assert!(requested(&funded));
        assert!(!requested(&unrelated));
        assert!(!requested(&vanilla));
        let scripthash_requests = paths
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.starts_with("/scripthash/"))
            .count();
        assert_eq!(scripthash_requests, 2);
    }

    #[test]
    fn listing_syncs_only_when_asked() {
        let paths = Arc::new(std::sync::Mutex::new(vec![]));
        let seen = paths.clone();
        let url = fake_esplora(move |path| {
            seen.lock().unwrap().push(path.to_string());
            match path {
                "/blocks" => ("200 OK", REGTEST_GENESIS_INFO.to_vec()),
                p if p.starts_with("/scripthash/") => ("200 OK", b"[]".to_vec()),
                _ => ("404 Not Found", vec![]),
            }
        });
        let (mut wallet, online) = setup_at(&url);
        wallet.online_data.as_mut().unwrap().vanilla_sync_lookback = 3;
        let pending = new_script(&mut wallet);
        seed_witness_receive(
            &wallet,
            "",
            TransferStatus::WaitingCounterparty,
            None,
            &pending,
        );
        set_pending_witness_scripts(&wallet, &[&pending]);
        let _ = wallet
            .bdk_wallet
            .reveal_addresses_to(KeychainKind::Internal, 9)
            .count();
        // the pending colored script and the last 4 vanilla scripts
        let expected: HashSet<String> = (6..=9)
            .map(|i| {
                wallet
                    .bdk_wallet
                    .peek_address(KeychainKind::Internal, i)
                    .script_pubkey()
            })
            .chain([pending])
            .map(|script| {
                let hash = <sha256::Hash as Sha256Hash>::hash(script.as_bytes());
                format!("/scripthash/{hash:x}/txs")
            })
            .collect();
        let requested = || -> HashSet<String> {
            paths
                .lock()
                .unwrap()
                .iter()
                .filter(|p| p.starts_with("/scripthash/"))
                .cloned()
                .collect()
        };
        for op in 0..3 {
            let mut call = |online: Option<Online>, skip_sync: bool| {
                block_on(async {
                    match op {
                        0 => wallet.get_btc_balance(online, skip_sync).await.map(|_| ()),
                        1 => wallet
                            .list_transactions(online, skip_sync)
                            .await
                            .map(|_| ()),
                        _ => wallet
                            .list_unspents(online, false, skip_sync)
                            .await
                            .map(|_| ()),
                    }
                })
            };
            assert_eq!(call(Some(online.clone()), true), Ok(()));
            assert!(paths.lock().unwrap().is_empty());
            assert_eq!(call(Some(online.clone()), false), Ok(()));
            assert_eq!(requested(), expected);
            assert_eq!(call(None, false), Err(Error::OnlineNeeded));
            paths.lock().unwrap().clear();
        }
        // the vanilla listing checks the online object only when it syncs
        let other = Online { id: online.id + 1 };
        assert!(block_on(wallet.list_unspents_vanilla(other.clone(), 0, true)).is_ok());
        assert!(requested().is_empty());
        assert_eq!(
            block_on(wallet.list_unspents_vanilla(other, 0, false)).map(|_| ()),
            Err(Error::CannotChangeOnline)
        );
    }

    #[test]
    fn reconcile_keeps_failed_witness_receive_scripts_for_the_grace_time() {
        let (mut wallet, _) = setup();
        let status = TransferStatus::WaitingCounterparty;
        let recent = new_script(&mut wallet);
        let pending = new_script(&mut wallet);
        let recent_idx = seed_witness_receive(&wallet, "", status, None, &recent);
        seed_witness_receive(&wallet, "", status, None, &pending);
        fail_receive(&mut wallet, recent_idx);
        set_pending_witness_scripts(&wallet, &[&recent, &pending]);

        let kept = wallet._reconcile_pending_witness().unwrap();

        assert_eq!(
            kept,
            HashMap::from([
                (recent.to_hex_string(), watched(false)),
                (pending.to_hex_string(), watched(true)),
            ])
        );
        assert_eq!(
            db_pending_witness_scripts(&wallet),
            HashSet::from([recent.to_hex_string(), pending.to_hex_string()])
        );

        wallet
            .online_data
            .as_mut()
            .unwrap()
            .failed_witness_receive_grace_secs = 0;
        let kept = wallet._reconcile_pending_witness().unwrap();

        assert_eq!(
            kept,
            HashMap::from([(pending.to_hex_string(), watched(true))])
        );
        assert_eq!(
            db_pending_witness_scripts(&wallet),
            HashSet::from([pending.to_hex_string()])
        );
    }

    #[test]
    fn new_txo_paying_a_failed_receive_script_is_not_pending_witness() {
        let (mut wallet, _) = setup();
        let status = TransferStatus::WaitingCounterparty;
        let pending = new_script(&mut wallet);
        let recent = new_script(&mut wallet);
        seed_witness_receive(&wallet, "", status, None, &pending);
        let recent_idx = seed_witness_receive(&wallet, "", status, None, &recent);
        fail_receive(&mut wallet, recent_idx);
        set_pending_witness_scripts(&wallet, &[&pending, &recent]);

        let txid = apply_tx_paying(&mut wallet, &[pending, recent]);
        let kept = wallet._reconcile_pending_witness().unwrap();
        wallet
            .update_db_colored_txos_from_bdk(false, &kept)
            .unwrap();

        let txo = |vout: u32| {
            wallet
                .database
                .iter_txos()
                .unwrap()
                .into_iter()
                .find(|t| t.txid == txid && t.vout == vout)
                .unwrap()
        };
        assert!(txo(0).pending_witness);
        assert!(!txo(1).pending_witness);
        assert!(db_pending_witness_scripts(&wallet).is_empty());
    }

    #[test]
    fn reconcile_follows_the_witness_receive_status() {
        let (mut wallet, _) = setup();
        let mut scripts = vec![];
        let mut txos = vec![];
        let mut idxs = vec![];
        for (i, status) in [
            TransferStatus::WaitingConfirmations,
            TransferStatus::Failed,
            TransferStatus::Settled,
            TransferStatus::Failed,
        ]
        .into_iter()
        .enumerate()
        {
            let script = new_script(&mut wallet);
            // the last receive has a TXO that BDK knows, so its script can be found
            let txid = if i == 3 {
                apply_tx_paying(&mut wallet, std::slice::from_ref(&script))
            } else {
                format!("{}{}", i + 1, i + 1).repeat(32)
            };
            let idx = seed_witness_receive(&wallet, &txid, status, Some(0), &script);
            idxs.push(idx);
            let txo_idx = seed_pending_witness_txo(&wallet, &txid, 0);
            wallet
                .database
                .set_coloring(DbColoringActMod {
                    txo_idx: ActiveValue::Set(txo_idx),
                    asset_transfer_idx: ActiveValue::Set(
                        batch_transfer_row(&wallet, idx).asset_transfer_idx,
                    ),
                    r#type: ActiveValue::Set(ColoringType::Receive),
                    assignment: ActiveValue::Set(Assignment::Fungible(1)),
                    ..Default::default()
                })
                .unwrap();
            scripts.push(script.to_hex_string());
            txos.push(txo_idx);
        }
        // a receive paid before its consignment arrives has a TXO with no coloring
        let script = new_script(&mut wallet);
        seed_witness_receive(
            &wallet,
            "",
            TransferStatus::WaitingCounterparty,
            None,
            &script,
        );
        let txid = apply_tx_paying(&mut wallet, &[script]);
        let paid_txo = seed_pending_witness_txo(&wallet, &txid, 0);
        // a receive that failed within the grace time, paid with no coloring
        let failed_script = new_script(&mut wallet);
        idxs.push(seed_witness_receive(
            &wallet,
            "",
            TransferStatus::Failed,
            None,
            &failed_script,
        ));
        let txid = apply_tx_paying(&mut wallet, &[failed_script.clone()]);
        let failed_paid_txo = seed_pending_witness_txo(&wallet, &txid, 0);
        scripts.push(failed_script.to_hex_string());
        // a live reusable invoice keeps the script, but the failed receive decides for its TXO
        link_invoice(&wallet, idxs[3], 2, now().unix_timestamp() + 100);
        // the update sets the fail time to now for the last two failed receives
        for idx in &idxs[3..] {
            wallet
                .database
                .update_batch_transfer(&mut DbBatchTransferActMod {
                    idx: ActiveValue::Set(*idx),
                    ..Default::default()
                })
                .unwrap();
        }
        // the script of a deleted receive has no transfer
        let deleted = new_script(&mut wallet).to_hex_string();
        for script in scripts.iter().chain([&deleted]) {
            wallet
                .database
                .set_pending_witness_script(DbPendingWitnessScriptActMod {
                    script: ActiveValue::Set(script.clone()),
                    ..Default::default()
                })
                .unwrap();
        }

        let kept = wallet._reconcile_pending_witness().unwrap();

        assert_eq!(
            kept,
            HashMap::from([
                (scripts[0].clone(), watched(true)),
                (
                    scripts[3].clone(),
                    WatchedWitnessScript {
                        pending: true,
                        shared: true
                    }
                ),
                (scripts[4].clone(), watched(false)),
            ])
        );
        assert_eq!(
            db_pending_witness_scripts(&wallet),
            HashSet::from([scripts[0].clone(), scripts[3].clone(), scripts[4].clone()])
        );
        assert!(pending_witness(&wallet, txos[0]));
        assert!(pending_witness(&wallet, paid_txo));
        assert!(!pending_witness(&wallet, txos[1]));
        assert!(!pending_witness(&wallet, txos[2]));
        assert!(!pending_witness(&wallet, txos[3]));
        assert!(!pending_witness(&wallet, failed_paid_txo));
    }
    #[test]
    fn count_utxo_taken_slots_leaves_out_the_transfer() {
        let (wallet, _) = setup();
        let db = &wallet.database;
        let txo = |txid: &str| {
            db.set_txo(DbTxoActMod {
                txid: ActiveValue::Set(txid.to_string()),
                vout: ActiveValue::Set(0),
                btc_amount: ActiveValue::Set(s!("1000")),
                spent: ActiveValue::Set(false),
                exists: ActiveValue::Set(true),
                ..Default::default()
            })
            .unwrap()
        };
        let u_idx = txo("u");
        let u = Outpoint {
            txid: s!("u"),
            vout: 0,
        };
        let batch = |status| {
            db.set_batch_transfer(DbBatchTransferActMod {
                status: ActiveValue::Set(status),
                min_confirmations: ActiveValue::Set(1),
                ..Default::default()
            })
            .unwrap()
        };
        let asset_transfer = |bt, asset_id: Option<&str>| {
            db.set_asset_transfer(DbAssetTransferActMod {
                user_driven: ActiveValue::Set(true),
                batch_transfer_idx: ActiveValue::Set(bt),
                asset_id: ActiveValue::Set(asset_id.map(|a| a.to_string())),
                ..Default::default()
            })
            .unwrap()
        };
        let invoice = |at, requested| {
            db.set_transfer(DbTransferActMod {
                asset_transfer_idx: ActiveValue::Set(at),
                requested_assignment: ActiveValue::Set(Some(requested)),
                incoming: ActiveValue::Set(true),
                recipient_type: ActiveValue::Set(Some(RecipientTypeFull::Blind {
                    unblinded_utxo: u.clone(),
                })),
                ..Default::default()
            })
            .unwrap()
        };
        let coloring = |txo_idx, at, r#type, assignment| {
            db.set_coloring(DbColoringActMod {
                txo_idx: ActiveValue::Set(txo_idx),
                asset_transfer_idx: ActiveValue::Set(at),
                r#type: ActiveValue::Set(r#type),
                assignment: ActiveValue::Set(assignment),
                ..Default::default()
            })
            .unwrap()
        };
        // the transfer being processed, with its colorings saved
        let at1 = asset_transfer(batch(TransferStatus::WaitingCounterparty), Some("a"));
        let t1 = invoice(at1, Assignment::Any);
        coloring(
            u_idx,
            at1,
            ColoringType::Receive,
            Assignment::Fungible(u64::MAX),
        );
        let settled = batch(TransferStatus::Settled);
        let at2 = asset_transfer(settled, Some("a"));
        coloring(u_idx, at2, ColoringType::Receive, Assignment::Fungible(5));
        let at3 = asset_transfer(settled, Some("b"));
        coloring(u_idx, at3, ColoringType::Issue, Assignment::Fungible(7));
        // an unpaid invoice
        let at4 = asset_transfer(batch(TransferStatus::WaitingCounterparty), None);
        let t4 = invoice(at4, Assignment::Any);
        let at5 = asset_transfer(batch(TransferStatus::Failed), Some("a"));
        coloring(u_idx, at5, ColoringType::Receive, Assignment::Fungible(100));
        // a held mint right and unpaid invoices that request one
        let at6 = asset_transfer(settled, Some("a"));
        coloring(u_idx, at6, ColoringType::Receive, Assignment::MintRight);
        let waiting = TransferStatus::WaitingCounterparty;
        let t7 = invoice(
            asset_transfer(batch(waiting), Some("a")),
            Assignment::MintRight,
        );
        invoice(
            asset_transfer(batch(waiting), Some("b")),
            Assignment::MintRight,
        );
        invoice(asset_transfer(batch(waiting), Some("a")), Assignment::Any);
        invoice(
            asset_transfer(batch(TransferStatus::Failed), Some("a")),
            Assignment::MintRight,
        );

        assert_eq!(
            wallet.count_utxo_taken_slots(&u, "a", t1, at1).unwrap(),
            TakenSlots {
                asset: 2,
                asset_amount: 5,
                all: 3,
                invoices: 4,
                mint_rights: 2,
            }
        );
        assert_eq!(
            wallet.count_utxo_taken_slots(&u, "a", t4, at4).unwrap(),
            TakenSlots {
                asset: 3,
                asset_amount: u128::from(u64::MAX) + 5,
                all: 4,
                invoices: 3,
                mint_rights: 2,
            }
        );
        assert_eq!(
            db.get_mint_right_invoice_utxos("a").unwrap(),
            HashSet::from([u.clone()])
        );
        assert!(db.get_mint_right_invoice_utxos("c").unwrap().is_empty());
        assert_eq!(
            db.count_utxo_unpaid_mint_right_invoices(&u, "a", -1)
                .unwrap(),
            1
        );
        assert_eq!(
            db.count_utxo_unpaid_mint_right_invoices(&u, "a", t7)
                .unwrap(),
            0
        );
        assert_eq!(
            db.count_utxo_unpaid_mint_right_invoices(&u, "b", -1)
                .unwrap(),
            1
        );
    }

    #[test]
    fn side_transition_chunks_split_per_input() {
        assert_eq!(side_transition_chunks(1, 3, 1), Some(1));
        assert_eq!(side_transition_chunks(2, 3, 1), Some(2));
        assert_eq!(side_transition_chunks(3, 3, 1), Some(3));
        assert_eq!(side_transition_chunks(3, 2, 1), None);
        assert_eq!(side_transition_chunks(1, 0, 1), None);
        assert_eq!(side_transition_chunks(0, 2, 1), Some(1));
        assert_eq!(side_transition_chunks(3, 1, usize::MAX), Some(1));
    }

    #[test]
    fn refresh_filter_with_waiting_safe_height() {
        let (mut wallet, online) = setup();
        let idx = seed_batch(
            &wallet,
            "t",
            TransferStatus::WaitingSafeHeight,
            true,
            Some(i64::MAX),
        );
        let filter = vec![RefreshFilter {
            status: RefreshTransferStatus::WaitingCounterparty,
            incoming: true,
        }];
        let res = block_on(wallet.refresh(online, None, filter, true)).unwrap();
        assert_eq!(res[&idx].updated_status, None);
        assert!(res[&idx].failure.is_none());
        assert_eq!(status(&wallet, idx), TransferStatus::WaitingSafeHeight);
        let filter = RefreshFilter {
            status: RefreshTransferStatus::WaitingSafeHeight,
            incoming: true,
        };
        assert_eq!(
            serde_json::to_string(&filter).unwrap(),
            r#"{"status":"WaitingSafeHeight","incoming":true}"#
        );
    }

    // A received batch in WaitingSafeHeight with two history TXs. Esplora reports tip 100 and
    // the given heights of the two TXs.
    fn park_on_safe_height(heights: [Option<u32>; 2]) -> (Wallet, Online, DbBatchTransfer) {
        let txids = ["55".repeat(32), "66".repeat(32)];
        let routes = txids.clone();
        let raw = raw_tx(&dummy_psbt().0);
        let url = fake_esplora(move |path| {
            if path == "/blocks/tip/height" {
                return ("200 OK", b"100".to_vec());
            }
            if routes.iter().any(|t| path == format!("/tx/{t}/raw")) {
                return ("200 OK", raw.clone());
            }
            let Some(i) = routes
                .iter()
                .position(|t| path == format!("/tx/{t}/status"))
            else {
                return ("404 Not Found", vec![]);
            };
            let body = match heights[i] {
                Some(h) => format!(
                    r#"{{"confirmed":true,"block_height":{h},"block_hash":"{}","block_time":1600000000}}"#,
                    "00".repeat(32)
                ),
                None => s!(r#"{"confirmed":false}"#),
            };
            ("200 OK", body.into_bytes())
        });
        let (mut wallet, online) = setup_at(&url);
        let idx = seed_batch(
            &wallet,
            &"44".repeat(32),
            TransferStatus::WaitingSafeHeight,
            true,
            Some(i64::MAX),
        );
        let mut batch = wallet
            .database
            .iter_batch_transfers()
            .unwrap()
            .into_iter()
            .find(|bt| bt.idx == idx)
            .unwrap();
        batch.min_confirmations = 2;
        wallet.received_consignment_meta.insert(
            s!("recipient"),
            ReceivedConsignmentMeta {
                proxy_url: Some(ENDPOINT.to_string()),
                transfer_id: Some(s!("transfer")),
                sender_transport_endpoint: ENDPOINT.to_string(),
                sender_pubkey: s!("pk"),
                consignment_hash: "00".repeat(32),
                batch: false,
            },
        );
        wallet
            .received_unsafe_txids
            .insert(s!("recipient"), BTreeSet::from(txids));
        (wallet, online, batch)
    }

    #[test]
    fn wait_safe_height_waits_for_unsafe_history() {
        let check = |heights| {
            let (mut wallet, _online, batch) = park_on_safe_height(heights);
            assert_eq!(block_on(wallet.safe_height(2)), Ok(99));
            assert_eq!(block_on(wallet.safe_height(0)), Ok(101));
            let db_data = wallet.database.get_db_data(false).unwrap();
            block_on(wallet._wait_safe_height_async(&batch, &db_data))
        };
        for heights in [
            [None, Some(99)],
            [Some(100), Some(99)],
            [Some(99), None],
            [Some(99), Some(100)],
        ] {
            assert!(matches!(check(heights), Ok(None)), "{heights:?}");
        }
        assert!(matches!(
            check([Some(99), Some(99)]),
            Err(Error::Internal { details }) if details == "consignment not found in memory"
        ));
    }

    #[test]
    fn waiting_safe_height_can_be_failed() {
        let (mut wallet, online, batch) = park_on_safe_height([None, None]);
        let res = block_on(wallet.fail_transfers(online, Some(batch.idx), false, true));
        assert_eq!(res, Ok(true));
        assert_eq!(status(&wallet, batch.idx), TransferStatus::Failed);
    }

    // The resume takes the mode from the transport endpoints of the transfer, not of the invoice.
    #[test]
    fn wait_safe_height_mode_follows_the_transfer_endpoints() {
        let (mut wallet, _online, _) = park_on_safe_height([None, None]);
        let exp = (now().unix_timestamp() + 3600) as u64;
        let data = block_on(wallet.witness_receive(
            None,
            None,
            Assignment::Any,
            ReceiveAmountPolicy::Whatever,
            exp,
            vec![],
            1,
            None,
            None,
            None,
        ))
        .unwrap();
        let idx = data.batch_transfer_idx;
        // the invoice has a transport, the transfer has no transport endpoint
        let transfer = batch_transfer_row(&wallet, idx);
        let mut invoice = RgbInvoice::from_str(&data.invoice).unwrap();
        invoice.transports = vec![RgbTransport::from_str("rpc://127.0.0.1:1/json-rpc").unwrap()];
        let mut updated: DbTransferActMod = transfer.clone().into();
        updated.invoice_string = ActiveValue::Set(Some(invoice.to_string()));
        wallet.database.update_transfer(&mut updated).unwrap();
        let mut batch = DbBatchTransferActMod {
            idx: ActiveValue::Set(idx),
            txid: ActiveValue::Set(Some("44".repeat(32))),
            status: ActiveValue::Set(TransferStatus::WaitingSafeHeight),
            ..Default::default()
        };
        let batch = wallet.database.update_batch_transfer(&mut batch).unwrap();
        let dir = wallet.get_receive_dir(&transfer);
        wallet
            .received_unsafe_txids
            .insert(dir.clone(), BTreeSet::new());
        let consignment = include_bytes!("../../tests/fixtures/inspection/send.rgbc");
        wallet
            .received_consignments
            .insert(dir, consignment.to_vec());
        let db_data = wallet.database.get_db_data(false).unwrap();
        let res = block_on(wallet._wait_safe_height_async(&batch, &db_data)).unwrap();
        let status = res.map(|b| b.status);
        assert_eq!(status, Some(TransferStatus::WaitingBroadcast));
        assert_eq!(batch_transfer_row(&wallet, idx).ack, Some(true));
    }

    // The listing of every scope is the full listing filtered by that scope.
    fn check_scopes_match_all(wallet: &Wallet, filters: &[AssetFilter]) {
        let all = wallet
            .list_transfers(AssetFilter::AnyOrNone, TransferScope::All)
            .unwrap();
        let mut batch_idxs: Vec<i32> = all.iter().map(|t| t.batch_transfer_idx).collect();
        batch_idxs.dedup();
        let mut txids: Vec<String> = all.iter().filter_map(|t| t.txid.clone()).collect();
        txids.dedup();
        for filter in filters {
            let all = wallet
                .list_transfers(filter.clone(), TransferScope::All)
                .unwrap();
            for idx in &batch_idxs {
                let scoped = wallet
                    .list_transfers(filter.clone(), TransferScope::BatchTransfer(*idx))
                    .unwrap();
                let expected: Vec<&Transfer> = all
                    .iter()
                    .filter(|t| t.batch_transfer_idx == *idx)
                    .collect();
                assert_eq!(format!("{scoped:?}"), format!("{expected:?}"));
            }
            for txid in &txids {
                let scoped = wallet
                    .list_transfers(filter.clone(), TransferScope::Txid(txid.clone()))
                    .unwrap();
                let expected: Vec<&Transfer> = all
                    .iter()
                    .filter(|t| t.txid.as_ref() == Some(txid))
                    .collect();
                assert_eq!(format!("{scoped:?}"), format!("{expected:?}"));
            }
        }
    }

    #[test]
    fn list_transfers_scopes() {
        let (mut wallet, _) = setup();
        let send = seed_batch(&wallet, "t", TransferStatus::Initiated, false, None);
        // an extra allocation moved along by the send is not user driven
        let extra = wallet
            .database
            .set_asset_transfer(DbAssetTransferActMod {
                user_driven: ActiveValue::Set(false),
                batch_transfer_idx: ActiveValue::Set(send),
                asset_id: ActiveValue::Set(Some(s!("other"))),
                ..Default::default()
            })
            .unwrap();
        wallet
            .database
            .set_transfer(DbTransferActMod {
                asset_transfer_idx: ActiveValue::Set(extra),
                incoming: ActiveValue::Set(false),
                ..Default::default()
            })
            .unwrap();
        let script = new_script(&mut wallet);
        let status = TransferStatus::WaitingConfirmations;
        let rcv_a = seed_witness_receive(&wallet, "t", status, Some(0), &script);
        let rcv_b = seed_witness_receive(&wallet, "t", status, Some(1), &script);
        let status = TransferStatus::WaitingCounterparty;
        let pending = seed_witness_receive(&wallet, "p", status, Some(0), &script);
        let mut asset_transfer = DbAssetTransferActMod {
            idx: ActiveValue::Set(batch_transfer_row(&wallet, pending).asset_transfer_idx),
            asset_id: ActiveValue::Set(None),
            ..Default::default()
        };
        wallet
            .database
            .update_asset_transfer(&mut asset_transfer)
            .unwrap();

        let list = |filter: AssetFilter, scope: TransferScope| {
            wallet
                .list_transfers(filter, scope)
                .map(|ts| ts.iter().map(|t| t.batch_transfer_idx).collect::<Vec<_>>())
        };
        let unknown_txid = "0".repeat(64);
        let any = || AssetFilter::AnyOrNone;
        assert_eq!(list(any(), TransferScope::All).unwrap().len(), 4);
        assert_eq!(
            list(any(), TransferScope::Txid(s!("t"))).unwrap(),
            vec![send, rcv_a, rcv_b]
        );
        assert_eq!(
            list(any(), TransferScope::BatchTransfer(send)).unwrap(),
            vec![send]
        );
        assert_eq!(
            list(any(), TransferScope::BatchTransfer(rcv_b)).unwrap(),
            vec![rcv_b]
        );
        assert_eq!(
            list(AssetFilter::None, TransferScope::All).unwrap(),
            vec![pending]
        );
        assert!(
            list(AssetFilter::None, TransferScope::BatchTransfer(send))
                .unwrap()
                .is_empty()
        );
        assert!(
            list(any(), TransferScope::Txid(unknown_txid.clone()))
                .unwrap()
                .is_empty()
        );
        for filter in [any(), AssetFilter::None] {
            assert!(matches!(
                list(filter, TransferScope::BatchTransfer(999)),
                Err(Error::BatchTransferNotFound { idx: 999 })
            ));
        }
        let inexistent = || AssetFilter::Id(s!("rgb:inexistent"));
        for scope in [
            TransferScope::BatchTransfer(999),
            TransferScope::Txid(unknown_txid),
        ] {
            assert!(matches!(
                list(inexistent(), scope),
                Err(Error::AssetNotFound { .. })
            ));
        }
        check_scopes_match_all(&wallet, &[any(), AssetFilter::None]);
    }

    #[test]
    fn saved_transfer_keeps_unsigned_psbt() {
        use crate::keys::generate_keys;
        use crate::utils::MemStock;
        use crate::wallet::idb_store::WalletSnapshot;
        use crate::wallet::offline::test_wallet::make_test_wallet_with_keys;

        let keys = generate_keys(BitcoinNetwork::Regtest, WitnessVersion::Taproot);
        let mut wallet = make_test_wallet_with_keys(keys.clone());
        wallet.online_data = Some(OnlineData::for_test(INDEXER_URL));
        *wallet.rgb_stock.borrow_mut() = Some(MemStock::default());
        let (_, input) = seed_input(&wallet);
        let map = BTreeMap::from([(
            s!("asset"),
            info_asset(
                TypeOfTransition::Transfer,
                vec![recipient("r1", false, true)],
                HashMap::from([(input, vec![Assignment::Fungible(10)])]),
            ),
        )]);
        // no outgoing batch exists yet, as after a dry-run begin
        let info = InfoBatchTransfer {
            unsigned_psbt: Some(vec![1, 2, 3]),
            ..batch_info(HashMap::new())
        };
        let send = block_on(wallet._update_or_save_transfers(
            s!("t"),
            &map,
            &info,
            TransferStatus::WaitingCounterparty,
            &HashMap::new(),
            &[],
            true,
        ))
        .unwrap();
        let script = new_script(&mut wallet);
        let status = TransferStatus::WaitingConfirmations;
        let receive = seed_witness_receive(&wallet, "t", status, Some(0), &script);

        let check = |wallet: &Wallet| {
            let sent = wallet
                .list_transfers(AssetFilter::AnyOrNone, TransferScope::BatchTransfer(send))
                .unwrap();
            assert!(!sent.is_empty());
            assert!(sent.iter().all(|t| t.kind == TransferKind::Send));
            assert!(sent.iter().all(|t| t.psbt == Some(vec![1, 2, 3])));
        };
        check(&wallet);
        let received = wallet
            .list_transfers(AssetFilter::AnyOrNone, TransferScope::Txid(s!("t")))
            .unwrap()
            .into_iter()
            .find(|t| t.batch_transfer_idx == receive)
            .unwrap();
        assert_eq!(received.psbt, None);

        let json = serde_json::to_string(&wallet.snapshot().unwrap()).unwrap();
        let snapshot: WalletSnapshot = serde_json::from_str(&json).unwrap();
        let mut restored = make_test_wallet_with_keys(keys);
        restored.restore_from_snapshot(snapshot).unwrap();
        check(&restored);
    }

    #[test]
    fn list_unspents_sets_derivation_index() {
        let (mut wallet, _) = setup();
        let e0 = wallet
            .bdk_wallet
            .reveal_next_address(KeychainKind::External);
        let e1 = wallet
            .bdk_wallet
            .reveal_next_address(KeychainKind::External);
        let i0 = wallet
            .bdk_wallet
            .reveal_next_address(KeychainKind::Internal);
        let txid = apply_tx_paying(
            &mut wallet,
            &[
                e0.address.script_pubkey(),
                e1.address.script_pubkey(),
                i0.address.script_pubkey(),
            ],
        );
        seed_txo(&wallet, &txid, 0);
        let middle = seed_txo(&wallet, &txid, 1);
        let unknown_txid = "3".repeat(64);
        seed_txo(&wallet, &unknown_txid, 0);
        // the middle TXO is spent and waits for confirmations
        wallet
            .database
            .update_txo(DbTxoActMod {
                idx: ActiveValue::Set(middle),
                spent: ActiveValue::Set(true),
                ..Default::default()
            })
            .unwrap();
        let batch = seed_batch(
            &wallet,
            "s",
            TransferStatus::WaitingConfirmations,
            false,
            None,
        );
        wallet
            .database
            .set_coloring(DbColoringActMod {
                txo_idx: ActiveValue::Set(middle),
                asset_transfer_idx: ActiveValue::Set(
                    batch_transfer_row(&wallet, batch).asset_transfer_idx,
                ),
                r#type: ActiveValue::Set(ColoringType::Input),
                assignment: ActiveValue::Set(Assignment::Fungible(1)),
                ..Default::default()
            })
            .unwrap();

        let unspents = block_on(wallet.list_unspents(None, false, true)).unwrap();
        let colored: Vec<(String, u32)> = unspents
            .iter()
            .filter(|u| u.utxo.colorable)
            .map(|u| (u.utxo.outpoint.txid.clone(), u.utxo.outpoint.vout))
            .collect();
        assert_eq!(
            colored,
            vec![
                (txid.clone(), 0),
                (txid.clone(), 1),
                (unknown_txid.clone(), 0)
            ]
        );
        let index = |txid: &str, vout: u32, colorable: bool| {
            let unspent = unspents
                .iter()
                .find(|u| {
                    u.utxo.outpoint.txid == txid
                        && u.utxo.outpoint.vout == vout
                        && u.utxo.colorable == colorable
                })
                .unwrap();
            unspent.utxo.derivation_index
        };
        assert_eq!(index(&txid, 0, true), Some(e0.index));
        assert_eq!(index(&txid, 1, true), Some(e1.index));
        assert_eq!(index(&unknown_txid, 0, true), None);
        assert_eq!(index(&txid, 2, false), Some(i0.index));
    }

    // An outgoing batch of an RGB send that waits for the ACK of its proxy recipient. The TX
    // spends the TXO `01..01:0`.
    fn seed_rgb_send(wallet: &mut Wallet, proxy: &str) -> i32 {
        let (psbt, txid) = dummy_psbt();
        let idx = seed_outgoing(
            wallet,
            &txid,
            TransferStatus::WaitingCounterparty,
            Some(now().unix_timestamp() + 1000),
            None,
            proxy,
            None,
        );
        wallet.transfer_artifacts.insert(
            txid,
            TransferArtifacts {
                signed_tx: Some(raw_tx(&psbt)),
                ..artifacts(BTreeMap::new())
            },
        );
        seed_txo(wallet, &"01".repeat(32), 0);
        idx
    }

    #[test]
    fn abort_before_a_write_restores_the_refresh_of_an_rgb_send() {
        let c = Arc::new(crate::AbortController::new());
        let cut = Arc::new(crate::AbortController::new());
        let fire_cut = cut.clone();
        let broadcast = cut.signal();
        let unknown = esplora_route(None);
        let known = esplora_route(Some(raw_tx(&dummy_psbt().0)));
        // the signal fires at the broadcast, which reaches the indexer
        let url = fake_esplora(move |path| match path {
            "/tx" => {
                fire_cut.abort();
                ("200 OK", vec![])
            }
            _ if broadcast.aborted() => known(path),
            _ => unknown(path),
        });
        let (mut wallet, online) = setup_at(&url);
        let mut server = mockito::Server::new();
        let body = ack_get_body(RECIPIENT_SEED, true);
        let fire = c.clone();
        // the proxy ACKs and the signal fires as it answers
        let _ack = server
            .mock("POST", "/")
            .match_body(mockito::Matcher::Regex(s!("ack.get")))
            .with_header("content-type", "application/json")
            .with_body_from_request(move |_| {
                fire.abort();
                body.clone().into_bytes()
            })
            .create();
        let idx = seed_rgb_send(&mut wallet, &server.url());
        let before = state(&wallet);

        let res = block_on(wallet.with_abort(Some(c.signal()), async |w| {
            w.refresh(online.clone(), None, vec![], true).await
        }));

        assert_eq!(res.err(), Some(Error::Aborted));
        assert_eq!(state(&wallet), before);
        assert_eq!(status(&wallet, idx), TransferStatus::WaitingCounterparty);
        assert!(wallet.broadcast_txs.is_empty());
        // the call runs on to the broadcast, and the transfer that broadcast keeps its own result
        let res = block_on(crate::abort::scope(
            Some(cut.signal()),
            wallet._refresh(None, vec![], true),
        ))
        .unwrap();
        assert!(cut.signal().aborted());
        assert_eq!(wallet.broadcast_txs.len(), 1);
        assert!(res[&idx].failure.is_some());
        assert_ne!(res[&idx].failure, Some(Error::Aborted));
    }

    // a witness receive, whose consignment cannot be parsed
    fn seed_witness_consignment(wallet: &mut Wallet, proxy_url: &str, expiration: i64) -> i32 {
        let receive = seed_receive_with_consignment(wallet, proxy_url, expiration);
        let rid = recipient_id_from_script_buf(new_script(wallet), BitcoinNetwork::Regtest);
        let mut transfer: DbTransferActMod = batch_transfer_row(wallet, receive).into();
        transfer.recipient_type = ActiveValue::Set(Some(RecipientTypeFull::Witness { vout: None }));
        transfer.recipient_id = ActiveValue::Set(Some(rid.clone()));
        wallet.database.update_transfer(&mut transfer).unwrap();
        let key = rid.clone();
        let consignment = wallet.received_consignments.remove("recipient").unwrap();
        wallet
            .received_consignments
            .insert(key.clone(), consignment);
        let meta = wallet
            .received_consignment_meta
            .remove("recipient")
            .unwrap();
        wallet.received_consignment_meta.insert(key, meta);
        receive
    }

    // The refresh refuses a receive and posts its NACK, then aborts on the next transfer.
    #[test]
    fn abort_after_a_write_keeps_the_refresh_of_an_rgb_send() {
        let c = Arc::new(crate::AbortController::new());
        let (mut wallet, online) = setup();
        let mut post = mockito::Server::new();
        let _post = rpc_mock(
            &mut post,
            "ack.post",
            r#"{"jsonrpc":"2.0","id":null,"result":{"result":true}}"#,
        );
        let receive =
            seed_witness_consignment(&mut wallet, &post.url(), now().unix_timestamp() + 3600);
        let mut get = mockito::Server::new();
        let fire = c.clone();
        let _get = get
            .mock("POST", "/")
            .match_body(mockito::Matcher::Regex(s!("ack.get")))
            .with_body_from_request(move |_| {
                fire.abort();
                ACK_GET_EMPTY.as_bytes().to_vec()
            })
            .create();
        let send = seed_rgb_send(&mut wallet, &get.url());

        let res = block_on(wallet.with_abort(Some(c.signal()), async |w| {
            w.refresh(online.clone(), None, vec![], true).await
        }));

        assert_eq!(res.err(), Some(Error::Aborted));
        assert_eq!(status(&wallet, receive), TransferStatus::Failed);
        assert_eq!(status(&wallet, send), TransferStatus::WaitingCounterparty);
    }

    // fail_transfers refuses a receive and releases it on the proxy. Then the signal fires.
    #[test]
    fn fail_transfers_abort_keeps_the_batches_it_handled() {
        let c = Arc::new(crate::AbortController::new());
        let (mut wallet, online) = setup();
        let mut post = mockito::Server::new();
        let _post = rpc_mock(
            &mut post,
            "ack.post",
            r#"{"jsonrpc":"2.0","id":null,"result":{"result":true}}"#,
        );
        // an aborted call sends no release
        let release = post
            .mock("POST", "/")
            .match_body(mockito::Matcher::Regex(s!(r"transfer\.(retrieved|delete)")))
            .expect(0)
            .create();
        let mut other_post = mockito::Server::new();
        let fire = c.clone();
        // the signal fires at the NACK of the second batch
        let _other_post = other_post
            .mock("POST", "/")
            .match_body(mockito::Matcher::Regex(s!("ack.post")))
            .with_header("content-type", "application/json")
            .with_body_from_request(move |_| {
                fire.abort();
                br#"{"jsonrpc":"2.0","id":null,"result":{"result":true}}"#.to_vec()
            })
            .create();
        let expired = now().unix_timestamp() - 3600;
        let receive = seed_witness_consignment(&mut wallet, &post.url(), expired);
        let other = seed_witness_consignment(&mut wallet, &other_post.url(), expired);

        let res = block_on(wallet.with_abort(Some(c.signal()), async |w| {
            w.fail_transfers(online, None, false, true).await
        }));

        assert_eq!(res.err(), Some(Error::Aborted));
        release.assert();
        assert_eq!(status(&wallet, receive), TransferStatus::Failed);
        assert_eq!(status(&wallet, other), TransferStatus::WaitingCounterparty);
    }

    #[test]
    fn abort_after_a_transfer_that_wrote_nothing_restores_it() {
        let (mut wallet, _) = setup();
        let idx = seed_batch(
            &wallet,
            "t",
            TransferStatus::WaitingCounterparty,
            false,
            None,
        );
        let c = crate::AbortController::new();
        c.abort();

        let res = block_on(crate::abort::scope(
            Some(c.signal()),
            wallet._refresh(None, vec![], true),
        ))
        .unwrap();

        assert_eq!(res[&idx].failure, Some(Error::Aborted));
        assert_eq!(res[&idx].updated_status, None);
    }

    // the expected TX with a witness: same txid
    fn witnessed_tx() -> Vec<u8> {
        let mut tx = Psbt::from_str(&dummy_psbt().0).unwrap().unsigned_tx;
        tx.input[0].witness.push([1u8]);
        bdk_wallet::bitcoin::consensus::serialize(&tx)
    }

    #[derive(Clone, Copy, Debug)]
    enum HostileRelease {
        InvalidBase64,
        InvalidCiphertext,
        InvalidHash,
        HashMismatch,
        InvalidTx,
        OtherTx,
        StrippedWitnesses,
    }

    fn hostile_fields(r: HostileRelease) -> String {
        let expected = raw_tx(&dummy_psbt().0);
        let other = raw_tx(&dummy_psbt_to(ScriptBuf::from_bytes(vec![0x6a])).0);
        let (ob, oh, opk) = encrypted_release(&other, &OPERATION_SEED);
        release_fields(match r {
            HostileRelease::InvalidBase64 => (s!("!"), oh, opk),
            HostileRelease::InvalidCiphertext => {
                (general_purpose::STANDARD.encode([0u8; 32]), oh, opk)
            }
            HostileRelease::InvalidHash => (ob, s!("invalid"), opk),
            HostileRelease::HashMismatch => {
                encrypted_release_with_hash(&expected, &sha256_digest(&other), &OPERATION_SEED)
            }
            HostileRelease::InvalidTx => encrypted_release(b"not a transaction", &OPERATION_SEED),
            HostileRelease::OtherTx => (ob, oh, opk),
            // encrypted with a proxy key, not the sender key
            HostileRelease::StrippedWitnesses => encrypted_release(&expected, &[2; 32]),
        })
    }

    // an esplora that accepts every broadcast and knows no TX
    fn accepting_esplora() -> String {
        let route = esplora_route(None);
        fake_esplora(move |p| {
            if p.ends_with("/tx") {
                ("200 OK", b"ok".to_vec())
            } else {
                route(p)
            }
        })
    }

    // a receive of the dummy_psbt TX that waits for the ACK of the sender at `url`
    fn seed_released_receive(
        wallet: &mut Wallet,
        url: &str,
        deadline: Option<i64>,
    ) -> (i32, DbTransfer) {
        let idx = seed_batch(
            wallet,
            &dummy_psbt().1,
            TransferStatus::WaitingCounterparty,
            true,
            Some(now().unix_timestamp() + 3600),
        );
        let mut batch = DbBatchTransferActMod {
            idx: ActiveValue::Set(idx),
            operation_secret_key: ActiveValue::Set(Some(RECIPIENT_SEED.to_vec())),
            broadcast_deadline: ActiveValue::Set(deadline),
            ..Default::default()
        };
        wallet.database.update_batch_transfer(&mut batch).unwrap();
        let transfer = wallet.database.iter_transfers().unwrap().pop().unwrap();
        let mut updated: DbTransferActMod = transfer.clone().into();
        updated.proxy_transfer_id = ActiveValue::Set(Some(s!("transfer")));
        updated.consignment_hash = ActiveValue::Set(Some("00".repeat(32)));
        let transfer = wallet.database.update_transfer(&mut updated).unwrap();
        wallet
            .save_sender_transport_endpoint(transfer.idx, url)
            .unwrap();
        insert_sender_meta(wallet, &transfer, url);
        (idx, transfer)
    }

    fn sender_data(url: &str) -> ProxyReceiveData {
        ProxyReceiveData {
            proxy_url: url.into(),
            transfer_id: s!("transfer"),
            sender_proxy: url.into(),
            sender_pubkey: sender_pk(),
            consignment_hash: "00".repeat(32),
            recipient_encryption: Encryption::Optional,
            batch: false,
        }
    }

    fn ack_body(fields: &str) -> String {
        format!(r#"{{"jsonrpc":"2.0","id":null,"result":{{"result":true{fields}}}}}"#)
    }

    #[test]
    fn hostile_release_is_neither_saved_nor_broadcast() {
        let (mut wallet, online) = setup_at(&accepting_esplora());
        let mut server = mockito::Server::new();
        let _info = rpc_mock(&mut server, "server.info", INFO_BODY);
        let deadline = now().unix_timestamp() + 1000;
        let (idx, transfer) = seed_released_receive(&mut wallet, &server.url(), Some(deadline));
        BROADCAST_TXIDS.with_borrow_mut(Vec::clear);

        for v in [
            HostileRelease::InvalidBase64,
            HostileRelease::InvalidCiphertext,
            HostileRelease::InvalidHash,
            HostileRelease::HashMismatch,
            HostileRelease::InvalidTx,
            HostileRelease::OtherTx,
            HostileRelease::StrippedWitnesses,
        ] {
            let ack = rpc_mock(&mut server, "ack.post", &ack_body(&hostile_fields(v)));
            let batch = batch_row(&wallet, idx);
            let res = block_on(wallet.ack_consignment(
                &batch,
                &transfer,
                &mut batch.clone().into(),
                &sender_data(&server.url()),
                &RECIPIENT_SEED,
                None,
                None,
            ));
            assert!(
                matches!(res, Ok(Some(ref b)) if b.status == TransferStatus::WaitingBroadcast),
                "{v:?}: {res:?}"
            );
            assert!(wallet.received_signed_txs.is_empty(), "{v:?}");
            assert!(BROADCAST_TXIDS.with_borrow(Vec::is_empty), "{v:?}");

            let res = block_on(wallet.refresh(online, None, vec![], true)).unwrap();
            assert_eq!(
                res[&idx],
                RefreshedTransfer {
                    updated_status: None,
                    failure: None,
                },
                "{v:?}"
            );
            assert_eq!(
                status(&wallet, idx),
                TransferStatus::WaitingBroadcast,
                "{v:?}"
            );
            assert!(wallet.received_signed_txs.is_empty(), "{v:?}");
            assert!(BROADCAST_TXIDS.with_borrow(Vec::is_empty), "{v:?}");
            ack.remove();
        }

        // the sender key comes from the consignment, not from the ACK response
        let (tx, hash, _) = encrypted_release(&witnessed_tx(), &OPERATION_SEED);
        let _ack = rpc_mock(
            &mut server,
            "ack.post",
            &ack_body(&format!(r#","signed_tx":"{tx}","signed_tx_hash":"{hash}""#)),
        );
        let res = block_on(wallet.refresh(online, None, vec![], true)).unwrap();
        assert_eq!(
            res[&idx],
            RefreshedTransfer {
                updated_status: Some(TransferStatus::WaitingConfirmations),
                failure: None,
            }
        );
        assert_eq!(
            wallet
                .received_signed_txs
                .get(&wallet.get_receive_dir(&transfer)),
            Some(&witnessed_tx())
        );
        assert_eq!(
            BROADCAST_TXIDS.with_borrow(Vec::clone),
            vec![dummy_psbt().1]
        );
    }

    #[test]
    fn hostile_release_falls_back_to_the_donation_tx() {
        let donation_tx: BdkTransaction =
            bdk_wallet::bitcoin::consensus::deserialize(&raw_tx(&dummy_psbt().0)).unwrap();
        for (esplora, accepted) in [(accepting_esplora(), true), (fee_refusing_esplora(), false)] {
            let (mut wallet, _) = setup_at(&esplora);
            let mut server = mockito::Server::new();
            let _ack = rpc_mock(
                &mut server,
                "ack.post",
                &ack_body(&hostile_fields(HostileRelease::OtherTx)),
            );
            let (idx, transfer) = seed_released_receive(&mut wallet, &server.url(), None);
            BROADCAST_TXIDS.with_borrow_mut(Vec::clear);
            let batch = batch_row(&wallet, idx);
            let res = block_on(wallet.ack_consignment(
                &batch,
                &transfer,
                &mut batch.clone().into(),
                &sender_data(&server.url()),
                &RECIPIENT_SEED,
                None,
                Some(donation_tx.clone()),
            ));
            assert_eq!(
                BROADCAST_TXIDS.with_borrow(Vec::clone),
                vec![dummy_psbt().1]
            );
            assert!(wallet.received_signed_txs.is_empty());
            if accepted {
                assert!(
                    matches!(res, Ok(Some(ref b)) if b.status == TransferStatus::WaitingConfirmations),
                    "{res:?}"
                );
            } else {
                assert!(matches!(res, Err(Error::MaxFeeExceeded { .. })), "{res:?}");
            }
        }
    }
}

#[cfg(test)]
mod bfa_tests {
    use super::*;

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn bfa_known_circulating_supply_kept_when_unread() {
        use crate::api::evm::tests::{block_on, mock_rpc};
        use crate::database::memory_db::{ActiveValue, DbAssetActMod};
        use crate::no_wallet::{RgbBridgeLocationInfo, RgbEvmContractInfo};

        let wallet = crate::wallet::offline::test_wallet::make_test_wallet();
        let asset_id = ContractId::copy_from_slice([5; 32]).unwrap().to_string();
        wallet
            .database
            .set_asset(DbAssetActMod {
                id: ActiveValue::Set(asset_id.clone()),
                schema: ActiveValue::Set(AssetSchema::Bfa),
                ticker: ActiveValue::Set(Some(s!("BFA"))),
                known_circulating_supply: ActiveValue::Set(None),
                bridge_location: ActiveValue::Set(Some(RgbBridgeLocationInfo::Evm(
                    RgbEvmContractInfo {
                        chain_id: 31337,
                        address: s!("0x00000000000000000000000000000000000000b1"),
                    },
                ))),
                ..Default::default()
            })
            .unwrap();
        let update = |call_body: Option<&str>| {
            let mut server = mockito::Server::new();
            let body = call_body.unwrap_or(r#""error":{"code":-32000,"message":"node down"}"#);
            let mocks = [mock_rpc(&mut server, r#"{"method":"eth_call"}"#, body)];
            let res = block_on(wallet._update_bfa_known_circulating_supply(
                &EvmClient::new(&server.url()),
                &EvmAddress::default(),
                asset_id.clone(),
            ));
            mocks.iter().for_each(|m| m.assert());
            assert_eq!(res, Ok(()));
            wallet
                .database
                .check_asset_exists(asset_id.clone())
                .unwrap()
                .known_circulating_supply
        };
        let listed = || {
            wallet
                .list_assets(vec![AssetSchema::Bfa])
                .unwrap()
                .bfa
                .unwrap()[0]
                .known_circulating_supply
        };

        // never read
        assert_eq!(listed(), 0);
        // a supply read sets it
        assert_eq!(
            update(Some(&format!(r#""result":"0x{:064x}""#, 42))),
            Some(s!("42"))
        );
        assert_eq!(listed(), 42);
        // the bridge does not count the supply
        assert_eq!(
            update(Some(r#""error":{"code":3,"message":"execution reverted"}"#)),
            Some(s!("42"))
        );
        // the node fails
        assert_eq!(update(None), Some(s!("42")));
        // a lower supply read replaces it
        assert_eq!(
            update(Some(&format!(r#""result":"0x{:064x}""#, 7))),
            Some(s!("7"))
        );
        assert_eq!(listed(), 7);
    }

    #[test]
    fn mint_right_is_not_an_input_of_a_fungible_send() {
        let mint = Opout::new(OpId::from([1u8; 32]), OS_MINT, 0);
        let needed = AssignmentsCollection {
            fungible: 30,
            ..Default::default()
        };
        // the send moves it as an extra allocation
        assert!(!AssignmentsCollection::default().opout_contributes(
            &mint,
            &AllocatedState::Void,
            &needed
        ));
        assert_eq!(
            Assignment::from_opout_and_state(mint, &AllocatedState::Void),
            Assignment::MintRight
        );
    }

    #[test]
    fn link_right_assignment() {
        let link = Opout::new(OpId::from([1u8; 32]), OS_LINK, 0);
        let assignment = Assignment::from_opout_and_state(link, &AllocatedState::Void);
        assert_eq!(assignment, Assignment::LinkRight);
        let mut collected = AssignmentsCollection::default();
        assignment.add_to_assignments(&mut collected);
        assert!(collected.link);
        let needed = AssignmentsCollection {
            link: true,
            ..Default::default()
        };
        assert!(AssignmentsCollection::default().opout_contributes(
            &link,
            &AllocatedState::Void,
            &needed
        ));
        assert!(!collected.opout_contributes(&link, &AllocatedState::Void, &needed));
        assert!(!AssignmentsCollection::default().enough(&needed));
        assert!(collected.enough(&needed));
        assert!(!AssetSchema::Nia.supports_link());
        assert!(AssetSchema::Ifa.supports_link());
        assert!(AssetSchema::Bfa.supports_link());
        assert_eq!(TypeOfTransition::Link.type_name(), "link");
    }

    #[test]
    fn issue_with_invalid_linked_from_contract() {
        use crate::wallet::offline::test_wallet::make_test_wallet;

        let mut wallet = make_test_wallet();
        wallet.wallet_data.supported_schemas = AssetSchema::VALUES.to_vec();
        let invalid = Error::InvalidContractId {
            contract_id: s!("invalid"),
        };
        let issue_ifa = |linked_from: &str, skip: bool| {
            wallet
                .issue_asset_ifa(
                    Some(s!("IFA")),
                    s!("Name"),
                    0,
                    vec![10],
                    vec![],
                    None,
                    true,
                    Some(linked_from.to_string()),
                    skip,
                )
                .unwrap_err()
        };
        let issue_bfa = |linked_from: &str, skip: bool| {
            wallet
                .issue_asset_bfa(
                    Some(s!("BFA")),
                    s!("Name"),
                    0,
                    1,
                    31337,
                    s!("0x5FbDB2315678afecb367f032d93F642f64180aa3"),
                    None,
                    true,
                    Some(linked_from.to_string()),
                    skip,
                )
                .unwrap_err()
        };
        for skip in [false, true] {
            assert_eq!(issue_ifa("invalid", skip), invalid);
            assert_eq!(issue_bfa("invalid", skip), invalid);
        }

        use crate::database::memory_db::{ActiveValue, DbAssetActMod};
        let nia = ContractId::copy_from_slice([1; 32]).unwrap().to_string();
        let linked = ContractId::copy_from_slice([2; 32]).unwrap().to_string();
        let unknown = ContractId::copy_from_slice([3; 32]).unwrap().to_string();
        for (id, schema, linked_to) in [
            (&nia, AssetSchema::Nia, None),
            (&linked, AssetSchema::Ifa, Some(unknown.clone())),
        ] {
            wallet
                .database
                .set_asset(DbAssetActMod {
                    id: ActiveValue::Set(id.clone()),
                    schema: ActiveValue::Set(schema),
                    linked_to_contract: ActiveValue::Set(linked_to),
                    ..Default::default()
                })
                .unwrap();
        }
        let cases = [
            (
                &nia,
                Error::InvalidLinkedContract {
                    contract_id: nia.clone(),
                    details: s!("schema Nia doesn't support links"),
                },
            ),
            (
                &linked,
                Error::InvalidLinkedContract {
                    contract_id: linked.clone(),
                    details: format!("it's already linked to contract {unknown}"),
                },
            ),
            (
                &unknown,
                Error::UnknownLinkedContract {
                    contract_id: unknown.clone(),
                },
            ),
        ];
        for (linked_from, expected) in cases {
            assert_eq!(issue_ifa(linked_from, false), expected);
            assert_eq!(issue_bfa(linked_from, false), expected);
            // the wallet has no UTXOs, so issuance fails later
            for err in [issue_ifa(linked_from, true), issue_bfa(linked_from, true)] {
                assert!(
                    !matches!(
                        err,
                        Error::UnknownLinkedContract { .. } | Error::InvalidLinkedContract { .. }
                    ),
                    "{err:?}"
                );
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn link_begin_refuses_invalid_input() {
        use crate::api::evm::tests::block_on;
        use crate::database::memory_db::{ActiveValue, DbAssetActMod};

        let mut wallet = crate::wallet::offline::test_wallet::make_test_wallet();
        wallet.wallet_data.supported_schemas = vec![AssetSchema::Nia, AssetSchema::Ifa];
        let url = "http://127.0.0.1:1";
        wallet.online_data = Some(OnlineData::for_test(url));
        let online = Online { id: 1 };
        let ifa = ContractId::copy_from_slice([9; 32]).unwrap().to_string();
        let unrelated = ContractId::copy_from_slice([7; 32]).unwrap().to_string();
        let mislinked = ContractId::copy_from_slice([6; 32]).unwrap().to_string();
        let other = ContractId::copy_from_slice([8; 32]).unwrap().to_string();
        for (id, schema, linked_from) in [
            (ifa.as_str(), AssetSchema::Ifa, None),
            ("rgb:nia", AssetSchema::Nia, None),
            (unrelated.as_str(), AssetSchema::Ifa, None),
            (mislinked.as_str(), AssetSchema::Ifa, Some(other.clone())),
        ] {
            wallet
                .database
                .set_asset(DbAssetActMod {
                    id: ActiveValue::Set(id.to_string()),
                    schema: ActiveValue::Set(schema),
                    linked_from_contract: ActiveValue::Set(linked_from),
                    ..Default::default()
                })
                .unwrap();
        }
        let cases = [
            (
                "rgb:unknown",
                other.as_str(),
                Error::AssetNotFound {
                    asset_id: s!("rgb:unknown"),
                },
            ),
            (
                "rgb:nia",
                other.as_str(),
                Error::UnsupportedLink {
                    asset_schema: AssetSchema::Nia,
                },
            ),
            (
                ifa.as_str(),
                "invalid",
                Error::InvalidContractId {
                    contract_id: s!("invalid"),
                },
            ),
            (ifa.as_str(), ifa.as_str(), Error::CannotLinkToItself),
            (
                ifa.as_str(),
                other.as_str(),
                Error::UnknownLinkedContract {
                    contract_id: other.clone(),
                },
            ),
            (
                ifa.as_str(),
                unrelated.as_str(),
                Error::InvalidLinkedContract {
                    contract_id: unrelated.clone(),
                    details: format!("it has not been issued linked from contract {ifa}"),
                },
            ),
            (
                ifa.as_str(),
                mislinked.as_str(),
                Error::InvalidLinkedContract {
                    contract_id: mislinked.clone(),
                    details: format!("it has not been issued linked from contract {ifa}"),
                },
            ),
        ];
        let mut link_begin = |id: &str, linked_to: &str, skip: bool| {
            block_on(wallet.link_begin(
                online.clone(),
                id.to_string(),
                linked_to.to_string(),
                1,
                1,
                skip,
                true,
            ))
            .unwrap_err()
        };
        for (id, linked_to, expected) in cases {
            assert_eq!(link_begin(id, linked_to, false), expected);
        }
        // the skip keeps the other checks
        assert_eq!(
            link_begin(ifa.as_str(), ifa.as_str(), true),
            Error::CannotLinkToItself
        );
        assert_eq!(
            link_begin(ifa.as_str(), "invalid", true),
            Error::InvalidContractId {
                contract_id: s!("invalid"),
            }
        );
        assert_eq!(
            link_begin("rgb:nia", other.as_str(), true),
            Error::UnsupportedLink {
                asset_schema: AssetSchema::Nia,
            }
        );
        // the skip removes the contract checks, so input selection fails later
        for linked_to in [&other, &unrelated, &mislinked] {
            let err = link_begin(ifa.as_str(), linked_to, true);
            assert!(
                !matches!(
                    err,
                    Error::UnknownLinkedContract { .. } | Error::InvalidLinkedContract { .. }
                ),
                "{err:?}"
            );
        }
    }

    #[test]
    fn issue_asset_bfa_takes_unicode_ticker() {
        use crate::wallet::offline::test_wallet::make_test_wallet;

        let mut wallet = make_test_wallet();
        wallet.wallet_data.supported_schemas = vec![AssetSchema::Nia, AssetSchema::Bfa];
        let issue = |ticker: Option<String>| {
            wallet.issue_asset_bfa(
                ticker,
                s!("Name"),
                0,
                1,
                31337,
                s!("0x5FbDB2315678afecb367f032d93F642f64180aa3"),
                None,
                false,
                None,
                false,
            )
        };
        assert!(matches!(
            issue(Some(s!(""))),
            Err(Error::InvalidTicker { details: m }) if m == "ticker must contain at least one character."
        ));
        assert!(matches!(
            issue(Some("₿TC".repeat(5) + "₿t")),
            Err(Error::InvalidTicker { details: m }) if m == "ticker has 17 characters, while at most 16 are allowed."
        ));
    }

    #[test]
    fn issue_asset_ifa_takes_unicode_ticker() {
        use crate::wallet::offline::test_wallet::make_test_wallet;

        let mut wallet = make_test_wallet();
        wallet.wallet_data.supported_schemas = vec![AssetSchema::Nia, AssetSchema::Ifa];
        let issue = |ticker: Option<String>| {
            wallet.issue_asset_ifa(
                ticker,
                s!("Name"),
                0,
                vec![1],
                vec![],
                None,
                false,
                None,
                false,
            )
        };
        assert!(matches!(
            issue(Some(s!(""))),
            Err(Error::InvalidTicker { details: m }) if m == "ticker must contain at least one character."
        ));
        assert!(matches!(
            issue(Some("₿TC".repeat(5) + "₿t")),
            Err(Error::InvalidTicker { details: m }) if m == "ticker has 17 characters, while at most 16 are allowed."
        ));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn evm_reject_list_rejects_descendants_of_rejected_opout() {
        use crate::api::evm::tests::*;
        use crate::api::evm::{REJECT_LIST_ENTRIES_SELECTOR, REJECT_LIST_LENGTH_SELECTOR};
        use crate::wallet::offline::test_wallet::make_test_wallet;

        // entry 1 rejects, entry 2 allows, both finalized
        let mut server = mockito::Server::new();
        let length = format!("0x{:064x}", 2);
        let zero = EvmAddress::default().to_string();
        let _mocks = [
            mock_rpc(
                &mut server,
                r#"{"method":"eth_blockNumber"}"#,
                r#""result":"0x10""#,
            ),
            mock_finalized_block(&mut server, 8),
            mock_eth_call(&mut server, &zero, 8, REJECT_LIST_LENGTH_SELECTOR, &length),
            mock_eth_call(
                &mut server,
                &zero,
                0x10,
                REJECT_LIST_LENGTH_SELECTOR,
                &length,
            ),
            mock_eth_call(
                &mut server,
                &zero,
                0x10,
                &format!("{REJECT_LIST_ENTRIES_SELECTOR}{:064x}{:064x}", 0, 2),
                &encode_entries(&[(1, true), (2, false)]),
            ),
        ];
        let mut wallet = make_test_wallet();
        let mut online_data = OnlineData::for_test(&server.url());
        online_data.evm_chains = HashMap::from([(
            31337,
            EvmChain {
                rpc_url: server.url(),
                min_mint_lock_blocks: 2,
                max_mint_lock_blocks: 10,
            },
        )]);
        wallet.online_data = Some(online_data);
        let source = RejectListSource::Evm(EvmContract {
            chain_id: 31337,
            address: Default::default(),
        });
        let (reject, allow) = block_on(wallet._get_reject_list_async(&source)).unwrap();
        assert_eq!(reject, HashSet::from([test_opout(1)]));
        assert_eq!(allow, HashSet::from([test_opout(2)]));

        // 1 -> 3 -> 5 and 1 -> 2 -> 4: the allowed opout 2 shields 4 but not 3 and 5
        let mut dag = rgbstd::validation::OpsDag::new();
        for b in 1..=5 {
            dag.register_op(test_opout(b).op);
        }
        for (parent, child) in [(1, 3), (1, 2), (2, 4), (3, 5)] {
            dag.connect_input(test_opout(parent), test_opout(child).op);
        }
        let check = |opouts: &[u8]| {
            rejected_opouts(
                &dag,
                &reject,
                &allow,
                &opouts.iter().map(|b| test_opout(*b)).collect(),
            )
            .unwrap()
        };
        assert_eq!(check(&[3, 4]), HashSet::from([test_opout(3)]));
        assert_eq!(check(&[5]), HashSet::from([test_opout(5)]));
        assert_eq!(check(&[1]), HashSet::from([test_opout(1)]));
        assert_eq!(check(&[2]), HashSet::new());

        // a chain with no URL gives an error, not an empty list
        wallet.online_data.as_mut().unwrap().evm_chains.clear();
        assert!(matches!(
            block_on(wallet._get_reject_list_async(&source)),
            Err(Error::NoEvmRpcUrl { chain_id: 31337 })
        ));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn received_reject_list_check_needs_the_ops_dag() {
        use crate::api::evm::REJECT_LIST_LENGTH_SELECTOR;
        use crate::api::evm::tests::*;
        use crate::wallet::offline::test_wallet::make_test_wallet;

        // A transfer with no bundles, from the BFA issuance. The slice skips the file magic.
        let mut data = &include_bytes!("../../tests/fixtures/inspection/issuance_bfa.rgbc")[7..];
        let contract = Contract::strict_decode(&mut StrictReader::with(StreamReader::new::<
            FILE_MAX_LEN,
        >(&mut data)))
        .unwrap();
        let consignment = RgbTransfer {
            version: contract.version,
            transfer: true,
            genesis: contract.genesis,
            bundles: Default::default(),
        };
        let Some(RejectListSource::Evm(EvmContract { chain_id, .. })) =
            genesis_reject_list_source_validated(AssetSchema::Bfa, &consignment.genesis).unwrap()
        else {
            panic!("the BFA fixture has an EVM reject list")
        };

        let mut server = mockito::Server::new();
        // The list is empty. The latest and finalized blocks are the same.
        let _mocks = [
            mock_rpc(
                &mut server,
                r#"{"method":"eth_blockNumber"}"#,
                r#""result":"0x10""#,
            ),
            mock_finalized_block(&mut server, 0x10),
            mock_eth_call_hits(
                &mut server,
                "0x10",
                REJECT_LIST_LENGTH_SELECTOR,
                &format!("0x{:064x}", 0),
                2,
            ),
        ];
        let mut wallet = make_test_wallet();
        let mut online_data = OnlineData::for_test(&server.url());
        online_data.evm_chains = HashMap::from([(
            chain_id,
            EvmChain {
                rpc_url: server.url(),
                min_mint_lock_blocks: 2,
                max_mint_lock_blocks: 10,
            },
        )]);
        wallet.online_data = Some(online_data);

        let pending = consignment
            .clone()
            .validate_deterministic(
                &AssetSchema::Bfa.schema_rules(),
                &ValidationConfig {
                    chain_net: consignment.genesis.chain_net,
                    ..Default::default()
                },
            )
            .unwrap();
        let res = block_on(wallet._check_received_consignment(
            pending,
            &consignment,
            RgbTxid::from_str(&"07".repeat(32)).unwrap(),
            &HashMap::new(),
            AssetSchema::Bfa,
            true,
        ));
        assert_eq!(
            res.err(),
            Some(Error::Internal {
                details: s!("no operations DAG to check against the reject list")
            })
        );
    }

    // Walk the history of an operation with no shared cache.
    #[cfg(not(target_arch = "wasm32"))]
    fn history_rejected_unshared(
        ops_dag: &OpsDag,
        reject_opouts: &HashSet<Opout>,
        allow_opouts: &HashSet<Opout>,
        start: NodeIndex,
    ) -> bool {
        let mut stack = vec![start];
        let mut visited = HashSet::new();
        while let Some(node) = stack.pop() {
            if !visited.insert(node) {
                continue;
            }
            for (spent_opout, parent) in ops_dag.spent_opouts(node) {
                if allow_opouts.contains(&spent_opout) {
                    continue;
                }
                if reject_opouts.contains(&spent_opout) {
                    return true;
                }
                stack.push(parent);
            }
        }
        false
    }

    // Shared walks give the same answers as fresh walks on random DAGs.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn history_rejected_matches_unshared_walks() {
        // Xorshift, so a failure repeats.
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = |bound: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % bound
        };
        let op = |i: u64| {
            let mut id = [0u8; 32];
            id[..8].copy_from_slice(&i.to_le_bytes());
            OpId::from(id)
        };
        let (mut rejected_count, mut not_rejected_count) = (0, 0);
        for _ in 0..1000 {
            let op_count = 1 + next(40);
            let mut ops_dag = OpsDag::new();
            let mut reject = HashSet::new();
            let mut allow = HashSet::new();
            // Each operation spends opouts of earlier ones, so the DAG has no cycles.
            let density = 1 + next(4);
            for i in 0..op_count {
                ops_dag.register_op(op(i));
                for j in 0..i {
                    for no in 0..3 {
                        if next(3 * i + 1) >= density {
                            continue;
                        }
                        let input = Opout::new(op(j), AssignmentType::with(4000), no);
                        match next(10) {
                            0 => {
                                reject.insert(input);
                            }
                            1 => {
                                allow.insert(input);
                            }
                            2 if next(4) == 0 => {
                                reject.insert(input);
                                allow.insert(input);
                            }
                            _ => {}
                        }
                        ops_dag.connect_input(input, op(i));
                    }
                }
            }

            let mut starts: Vec<NodeIndex> = (0..op_count)
                .map(|i| ops_dag.op_node(&op(i)).unwrap())
                .collect();
            for i in (1..starts.len()).rev() {
                starts.swap(i, next(i as u64 + 1) as usize);
            }
            let mut rejected = HashMap::new();
            for start in starts {
                let expected = history_rejected_unshared(&ops_dag, &reject, &allow, start);
                assert_eq!(
                    history_rejected(&ops_dag, &reject, &allow, start, &mut rejected),
                    expected
                );
                if expected {
                    rejected_count += 1;
                } else {
                    not_rejected_count += 1;
                }
            }
        }
        // Both answers occur.
        assert!(rejected_count > 1000 && not_rejected_count > 1000);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn url_reject_list_parse() {
        use crate::api::evm::tests::{block_on, test_opout};
        use crate::wallet::offline::test_wallet::make_test_wallet;

        let mut server = mockito::Server::new();
        let body = format!(
            "  {0}\r\n\n  \n\t!{1} \nnot an opout\n# comment\n{2}\n!{2}\n!{3}\n{3}\n",
            test_opout(1),
            test_opout(2),
            test_opout(3),
            test_opout(4)
        );
        assert_eq!(parse_reject_list(&body).1, 2);
        let _mock = server.mock("GET", "/").with_body(body).create();
        let mut wallet = make_test_wallet();
        wallet.online_data = Some(OnlineData::for_test(&server.url()));
        let source = RejectListSource::Url(server.url());
        let (reject, allow) = block_on(wallet._get_reject_list_async(&source)).unwrap();
        assert_eq!(reject, HashSet::from([test_opout(1), test_opout(4)]));
        assert_eq!(allow, HashSet::from([test_opout(2), test_opout(3)]));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn reject_list_from_evm() {
        use crate::api::evm::tests::{test_entry, test_opout};

        let reject_list = |entries: &[(u8, bool)], finalized: usize| {
            let entries = entries.iter().map(|(b, r)| test_entry(*b, *r)).collect();
            super::reject_list_from_evm(&EvmRejectList { entries, finalized })
        };
        let decisions =
            |entries: &[(u8, bool)], finalized: usize| reject_list(entries, finalized).unwrap();
        let set = |bytes: &[u8]| bytes.iter().map(|b| test_opout(*b)).collect::<HashSet<_>>();

        // the latest finalized entry wins
        let (reject, allow) = decisions(&[(1, true), (2, false), (3, false), (3, true)], 4);
        assert_eq!(reject, set(&[1, 3]));
        assert_eq!(allow, set(&[2]));

        // a non-finalized reject counts at once
        let (reject, allow) = decisions(&[(2, false), (1, true), (2, true)], 1);
        assert_eq!(reject, set(&[1, 2]));
        assert!(allow.is_empty());

        // a non-finalized allow does not count
        let (reject, allow) = decisions(&[(1, true), (2, false), (1, false)], 1);
        assert_eq!(reject, set(&[1]));
        assert!(allow.is_empty());

        // a non-finalized reject counts even if a later non-finalized allow replaces it
        let entries = [(1, false), (1, true), (1, false), (2, true), (2, false)];
        let (reject, allow) = decisions(&entries, 1);
        assert_eq!(reject, set(&[1, 2]));
        assert!(allow.is_empty());

        // when all entries are finalized, the latest entry wins
        let (reject, allow) = decisions(&entries, 5);
        assert!(reject.is_empty());
        assert_eq!(allow, set(&[1, 2]));

        assert!(matches!(
            reject_list(&[(1, true)], 2),
            Err(Error::InvalidRejectList { .. })
        ));

        let err = super::reject_list_from_evm(&EvmRejectList {
            entries: vec![EvmRejectListEntry {
                opout: s!("not an opout"),
                reject: true,
            }],
            finalized: 1,
        })
        .unwrap_err();
        // the forms JS receives: the thrown message and the serialized refresh failure
        assert_eq!(
            err.to_string(),
            "Invalid reject list: invalid opout not an opout"
        );
        assert_eq!(
            serde_json::to_value(&err).unwrap(),
            serde_json::json!({"InvalidRejectList": {"details": "invalid opout not an opout"}})
        );
    }

    #[test]
    fn many_rights_on_utxo() {
        // a UTXO can receive more mint rights than an issuance can create (u8::MAX)
        let num_rights = u8::MAX as u64 + 2;
        let opid = OpId::from([0u8; 32]);
        let mut from_opouts = AssignmentsCollection::default();
        let mut from_allocations = AssignmentsCollection::default();
        for no in 0..num_rights {
            let opout = Opout::new(opid, OS_MINT, no as u16);
            from_opouts.add_opout_state(&opout, &AllocatedState::Void);
            Assignment::MintRight.add_to_assignments(&mut from_allocations);
        }
        assert_eq!(from_opouts.mint, num_rights);
        assert_eq!(from_allocations.mint, num_rights);

        let needed = AssignmentsCollection {
            mint: 1,
            ..Default::default()
        };
        assert!(from_opouts.enough(&needed));
        assert_eq!(from_opouts.change(&needed).mint, num_rights - 1);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn burn_refuses_invalid_input() {
        use crate::api::evm::tests::block_on;
        use crate::database::memory_db::{ActiveValue, DbAssetActMod};

        let mut wallet = crate::wallet::offline::test_wallet::make_test_wallet();
        wallet.wallet_data.supported_schemas =
            vec![AssetSchema::Nia, AssetSchema::Ifa, AssetSchema::Cfa];
        let url = "http://127.0.0.1:1";
        wallet.online_data = Some(OnlineData::for_test(url));
        let online = Online { id: 1 };
        for (id, schema) in [
            ("rgb:ifa", AssetSchema::Ifa),
            ("rgb:nia", AssetSchema::Nia),
            ("rgb:cfa", AssetSchema::Cfa),
        ] {
            wallet
                .database
                .set_asset(DbAssetActMod {
                    id: ActiveValue::Set(id.to_string()),
                    schema: ActiveValue::Set(schema),
                    ..Default::default()
                })
                .unwrap();
        }
        let cases: [(&str, u64, Option<String>, fn(&Error) -> bool); 5] = [
            ("rgb:ifa", 0, None, |e| *e == Error::NoBurnAmount),
            ("rgb:ifa", 10, Some(s!("zz")), |e| {
                matches!(e, Error::InvalidBurnReason { .. })
            }),
            ("rgb:unknown", 10, None, |e| {
                matches!(e, Error::AssetNotFound { .. })
            }),
            ("rgb:nia", 10, None, |e| {
                *e == Error::UnsupportedBurn {
                    asset_schema: AssetSchema::Nia,
                }
            }),
            ("rgb:cfa", 10, None, |e| {
                *e == Error::UnsupportedBurn {
                    asset_schema: AssetSchema::Cfa,
                }
            }),
        ];
        for (id, amount, reason, expected) in cases {
            let err = block_on(wallet.burn(online.clone(), id.to_string(), amount, reason, 1, 1))
                .unwrap_err();
            assert!(expected(&err), "{err:?}");
        }

        wallet.watch_only = true;
        assert!(matches!(
            block_on(wallet.burn(online, s!("rgb:ifa"), 10, None, 1, 1)),
            Err(Error::WatchOnly)
        ));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn one_step_calls_refuse_invalid_input() {
        use crate::api::evm::tests::block_on;
        use crate::database::memory_db::{ActiveValue, DbAssetActMod};

        // the send and inflate inputs fail before online is checked, if it is checked late
        fn all(wallet: &mut Wallet, online: &Online, addr: &str) -> Vec<Error> {
            let exp = now().unix_timestamp() as u64 + 3600;
            vec![
                block_on(wallet.create_utxos(online.clone(), true, false, None, None, 1, true))
                    .unwrap_err(),
                block_on(wallet.drain_to(online.clone(), addr.to_string(), 1)).unwrap_err(),
                block_on(wallet.send(online.clone(), HashMap::new(), false, 1, 1, exp, None))
                    .unwrap_err(),
                block_on(wallet.send_btc(online.clone(), addr.to_string(), 1000, 1, true))
                    .unwrap_err(),
                block_on(wallet.inflate(online.clone(), s!("rgb:unknown"), vec![1], 1, 1))
                    .unwrap_err(),
            ]
        }

        let mut wallet = crate::wallet::offline::test_wallet::make_test_wallet();
        wallet.wallet_data.supported_schemas =
            vec![AssetSchema::Nia, AssetSchema::Ifa, AssetSchema::Cfa];
        for (id, schema, supply) in [
            ("rgb:ifa", AssetSchema::Ifa, Some(s!("1000"))),
            ("rgb:nia", AssetSchema::Nia, None),
            ("rgb:cfa", AssetSchema::Cfa, None),
        ] {
            wallet
                .database
                .set_asset(DbAssetActMod {
                    id: ActiveValue::Set(id.to_string()),
                    schema: ActiveValue::Set(schema),
                    known_circulating_supply: ActiveValue::Set(supply),
                    ..Default::default()
                })
                .unwrap();
        }
        let addr = crate::wallet::offline::test_wallet::make_test_wallet()
            .get_address()
            .unwrap();
        let url = "http://127.0.0.1:1";
        let online = Online { id: 1 };

        assert!(wallet.online_data.is_none());
        for err in all(&mut wallet, &online, &addr) {
            assert_eq!(err, Error::Offline);
        }

        wallet.watch_only = true;
        for err in all(&mut wallet, &online, &addr) {
            assert_eq!(err, Error::WatchOnly);
        }
        wallet.watch_only = false;

        wallet.online_data = Some(OnlineData::for_test(url));
        let other = Online { id: 2 };
        for err in all(&mut wallet, &other, &addr) {
            assert_eq!(err, Error::CannotChangeOnline);
        }

        assert_eq!(
            block_on(wallet.create_utxos(online.clone(), true, false, None, None, 1, true))
                .unwrap_err(),
            Error::InsufficientBitcoins {
                needed: UTXO_SIZE as u64 * UTXO_NUM as u64 + 1000,
                available: 0,
            }
        );
        assert!(matches!(
            block_on(wallet.send_btc(online.clone(), addr, 1000, 1, true)),
            Err(Error::InsufficientBitcoins { .. })
        ));
        let exp = now().unix_timestamp() as u64 + 3600;
        assert_eq!(
            block_on(wallet.send(online.clone(), HashMap::new(), false, 1, 1, exp, None))
                .unwrap_err(),
            Error::InvalidRecipientMap
        );
        let cases: [(&str, Vec<u64>, fn(&Error) -> bool); 4] = [
            ("rgb:ifa", vec![], |e| *e == Error::NoInflationAmounts),
            ("rgb:unknown", vec![1], |e| {
                matches!(e, Error::AssetNotFound { .. })
            }),
            ("rgb:nia", vec![1], |e| {
                *e == Error::UnsupportedInflation {
                    asset_schema: AssetSchema::Nia,
                }
            }),
            ("rgb:cfa", vec![1], |e| {
                *e == Error::UnsupportedInflation {
                    asset_schema: AssetSchema::Cfa,
                }
            }),
        ];
        for (id, amounts, expected) in cases {
            let err = block_on(wallet.inflate(online.clone(), id.to_string(), amounts, 1, 1))
                .unwrap_err();
            assert!(expected(&err), "{err:?}");
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn mint_begin_refuses_invalid_input() {
        use crate::api::evm::tests::block_on;

        let (mut wallet, online) = order_wallet(&[
            ("rgb:bfa", AssetSchema::Bfa),
            ("rgb:nia", AssetSchema::Nia),
            ("rgb:cfa", AssetSchema::Cfa),
        ]);
        let endpoint = "rpc://127.0.0.1:3000/json-rpc";
        let cases: [(&str, Assignment, &str, u64, fn(&Error) -> bool); 5] = [
            ("rgb:nia", Assignment::Fungible(10), endpoint, 1, |e| {
                *e == Error::UnsupportedMint {
                    asset_schema: AssetSchema::Nia,
                }
            }),
            ("rgb:cfa", Assignment::Fungible(10), endpoint, 1, |e| {
                *e == Error::UnsupportedMint {
                    asset_schema: AssetSchema::Cfa,
                }
            }),
            ("rgb:bfa", Assignment::Fungible(0), endpoint, 0, |e| {
                matches!(e, Error::InvalidFeeRate { .. })
            }),
            (
                "rgb:bfa",
                Assignment::InflationRight(10),
                endpoint,
                1,
                |e| *e == Error::InvalidAssignment,
            ),
            (
                "rgb:bfa",
                Assignment::Fungible(10),
                "not an endpoint",
                0,
                |e| matches!(e, Error::InvalidFeeRate { .. }),
            ),
        ];
        for (id, assignment, sender_endpoint, fee_rate, expected) in cases {
            let recipient = recipient(assignment, &[endpoint]);
            let err = block_on(wallet.mint_begin(
                online.clone(),
                id.to_string(),
                recipient,
                1000,
                fee_rate,
                1,
                sender_endpoint.to_string(),
            ))
            .unwrap_err();
            assert!(expected(&err), "{err:?}");
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn recipient(assignment: Assignment, endpoints: &[&str]) -> Recipient {
        Recipient {
            recipient_id: s!("recipient"),
            witness_data: None,
            assignment,
            transport_endpoints: endpoints.iter().map(|e| e.to_string()).collect(),
            public_key: None,
            encryption: Encryption::Required,
            expiration_timestamp: None,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn order_wallet(assets: &[(&str, AssetSchema)]) -> (Wallet, Online) {
        use crate::database::memory_db::{ActiveValue, DbAssetActMod};

        let mut wallet = crate::wallet::offline::test_wallet::make_test_wallet();
        wallet.wallet_data.supported_schemas = vec![
            AssetSchema::Nia,
            AssetSchema::Ifa,
            AssetSchema::Bfa,
            AssetSchema::Cfa,
        ];
        let url = "http://127.0.0.1:1";
        wallet.online_data = Some(OnlineData::for_test(url));
        for (id, schema) in assets {
            wallet
                .database
                .set_asset(DbAssetActMod {
                    id: ActiveValue::Set(id.to_string()),
                    schema: ActiveValue::Set(*schema),
                    ..Default::default()
                })
                .unwrap();
        }
        let online = Online { id: 1 };
        (wallet, online)
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn calls_check_online_first() {
        use crate::api::evm::tests::block_on;

        let endpoint = "rpc://127.0.0.1:3000/json-rpc";
        let exp = now().unix_timestamp() as u64 + 100_000;
        let unknown = s!("rgb:unknown");
        let (mut wallet, _) = order_wallet(&[]);
        let wrong = Online { id: 2 };
        let addr = wallet.get_address().unwrap();
        let bad = s!("bad");
        let sync = SyncOptions {
            keychain: SyncKeychain::Colored,
            strategy: SyncStrategy::FastSync,
        };
        let errors = [
            block_on(wallet.blind_receive(
                Some(wrong.clone()),
                None,
                Assignment::Any,
                ReceiveAmountPolicy::Whatever,
                exp,
                vec![s!("")],
                1,
                None,
                None,
            ))
            .unwrap_err(),
            block_on(wallet.witness_receive(
                Some(wrong.clone()),
                None,
                Assignment::Any,
                ReceiveAmountPolicy::Whatever,
                exp,
                vec![s!("")],
                1,
                None,
                None,
                None,
            ))
            .unwrap_err(),
            block_on(wallet.witness_receive(
                Some(wrong.clone()),
                None,
                Assignment::Any,
                ReceiveAmountPolicy::Whatever,
                exp,
                vec![],
                1,
                None,
                None,
                None,
            ))
            .unwrap_err(),
            block_on(wallet.provide_out_of_band_ack(wrong.clone(), s!("rid"))).unwrap_err(),
            block_on(wallet.provide_out_of_band_consignment(wrong.clone(), &[], vec![]))
                .unwrap_err(),
            block_on(wallet.send_end(wrong.clone(), s!("bad"))).unwrap_err(),
            block_on(wallet.inflate_end(wrong.clone(), s!("bad"))).unwrap_err(),
            block_on(wallet.send_begin(
                wrong.clone(),
                HashMap::new(),
                false,
                1,
                1,
                exp,
                Some(endpoint.to_string()),
                None,
                false,
            ))
            .unwrap_err(),
            block_on(wallet.inflate_begin(wrong.clone(), unknown.clone(), vec![1], 1, 1, false))
                .unwrap_err(),
            block_on(wallet.refresh(wrong.clone(), Some(unknown.clone()), vec![], true))
                .unwrap_err(),
            block_on(wallet.mint_begin(
                wrong.clone(),
                unknown.clone(),
                recipient(Assignment::Fungible(0), &[endpoint]),
                1000,
                0,
                1,
                endpoint.to_string(),
            ))
            .unwrap_err(),
            block_on(wallet.burn(wrong.clone(), unknown.clone(), 1, None, 1, 1)).unwrap_err(),
            block_on(wallet.burn_begin(wrong.clone(), unknown.clone(), 1, None, 1, 1, false))
                .unwrap_err(),
            block_on(wallet.burn_end(wrong.clone(), bad.clone())).unwrap_err(),
            block_on(wallet.link(wrong.clone(), unknown.clone(), unknown.clone(), 1, 1, false))
                .unwrap_err(),
            block_on(wallet.link_begin(
                wrong.clone(),
                unknown.clone(),
                unknown.clone(),
                1,
                1,
                false,
                false,
            ))
            .unwrap_err(),
            block_on(wallet.link_end(wrong.clone(), bad.clone())).unwrap_err(),
            block_on(wallet.drain_to_begin(wrong.clone(), addr.clone(), 1, false)).unwrap_err(),
            block_on(wallet.drain_to_end(wrong.clone(), bad.clone())).unwrap_err(),
            block_on(wallet.create_utxos_begin(
                wrong.clone(),
                true,
                false,
                None,
                None,
                1,
                true,
                false,
            ))
            .unwrap_err(),
            block_on(wallet.create_utxos_end(wrong.clone(), bad.clone())).unwrap_err(),
            block_on(wallet.send_btc_begin(wrong.clone(), addr, 1000, 1, true, false)).unwrap_err(),
            block_on(wallet.send_btc_end(wrong.clone(), bad.clone())).unwrap_err(),
            block_on(wallet.mint_end(wrong.clone(), bad)).unwrap_err(),
            block_on(wallet.sync(wrong.clone(), sync)).unwrap_err(),
            block_on(wallet.fail_transfers(wrong.clone(), None, false, true)).unwrap_err(),
            block_on(wallet.get_btc_balance(Some(wrong.clone()), false)).unwrap_err(),
            block_on(wallet.list_transactions(Some(wrong.clone()), false)).unwrap_err(),
            block_on(wallet.list_unspents(Some(wrong), false, false)).unwrap_err(),
        ];
        for err in errors {
            assert_eq!(err, Error::CannotChangeOnline);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn send_begin_checks_recipient_endpoints() {
        use crate::api::evm::tests::block_on;

        let endpoint = "rpc://127.0.0.1:3000/json-rpc";
        let exp = now().unix_timestamp() as u64 + 100_000;
        let (mut wallet, online) = order_wallet(&[("rgb:ifa", AssetSchema::Ifa)]);
        let mut send =
            |recipients: &[(&str, &[&str])], donation, fee_rate, sender: Option<&str>| {
                let mut map: HashMap<String, Vec<Recipient>> = HashMap::new();
                for (asset_id, endpoints) in recipients {
                    map.entry(asset_id.to_string())
                        .or_default()
                        .push(recipient(Assignment::Fungible(1), endpoints));
                }
                block_on(wallet.send_begin(
                    online.clone(),
                    map,
                    donation,
                    fee_rate,
                    1,
                    exp,
                    sender.map(|e| e.to_string()),
                    None,
                    false,
                ))
                .unwrap_err()
            };
        let proxy: (&str, &[&str]) = ("rgb:ifa", &[endpoint]);
        let oob: (&str, &[&str]) = ("rgb:ifa", &[]);
        let err = send(&[proxy], false, 0, None);
        assert!(matches!(err, Error::InvalidFeeRate { .. }), "{err:?}");
        let err = send(&[("rgb:unknown", &[endpoint])], false, 1, None);
        assert!(matches!(err, Error::AssetNotFound { .. }), "{err:?}");
        assert_eq!(
            send(&[proxy], false, 1, None),
            Error::InvalidTransportEndpoint {
                details: s!("missing sender transport endpoint")
            }
        );
        // a recipient with no endpoint needs no sender endpoint
        let err = send(&[oob], false, 1, None);
        assert!(matches!(err, Error::InvalidRecipientID), "{err:?}");
        // send_begin checks a given sender endpoint before the fee rate
        let err = send(&[proxy], false, 0, Some("not an endpoint"));
        assert!(
            matches!(err, Error::InvalidTransportEndpoint { .. }),
            "{err:?}"
        );
        let mixed = Error::InvalidTransportEndpoints {
            details: s!("proxy and out-of-band recipients cannot be mixed in the same transfer"),
        };
        // a mix in one asset fails before the fee rate check
        assert_eq!(send(&[proxy, oob], false, 0, Some(endpoint)), mixed);
        // a mix across assets fails before the asset check
        let other: (&str, &[&str]) = ("rgb:unknown", &[]);
        assert_eq!(send(&[proxy, other], false, 1, Some(endpoint)), mixed);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn mint_begin_checks_in_rgb_lib_order() {
        use crate::api::evm::tests::block_on;

        let endpoint = "rpc://127.0.0.1:3000/json-rpc";
        // a wallet with a BFA asset that has `mint_rights` mint rights
        let minter = |mint_rights| {
            let mut wallet = crate::wallet::offline::export_contract_tests::exporting_wallet();
            wallet.online_data = Some(OnlineData::for_test("http://127.0.0.1:1"));
            let online = Online { id: 1 };
            let asset = wallet
                .issue_asset_bfa(
                    Some(s!("BFA")),
                    s!("Bfa"),
                    0,
                    mint_rights,
                    31337,
                    s!("0x00000000000000000000000000000000000000b1"),
                    None,
                    false,
                    None,
                    false,
                )
                .unwrap();
            (wallet, online, asset.asset_id)
        };
        let mint = |mint_rights, endpoints: &[&str]| {
            let (mut wallet, online, asset_id) = minter(mint_rights);
            block_on(wallet.mint_begin(
                online,
                asset_id,
                recipient(Assignment::Fungible(0), endpoints),
                1000,
                1,
                1,
                endpoint.to_string(),
            ))
            .unwrap_err()
        };
        assert_eq!(
            mint(2, &[]),
            Error::InvalidTransportEndpoints {
                details: s!("no valid transport endpoints")
            }
        );
        assert_eq!(mint(2, &[endpoint]), Error::InvalidAmountZero);
        assert_eq!(mint(1, &[]), Error::LastMintRight);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn issue_bfa_checks_address_before_name() {
        let (wallet, _) = order_wallet(&[]);
        // the name and the precision are both invalid
        let issue = |address: &str| {
            wallet
                .issue_asset_bfa(
                    Some(s!("BFA")),
                    s!(""),
                    19,
                    1,
                    31337,
                    address.to_string(),
                    None,
                    false,
                    None,
                    false,
                )
                .unwrap_err()
        };
        for address in ["0x12", "0x000000000000000000000000000000000000000g"] {
            assert_eq!(
                issue(address),
                Error::InvalidEvmContractAddress {
                    details: s!("address must be 20 hex-encoded bytes")
                }
            );
        }
        let err = issue("0x00000000000000000000000000000000000000b1");
        assert!(matches!(err, Error::InvalidName { .. }), "{err:?}");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn go_online_refuses_node_without_mint_support() {
        use crate::api::evm::tests::{block_on, mock_finalized_block, mock_rpc};

        // the node serves the chain and the finalized block, but not the state at it
        let mut server = mockito::Server::new();
        let _mocks = [
            mock_rpc(
                &mut server,
                r#"{"method":"eth_chainId"}"#,
                r#""result":"0x7a69""#,
            ),
            mock_finalized_block(&mut server, 0x10),
            mock_rpc(
                &mut server,
                r#"{"method":"eth_call","params":[{"data":"0x"},"0x10"]}"#,
                r#""error":{"code":-32000,"message":"missing trie node"}"#,
            ),
        ];
        let mut wallet = crate::wallet::offline::test_wallet::make_test_wallet();
        wallet.wallet_data.supported_schemas = vec![AssetSchema::Nia, AssetSchema::Bfa];
        let url = fake_esplora(|_: &str| ("200 OK", GENESIS_HASH.to_vec()));
        let result = block_on(wallet.go_online(OnlineOptions {
            indexer_config: IndexerConfig::Esplora { url },
            skip_consistency_check: false,
            failed_witness_receive_grace_secs: 604_800,
            proxy_auth_keys: HashMap::new(),
            evm_chains: HashMap::from([(
                31337,
                EvmChain {
                    rpc_url: server.url(),
                    min_mint_lock_blocks: 2,
                    max_mint_lock_blocks: 10,
                },
            )]),
            vanilla_sync_lookback: 20,
        }));
        assert!(
            matches!(result, Err(Error::InvalidEvmRpcUrl { ref details })
                if details.starts_with("cannot read the state")
                    && details.ends_with("missing trie node")),
            "{result:?}"
        );
        assert!(wallet.online_data.is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn check_burn_reason_wants_32_hex_bytes() {
        let wallet = crate::wallet::offline::test_wallet::make_test_wallet();
        let reason = "ab".repeat(32);
        assert_eq!(
            wallet
                .check_burn_reason(reason.clone())
                .unwrap()
                .to_string(),
            reason
        );
        assert!(matches!(
            wallet.check_burn_reason(s!("zz")),
            Err(Error::InvalidBurnReason { details }) if details.starts_with("not a hex string")
        ));
        for len in [31, 33] {
            assert!(matches!(
                wallet.check_burn_reason("ab".repeat(len)),
                Err(Error::InvalidBurnReason { details })
                    if details == format!("expected 32 bytes, got {len}")
            ));
        }
    }

    #[test]
    fn online_options_read_evm_chains() {
        let options = |urls: &str| {
            serde_json::from_str::<OnlineOptions>(&format!(
                r#"{{"indexer_config":{{"Esplora":{{"url":"u"}}}},"skip_consistency_check":true,
                "failed_witness_receive_grace_secs":604800,"proxy_auth_keys":{{}},"vanilla_sync_lookback":20{urls}}}"#
            ))
        };
        let chain =
            r#"{"rpc_url":"http://evm","min_mint_lock_blocks":2,"max_mint_lock_blocks":10}"#;
        assert_eq!(
            options(&format!(r#","evm_chains":{{"31337":{chain}}}"#))
                .unwrap()
                .evm_chains,
            HashMap::from([(
                31337,
                EvmChain {
                    rpc_url: s!("http://evm"),
                    min_mint_lock_blocks: 2,
                    max_mint_lock_blocks: 10,
                }
            )])
        );
        let e = options("").unwrap_err().to_string();
        assert!(e.contains("missing field `evm_chains`"), "{e}");
        assert!(options(&format!(r#","evm_chains":{{"mainnet":{chain}}}"#)).is_err());
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod save_new_asset_tests {
    use super::*;
    use crate::block_on;
    use crate::wallet::offline::test_wallet::make_test_wallet;

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn save_new_asset_refuses_bad_input() {
        let url = "http://127.0.0.1:1";
        let mut wallet = make_test_wallet();
        let online = Online { id: 1 };
        let txid = "00".repeat(32);
        let save = |w: &Wallet, txid: &str| {
            let consignment = RgbTransfer::load(
                &include_bytes!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/tests/fixtures/inspection/send.rgbc"
                ))[..],
            )
            .unwrap();
            block_on(w.save_new_asset(online.clone(), consignment, txid.to_string()))
        };

        assert!(matches!(save(&wallet, &txid), Err(Error::Offline)));
        wallet.online_data = Some(OnlineData::for_test(url));
        assert!(matches!(save(&wallet, "zz"), Err(Error::InvalidTxid)));
        assert!(wallet.rgb_contract_ids().unwrap().is_empty());
    }

    #[test]
    fn rust_only_calls_check_online_and_txid() {
        let mut wallet = make_test_wallet();
        let online = Online { id: 1 };
        let txid = "00".repeat(32);
        let res = block_on(wallet.get_tx_height(online.clone(), txid.clone()));
        assert!(matches!(res, Err(Error::Offline)));
        let res = block_on(wallet.update_witnesses(online.clone(), 0, vec![]));
        assert!(matches!(res, Err(Error::Offline)));
        let res = block_on(wallet.send_end_db_update_only(online.clone(), s!("")));
        assert!(matches!(res, Err(Error::Offline)));
        let accept = |w: &mut Wallet, bytes: &[u8], txid: &str| {
            block_on(w.accept_transfer_consignment(online.clone(), bytes, txid.to_string(), 0, 0))
        };
        let res = accept(&mut wallet, b"anyConsignment", &txid);
        assert!(matches!(res, Err(Error::Offline)));
        wallet.online_data = Some(OnlineData::for_test("http://127.0.0.1:1"));
        let res = accept(&mut wallet, b"anyConsignment", "invalidTxid");
        assert!(matches!(res, Err(Error::InvalidTxid)));
        let res = accept(&mut wallet, b"not a consignment", &txid);
        assert!(matches!(res, Err(Error::InvalidConsignment)));
        let fixture = |name: &str| {
            std::fs::read(format!(
                "{}/tests/fixtures/inspection/{name}",
                env!("CARGO_MANIFEST_DIR")
            ))
            .unwrap()
        };
        let res = accept(&mut wallet, &fixture("mint.rgbc"), &txid);
        assert!(matches!(
            res,
            Err(Error::UnsupportedSchema {
                asset_schema: AssetSchema::Bfa
            })
        ));
        let mut tampered = RgbTransfer::load(&fixture("send.rgbc")[..]).unwrap();
        let witness_id = tampered.bundles.iter().next().unwrap().witness_id();
        assert!(
            tampered.modify_bundle(witness_id, crate::no_wallet::inspection::tests::bump_nonce)
        );
        let mut bytes = vec![];
        tampered.save(&mut bytes).unwrap();
        let res = accept(&mut wallet, &bytes, &witness_id.to_string());
        assert!(matches!(res, Err(Error::InvalidConsignment)), "{res:?}");
        assert!(wallet.rgb_contract_ids().unwrap().is_empty());
        let res = block_on(wallet.get_tx_height(online, s!("invalidTxid")));
        assert!(matches!(res, Err(Error::InvalidTxid)));
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod witness_resolution_tests {
    use super::send_end_tests::setup_at;
    use super::*;
    use crate::block_on;
    use crate::no_wallet::validation::tests::{
        Chain, REGTEST, esplora, hits, send, with_proof, witnesses,
    };

    fn config() -> ValidationConfig {
        ValidationConfig {
            chain_net: ChainNet::BitcoinRegtest,
            ..Default::default()
        }
    }

    fn validate(w: &Wallet, c: &RgbTransfer, own: RgbTxid) -> Result<(), Error> {
        block_on(w._validate_consignment(c, own, &config())).map(|_| ())
    }

    fn check_received(w: &Wallet, c: &RgbTransfer, own: RgbTxid) -> Result<bool, Error> {
        let schema: AssetSchema = c.schema_id().try_into().unwrap();
        let pending = c
            .clone()
            .validate_deterministic(&schema.schema_rules(), &config())
            .unwrap();
        block_on(w._check_received_consignment(pending, c, own, &HashMap::new(), schema, false))
            .map(|r| r.is_some())
    }

    #[test]
    fn validation_skips_the_own_witness() {
        let (terminal, history) = witnesses();
        let (indexer, h) = esplora(
            vec![(terminal, Chain::Fails), (history, Chain::Mined(100))],
            vec![],
            REGTEST,
        );
        let (w, _) = setup_at(indexer.url());
        let r1 = validate(&w, &send(), terminal);
        let r2 = check_received(&w, &send(), terminal);
        assert_eq!(hits(&h, terminal), 0);
        assert_eq!(r1, Ok(()));
        assert_eq!(r2, Ok(true));
    }

    #[test]
    fn validation_failed_lookup_does_not_stop_the_others() {
        let ids: Vec<RgbTxid> = send()
            .bundled_witnesses()
            .map(|bw| bw.witness_id())
            .collect();
        assert_eq!(ids.len(), 2);
        let (first, second) = (ids[0], ids[1]);
        let (indexer, h) = esplora(
            vec![(first, Chain::Fails), (second, Chain::Mined(100))],
            vec![],
            REGTEST,
        );
        let (w, online) = setup_at(indexer.url());
        // no witness of the consignment is offchain
        let zeros = "00".repeat(32);
        let res = block_on(w.save_new_asset(online, send(), zeros));
        assert!(hits(&h, second) > 0);
        assert!(
            matches!(&res, Err(Error::Network { details })
                if details.contains(&first.to_string()) && details.contains("status: 400")),
            "{res:?}"
        );
    }

    #[test]
    fn validation_reports_a_failed_header_lookup() {
        let (terminal, history) = witnesses();
        let (bytes, _) = with_proof(7, history);
        let c = RgbTransfer::load(&bytes[..]).unwrap();
        let (indexer, h) = esplora(
            vec![(terminal, Chain::Mined(110)), (history, Chain::Mined(100))],
            vec![(7, None)],
            REGTEST,
        );
        let (w, _) = setup_at(indexer.url());
        let r1 = validate(&w, &c, terminal);
        let r2 = check_received(&w, &c, terminal).map(|_| ());
        assert_eq!(hits(&h, history), 0);
        for res in [r1, r2] {
            assert!(
                matches!(&res, Err(Error::Network { details })
                    if details.contains("TXID: None") && details.contains("status: 400")),
                "{res:?}"
            );
        }
    }

    #[test]
    fn validation_height_zero_is_invalid_data() {
        let (terminal, history) = witnesses();
        let (indexer, _) = esplora(
            vec![(terminal, Chain::Mined(110)), (history, Chain::Mined(0))],
            vec![],
            REGTEST,
        );
        let (w, _) = setup_at(indexer.url());
        assert_eq!(
            validate(&w, &send(), terminal),
            Err(Error::Network {
                details: WitnessResolverError::InvalidResolverData.to_string()
            })
        );
    }

    #[test]
    fn update_witnesses_height_zero_is_invalid_data() {
        let (_, history) = witnesses();
        let (indexer, _) = esplora(vec![(history, Chain::Mined(0))], vec![], REGTEST);
        let (w, online) = setup_at(indexer.url());
        w.rgb_runtime()
            .unwrap()
            .upsert_witness(history, WitnessOrd::Tentative)
            .unwrap();
        let res = block_on(w.update_witnesses(online, 0, vec![])).unwrap();
        assert_eq!(res.succeeded, 0);
        assert_eq!(res.failed.keys().collect::<Vec<_>>(), vec![&history]);
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod recipient_checks_tests {
    use super::*;
    use crate::no_wallet::recipient_id_from_script_buf;
    use crate::wallet::offline::test_wallet::make_test_wallet;

    fn valid_recipient(wallet: &mut Wallet, endpoint: String, now_ts: i64) -> Recipient {
        let script = wallet
            .bdk_wallet
            .reveal_next_address(KeychainKind::External)
            .address
            .script_pubkey();
        Recipient {
            recipient_id: recipient_id_from_script_buf(script, BitcoinNetwork::Regtest),
            witness_data: Some(WitnessData {
                amount_sat: 1000,
                blinding: None,
            }),
            assignment: Assignment::Fungible(10),
            transport_endpoints: vec![endpoint],
            public_key: Some(hex::encode(
                crate::encryption::ed25519_from_seed(&[8; 32])
                    .verifying_key()
                    .to_bytes(),
            )),
            encryption: Encryption::Required,
            expiration_timestamp: Some((now_ts + 3600) as u64),
        }
    }

    fn parse(wallet: &Wallet, r: &Recipient, now_ts: i64) -> Result<LocalRecipient, Error> {
        wallet._parse_recipient(
            r,
            AssetSchema::Nia,
            wallet.bitcoin_network().into(),
            &crate::encryption::gen_ed25519(),
            now_ts,
            &mut vec![],
            &mut 1,
            false,
        )
    }

    #[test]
    fn parse_recipient_bounds_invoice_expiration() {
        let now_ts = now().unix_timestamp();
        let mut wallet = make_test_wallet();
        let mut r = valid_recipient(&mut wallet, s!("rpc://127.0.0.1:1/json-rpc"), now_ts);

        r.expiration_timestamp = Some((now_ts + i64::from(MAX_EXPIRATION_SECS)) as u64);
        assert!(parse(&wallet, &r, now_ts).is_ok());
        r.expiration_timestamp = Some((now_ts + i64::from(MAX_EXPIRATION_SECS) + 1) as u64);
        assert!(matches!(
            parse(&wallet, &r, now_ts),
            Err(Error::InvalidExpiration)
        ));
    }

    #[test]
    fn parse_recipient_checks_schema_first() {
        use Assignment::*;
        let now_ts = now().unix_timestamp();
        let mut wallet = make_test_wallet();
        let mut r = valid_recipient(&mut wallet, s!("rpc://127.0.0.1:1/json-rpc"), now_ts);
        for (schema, assignment, expected) in [
            (
                AssetSchema::Uda,
                Fungible(0),
                Some(Error::InvalidAssignment),
            ),
            (
                AssetSchema::Uda,
                Fungible(1),
                Some(Error::InvalidAssignment),
            ),
            (
                AssetSchema::Uda,
                InflationRight(1),
                Some(Error::InvalidAssignment),
            ),
            (AssetSchema::Uda, LinkRight, Some(Error::InvalidAssignment)),
            (AssetSchema::Uda, MintRight, Some(Error::InvalidAssignment)),
            (AssetSchema::Uda, NonFungible, None),
            (
                AssetSchema::Cfa,
                Fungible(0),
                Some(Error::InvalidAmountZero),
            ),
            (AssetSchema::Cfa, Fungible(1), None),
            (
                AssetSchema::Cfa,
                NonFungible,
                Some(Error::InvalidAssignment),
            ),
            (
                AssetSchema::Cfa,
                InflationRight(1),
                Some(Error::InvalidAssignment),
            ),
            (
                AssetSchema::Cfa,
                InflationRight(0),
                Some(Error::InvalidAssignment),
            ),
            (
                AssetSchema::Ifa,
                InflationRight(0),
                Some(Error::InvalidAmountZero),
            ),
            (
                AssetSchema::Nia,
                NonFungible,
                Some(Error::InvalidAssignment),
            ),
        ] {
            r.assignment = assignment;
            let result = wallet._parse_recipient(
                &r,
                schema,
                wallet.bitcoin_network().into(),
                &crate::encryption::gen_ed25519(),
                now_ts,
                &mut vec![],
                &mut 1,
                false,
            );
            assert_eq!(result.err(), expected, "{schema:?} {:?}", r.assignment);
        }
    }

    #[test]
    fn parse_recipient_checks_in_order() {
        let now_ts = now().unix_timestamp();
        let mut wallet = make_test_wallet();
        let valid = valid_recipient(&mut wallet, s!("rpc://127.0.0.1:1/json-rpc"), now_ts);
        let too_many = vec![valid.transport_endpoints[0].clone(); MAX_TRANSPORT_ENDPOINTS + 1];
        let script = XChainNet::<Beneficiary>::from_str(&valid.recipient_id)
            .unwrap()
            .into_inner();
        let Beneficiary::WitnessVout(pay_2_vout, _) = script else {
            panic!("witness recipient expected");
        };
        let mainnet_id =
            recipient_id_from_script_buf(pay_2_vout.to_script(), BitcoinNetwork::Mainnet);
        let with = |f: &dyn Fn(&mut Recipient)| {
            let mut r = valid.clone();
            f(&mut r);
            parse(&wallet, &r, now_ts)
        };

        let result = with(&|r| {
            r.assignment = Assignment::NonFungible;
            r.transport_endpoints = too_many.clone();
        });
        assert!(
            matches!(result, Err(Error::InvalidAssignment)),
            "{result:?}"
        );
        let result = with(&|r| {
            r.recipient_id = s!("invalid");
            r.transport_endpoints = vec![s!("not an endpoint")];
        });
        assert!(
            matches!(result, Err(Error::InvalidRecipientID)),
            "{result:?}"
        );
        let result = with(&|r| {
            r.recipient_id = mainnet_id.clone();
            r.transport_endpoints = too_many.clone();
        });
        assert!(
            matches!(result, Err(Error::InvalidRecipientNetwork)),
            "{result:?}"
        );
        let result = with(&|r| r.transport_endpoints.push(s!("rpc://127.0.0.1:2/json-rpc")));
        assert!(
            matches!(result, Err(Error::InvalidTransportEndpoints { ref details })
                if details == "library supports at max 1 transport endpoints"),
            "{result:?}"
        );
    }

    #[test]
    fn received_matches_requested_follows_the_policy() {
        use ReceiveAmountPolicy::*;
        let check = received_matches_requested;

        // Each row is the received amount and the result for Whatever, Exact and AtLeast.
        for (amount, whatever, exact, at_least) in [
            (65, true, false, false),
            (66, true, true, true),
            (67, true, false, true),
        ] {
            for assignment in [
                Assignment::Fungible as fn(u64) -> Assignment,
                Assignment::InflationRight,
            ] {
                let (requested, received) = (assignment(66), assignment(amount));
                assert_eq!(check(&requested, Whatever, &received), whatever);
                assert_eq!(check(&requested, Exact, &received), exact);
                assert_eq!(check(&requested, AtLeast, &received), at_least);
            }
        }

        for policy in [Whatever, Exact, AtLeast] {
            // No requested amount accepts any amount.
            let any_amount = Assignment::Fungible(0);
            assert!(check(&any_amount, policy, &Assignment::Fungible(1)));

            // Another type does not match, whatever the amount.
            for (requested, received) in [
                (Assignment::Fungible(66), Assignment::InflationRight(66)),
                (Assignment::Fungible(66), Assignment::NonFungible),
                (Assignment::InflationRight(5), Assignment::Fungible(5)),
                (Assignment::NonFungible, Assignment::Fungible(1)),
            ] {
                assert!(!check(&requested, policy, &received), "{policy:?}");
            }
        }

        // The same type with no amount matches.
        let nft = Assignment::NonFungible;
        assert!(check(&nft, Whatever, &nft));
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod fee_estimation_tests {
    use super::*;
    use crate::block_on;

    fn estimate(status: usize, body: &str, blocks: u16) -> Result<f64, Error> {
        let mut server = mockito::Server::new();
        let _m = server
            .mock("GET", "/fee-estimates")
            .with_status(status)
            .with_body(body)
            .create();
        let indexer = crate::utils::esplora_indexer(&server.url()).unwrap();
        block_on(indexer.fee_estimation(blocks))
    }

    #[test]
    fn fee_estimation_cases() {
        let close = |res: Result<f64, Error>, expected: f64| {
            assert!((res.unwrap() - expected).abs() < 1e-9);
        };
        let no_keys = Error::Internal {
            details: s!("esplora map doesn't contain the expected keys"),
        };
        assert_eq!(estimate(200, "{}", 6), Err(Error::CannotEstimateFees));
        close(estimate(200, r#"{"6":7.5}"#, 6), 7.5);
        close(estimate(200, r#"{"1":10,"10":2}"#, 6), 50.0 / 9.0);
        close(estimate(200, r#"{"1":10,"10":2}"#, 2), 82.0 / 9.0);
        close(estimate(200, r#"{"1":10,"10":2}"#, 9), 26.0 / 9.0);
        close(estimate(200, r#"{"1":2,"10":10}"#, 6), 58.0 / 9.0);
        assert_eq!(estimate(200, r#"{"1":10,"3":5}"#, 6), Err(no_keys.clone()));
        assert_eq!(estimate(200, r#"{"3":5,"10":2}"#, 1), Err(no_keys));
        let err = estimate(500, "", 6).unwrap_err();
        assert!(matches!(err, Error::Indexer { .. }), "{err:?}");
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod sync_options_tests {
    use super::abort_tests::scan_route;
    use super::*;
    use crate::wallet::offline::test_wallet::{make_test_wallet, sign_tx};

    // Make the wallet know an unconfirmed TX that spends `prev` and pays `spk`.
    fn pay(wallet: &mut Wallet, spk: ScriptBuf, prev: OutPoint) -> Txid {
        let tx = BdkTransaction {
            version: bdk_wallet::bitcoin::transaction::Version::TWO,
            lock_time: bdk_wallet::bitcoin::absolute::LockTime::ZERO,
            input: vec![bdk_wallet::bitcoin::TxIn {
                previous_output: prev,
                ..Default::default()
            }],
            output: vec![TxOut {
                value: BdkAmount::from_sat(10_000),
                script_pubkey: spk,
            }],
        };
        let txid = tx.compute_txid();
        let tx = sign_tx(wallet, tx);
        wallet.bdk_wallet.apply_unconfirmed_txs([(tx, 1)]);
        txid
    }

    fn spk(wallet: &Wallet, keychain: KeychainKind, index: u32) -> ScriptBuf {
        wallet
            .bdk_wallet
            .peek_address(keychain, index)
            .address
            .script_pubkey()
    }

    fn foreign_outpoint() -> OutPoint {
        OutPoint::new(Txid::from_str(&"11".repeat(32)).unwrap(), 0)
    }

    #[test]
    fn fast_sync_vanilla_spks_takes_lookback_tail() {
        let mut wallet = make_test_wallet();
        let _ = wallet
            .bdk_wallet
            .reveal_addresses_to(KeychainKind::Internal, 9)
            .count();
        let range = |wallet: &Wallet, from: u32| -> HashSet<ScriptBuf> {
            (from..=9)
                .map(|i| spk(wallet, KeychainKind::Internal, i))
                .collect()
        };
        assert_eq!(wallet.fast_sync_vanilla_spks(3), range(&wallet, 6));
        assert_eq!(wallet.fast_sync_vanilla_spks(0), range(&wallet, 9));
        assert_eq!(wallet.fast_sync_vanilla_spks(20), range(&wallet, 0));

        let used = spk(&wallet, KeychainKind::Internal, 4);
        pay(&mut wallet, used, foreign_outpoint());
        assert_eq!(wallet.fast_sync_vanilla_spks(2), range(&wallet, 2));
    }

    // A pays colored script 0 and B spends it. C pays vanilla script 0 and D spends it.
    fn spend_colored_and_vanilla(wallet: &mut Wallet) -> Txid {
        let colored = spk(wallet, KeychainKind::External, 0);
        let vanilla = spk(wallet, KeychainKind::Internal, 0);
        let a = pay(wallet, colored, foreign_outpoint());
        pay(wallet, ScriptBuf::new(), OutPoint::new(a, 0));
        let c = pay(
            wallet,
            vanilla,
            OutPoint::new(Txid::from_str(&"22".repeat(32)).unwrap(), 0),
        );
        pay(wallet, ScriptBuf::new(), OutPoint::new(c, 0));
        a
    }

    #[test]
    fn include_spent_registers_spent_colored_outputs() {
        let mut wallet = make_test_wallet();
        let _ = wallet
            .bdk_wallet
            .reveal_addresses_to(KeychainKind::External, 0)
            .count();
        let _ = wallet
            .bdk_wallet
            .reveal_addresses_to(KeychainKind::Internal, 0)
            .count();
        let a = spend_colored_and_vanilla(&mut wallet);
        let outpoint = Outpoint {
            txid: a.to_string(),
            vout: 0,
        };
        // the first sync records this TXO unspent, then a transaction spends it
        let _ = wallet
            .bdk_wallet
            .reveal_addresses_to(KeychainKind::External, 1)
            .count();
        let colored = spk(&wallet, KeychainKind::External, 1);
        let foreign = OutPoint::new(Txid::from_str(&"33".repeat(32)).unwrap(), 0);
        let known_txid = pay(&mut wallet, colored, foreign);
        let known = Outpoint {
            txid: known_txid.to_string(),
            vout: 0,
        };
        wallet
            .update_db_colored_txos_from_bdk(false, &HashMap::new())
            .unwrap();
        assert!(wallet.database.get_txo(&outpoint).unwrap().is_none());
        assert!(!wallet.database.get_txo(&known).unwrap().unwrap().spent);
        pay(&mut wallet, ScriptBuf::new(), OutPoint::new(known_txid, 0));
        wallet
            .update_db_colored_txos_from_bdk(true, &HashMap::new())
            .unwrap();
        assert!(wallet.database.get_txo(&outpoint).unwrap().unwrap().spent);
        // a sync does not update the spent flag of a known TXO
        assert!(!wallet.database.get_txo(&known).unwrap().unwrap().spent);
    }

    #[test]
    fn save_transfers_syncs_an_unknown_input() {
        let mut wallet = make_test_wallet();
        let _ = wallet
            .bdk_wallet
            .reveal_addresses_to(KeychainKind::External, 0)
            .count();
        let _ = wallet
            .bdk_wallet
            .reveal_addresses_to(KeychainKind::Internal, 0)
            .count();
        let a = spend_colored_and_vanilla(&mut wallet);
        let unknown = BdkOutPoint::new(a, 0);
        // save a send that moves an allocation of the unknown TXO to its BTC change, return the
        // TXOs it colors
        let save = |wallet: &mut Wallet| {
            let moved = (Assignment::Fungible(1), ChangeDestination::BtcChange);
            let extra = HashMap::from([(s!("asset"), HashMap::from([(unknown, vec![moved])]))]);
            let seen = wallet.database.iter_colorings().unwrap().len();
            block_on(wallet._save_transfers(
                s!("t"),
                &BTreeMap::new(),
                extra,
                Some(BtcChange {
                    vout: 1,
                    amount: 1000,
                }),
                TransferStatus::Initiated,
                1,
                None,
                now().unix_timestamp(),
                None,
                None,
                None,
                &HashMap::new(),
                &[],
            ))
            .map(|_| {
                let colorings = wallet.database.iter_colorings().unwrap();
                colorings[seen..]
                    .iter()
                    .map(|c| c.txo_idx)
                    .collect::<Vec<_>>()
            })
        };
        wallet.online_data = Some(OnlineData::for_test("http://127.0.0.1:1"));

        // the sync error propagates, and the sync runs before any row is written
        let res = save(&mut wallet);
        assert!(matches!(res, Err(Error::Indexer { .. })), "{res:?}");
        assert!(wallet.database.get_txo(&unknown.into()).unwrap().is_none());
        assert!(wallet.database.iter_batch_transfers().unwrap().is_empty());

        // the sync registers the TXO
        wallet.online_data = Some(OnlineData::for_test(&fake_esplora(scan_route)));
        let colored = save(&mut wallet).unwrap();
        let idx = wallet
            .database
            .get_txo(&unknown.into())
            .unwrap()
            .unwrap()
            .idx;
        let change = Outpoint {
            txid: s!("t"),
            vout: 1,
        };
        let change = wallet.database.get_txo(&change).unwrap().unwrap().idx;
        assert_ne!(change, idx);
        assert_eq!(colored, vec![idx, change]);

        // a known TXO needs no sync
        let syncs = crate::utils::INDEXER_SYNCS.get();
        assert_eq!(save(&mut wallet), Ok(vec![idx, change]));
        assert_eq!(crate::utils::INDEXER_SYNCS.get(), syncs);
    }
}

/// Abort `call` at `point`, after its work. Check that the call restores all the state.
#[cfg(all(test, target_arch = "wasm32"))]
pub(crate) async fn assert_aborted_restores<T>(
    wallet: &mut Wallet,
    point: &'static str,
    call: &impl AsyncFn(&mut Wallet) -> Result<T, Error>,
) {
    let before = crate::wallet::offline::test_wallet::state_but_bdk(wallet);
    let controller = std::rc::Rc::new(crate::AbortController::new());
    crate::utils::ABORT_AT.with_borrow_mut(|a| *a = Some((point, controller.clone())));
    let res = wallet
        .with_abort(Some(controller.signal()), async |w| call(w).await)
        .await;
    crate::utils::ABORT_AT.with_borrow_mut(|a| *a = None);
    assert_eq!(res.err(), Some(Error::Aborted));
    assert_eq!(
        crate::wallet::offline::test_wallet::state_but_bdk(wallet),
        before
    );
}

/// Abort `call` as [`assert_aborted_restores`] does, then run it again without a signal and
/// return its result.
#[cfg(all(test, target_arch = "wasm32"))]
pub(crate) async fn assert_abort_restores<T>(
    wallet: &mut Wallet,
    point: &'static str,
    call: impl AsyncFn(&mut Wallet) -> Result<T, Error>,
) -> T {
    assert_aborted_restores(wallet, point, &call).await;
    call(wallet).await.unwrap()
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod abort_tests {
    use super::go_online_tests::options;
    use super::send_end_tests::{confirmed_vanilla, dummy_psbt, fund_vanilla, setup_at};
    use super::*;
    use crate::AbortController;
    use crate::wallet::offline::test_wallet::{make_test_wallet, state, state_but_bdk};
    use std::{
        future::{Future, poll_fn},
        pin::{Pin, pin},
        sync::atomic::{AtomicUsize, Ordering::SeqCst},
        task::Poll,
        time::Instant,
    };

    fn fired_signal() -> AbortSignal {
        let c = AbortController::new();
        c.abort();
        c.signal()
    }

    // Serve an esplora that counts its requests.
    fn counted(
        route: impl Fn(&str, usize) -> (&'static str, Vec<u8>) + Send + 'static,
    ) -> (String, Arc<AtomicUsize>) {
        let count = Arc::new(AtomicUsize::new(0));
        let n = count.clone();
        let url = fake_esplora(move |path: &str| route(path, n.fetch_add(1, SeqCst)));
        (url, count)
    }

    pub(super) fn scan_route(path: &str) -> (&'static str, Vec<u8>) {
        match path {
            "/blocks" => ("200 OK", REGTEST_GENESIS_INFO.to_vec()),
            p if p.starts_with("/scripthash/") => ("200 OK", b"[]".to_vec()),
            _ => ("200 OK", GENESIS_HASH.to_vec()),
        }
    }

    const FULL_SCAN: SyncOptions = SyncOptions {
        keychain: SyncKeychain::Colored,
        strategy: SyncStrategy::FullScan,
    };

    #[test]
    fn abort_during_the_consignment_prefetch() {
        let consignment =
            RgbTransfer::load(&include_bytes!("../../tests/fixtures/inspection/send.rgbc")[..])
                .unwrap();
        let schema: AssetSchema = consignment.schema_id().try_into().unwrap();
        let pending = consignment
            .clone()
            .validate_deterministic(
                &schema.schema_rules(),
                &ValidationConfig {
                    chain_net: consignment.genesis.chain_net,
                    ..Default::default()
                },
            )
            .unwrap();
        let (wallet, _) = setup_at("http://127.0.0.1:1");
        let res = block_on(crate::abort::scope(
            Some(fired_signal()),
            wallet._check_received_consignment(
                pending,
                &consignment,
                consignment.bundles[0].witness_id(),
                &HashMap::new(),
                schema,
                false,
            ),
        ));
        assert_eq!(res.err(), Some(Error::Aborted));
    }

    #[test]
    fn aborted_signal_stops_every_call_before_any_request() {
        let (url, count) = counted(|_, _| ("200 OK", GENESIS_HASH.to_vec()));
        let (mut w, online) = setup_at(&url);
        let before = state(&w);
        let res = block_on(w.with_abort(Some(fired_signal()), async |w| {
            w.sync(online.clone(), FULL_SCAN).await
        }));
        assert_eq!(res.err(), Some(Error::Aborted));
        assert_eq!(count.load(SeqCst), 0);
        assert_eq!(state(&w), before);

        // update_witnesses stops before it looks up its candidate
        let witness = RgbTxid::from_str(&"07".repeat(32)).unwrap();
        w.rgb_runtime()
            .unwrap()
            .upsert_witness(witness, WitnessOrd::Tentative)
            .unwrap();
        let before = state(&w);
        let res = block_on(crate::abort::scope(
            Some(fired_signal()),
            w.update_witnesses(online.clone(), 0, vec![]),
        ));
        assert_eq!(res.err(), Some(Error::Aborted));
        assert_eq!(count.load(SeqCst), 0);
        assert_eq!(state(&w), before);
    }

    #[test]
    fn abort_restores_sync() {
        let c = Arc::new(AbortController::new());
        let fire = c.clone();
        let (url, _) = counted(move |path, n| {
            if n == 3 {
                fire.abort();
            }
            scan_route(path)
        });
        let (mut w, online) = setup_at(&url);
        let before = state(&w);
        let res = block_on(w.with_abort(Some(c.signal()), async |w| {
            w.sync(online.clone(), FULL_SCAN).await
        }));
        assert_eq!(res, Err(Error::Aborted));
        assert_eq!(state(&w), before);
        assert_eq!(block_on(w.sync(online, FULL_SCAN)), Ok(()));
    }

    #[test]
    fn abort_stops_begin_calls_in_their_sync() {
        let current = Arc::new(std::sync::Mutex::new(Arc::new(AbortController::new())));
        let fire = current.clone();
        let (url, count) = counted(move |path, _| {
            fire.lock().unwrap().abort();
            scan_route(path)
        });
        let (mut w, online) = setup_at(&url);
        let address = w.get_address().unwrap();
        let before = state(&w);
        let o = || online.clone();
        macro_rules! aborted {
            ($call:expr) => {
                let c = Arc::new(AbortController::new());
                *current.lock().unwrap() = c.clone();
                let requests = count.load(SeqCst);
                let res = block_on(w.with_abort(Some(c.signal()), $call));
                assert_eq!(res.err(), Some(Error::Aborted));
                assert!(count.load(SeqCst) > requests);
                assert_eq!(state(&w), before);
            };
        }
        aborted!(async |w| {
            w.create_utxos_begin(o(), false, false, None, None, 1, false, false)
                .await
        });
        aborted!(async |w| {
            w.send_btc_begin(o(), address.clone(), 1000, 1, false, false)
                .await
        });
        aborted!(async |w| w.drain_to_begin(o(), address.clone(), 1, false).await);
    }

    #[test]
    fn abort_reaches_only_its_own_call() {
        let c1 = Arc::new(AbortController::new());
        let c2 = AbortController::new();
        let fire = c1.clone();
        let url1 = fake_esplora(move |_: &str| {
            fire.abort();
            std::thread::sleep(Duration::from_secs(2));
            ("200 OK", GENESIS_HASH.to_vec())
        });
        let url2 = fake_esplora(|_: &str| {
            std::thread::sleep(Duration::from_secs(1));
            ("200 OK", GENESIS_HASH.to_vec())
        });
        let mut w1 = make_test_wallet();
        let mut w2 = make_test_wallet();
        let (r1, r2) = block_on(async {
            let mut f1 = pin!(w1.with_abort(Some(c1.signal()), async |w| {
                w.go_online(options(&url1, &[])).await
            }));
            let mut f2 = pin!(w2.with_abort(Some(c2.signal()), async |w| {
                w.go_online(options(&url2, &[])).await
            }));
            let (mut r1, mut r2) = (None, None);
            poll_fn(|cx| {
                if r1.is_none()
                    && let Poll::Ready(r) = f1.as_mut().poll(cx)
                {
                    r1 = Some(r);
                }
                if r2.is_none()
                    && let Poll::Ready(r) = f2.as_mut().poll(cx)
                {
                    r2 = Some(r);
                }
                if r1.is_some() && r2.is_some() {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            })
            .await;
            (r1.unwrap(), r2.unwrap())
        });
        assert_eq!(r1, Err(Error::Aborted));
        assert!(r2.is_ok(), "{r2:?}");
    }

    #[test]
    fn abort_cuts_a_write_in_flight() {
        macro_rules! cut {
            ($write:expr) => {
                let c = Arc::new(AbortController::new());
                let fire = c.clone();
                let (url, count) = counted(move |_, _| {
                    fire.abort();
                    std::thread::sleep(Duration::from_secs(5));
                    ("200 OK", vec![])
                });
                let client = ProxyClient::new(&url).unwrap();
                let write = $write;
                block_on(crate::abort::scope(Some(c.signal()), async {
                    let start = Instant::now();
                    assert_eq!(write(&client).await.err(), Some(Error::Aborted));
                    assert!(start.elapsed() < Duration::from_secs(3));
                    assert!(crate::abort::wrote());
                    assert_eq!(count.load(SeqCst), 1);
                    assert_eq!(write(&client).await.err(), Some(Error::Aborted));
                    assert_eq!(count.load(SeqCst), 1);
                }));
            };
        }
        let ids = vec![s!("id")];
        cut!(async |p: &ProxyClient| p.clean_ack(&ids, "sig").await.map(|_| ()));
        let data = PostConsignmentData {
            invoice_id: s!("invoice"),
            transfer_id: s!("transfer"),
            sender_transport_endpoint: s!("endpoint"),
            sender_pk: s!("pk"),
            consignment_hash: s!("hash"),
            batch: false,
            signature: s!("sig"),
        };
        let seen = std::cell::RefCell::new(vec![]);
        cut!(async |p: &ProxyClient| {
            let mut maybe_received = false;
            let res = p
                .post_consignment(&data, b"consignment", "0", "0", &mut maybe_received)
                .await;
            seen.borrow_mut().push(maybe_received);
            res.map(|_| ())
        });
        // cut in flight: the proxy may have it; refused before the send: it has nothing
        assert_eq!(*seen.borrow(), vec![true, false]);
    }

    #[test]
    fn cut_broadcast_looks_up_the_tx() {
        let tx = Psbt::from_str(&dummy_psbt().0).unwrap().unsigned_tx;
        let broadcast = |confirmed: bool| {
            let c = Arc::new(AbortController::new());
            let fire = c.clone();
            let (url, _) = counted(move |path, _| match path {
                "/tx" => {
                    fire.abort();
                    ("200 OK", vec![])
                }
                p if p.ends_with("/status") && confirmed => {
                    ("200 OK", br#"{"confirmed":true,"block_height":1}"#.to_vec())
                }
                p if p.ends_with("/status") => ("200 OK", br#"{"confirmed":false}"#.to_vec()),
                "/blocks/tip/height" => ("200 OK", b"1".to_vec()),
                _ => ("404 Not Found", vec![]),
            });
            let (w, _) = setup_at(&url);
            block_on(crate::abort::scope(Some(c.signal()), async {
                let res = w._broadcast_tx(tx.clone()).await;
                (res, crate::abort::wrote())
            }))
        };
        let (res, wrote) = broadcast(true);
        assert!(res.is_ok());
        assert!(wrote);
        assert!(matches!(
            broadcast(false).0,
            Err(Error::FailedBroadcast { .. })
        ));

        let (url, count) = counted(|_, _| ("200 OK", vec![]));
        let (w, _) = setup_at(&url);
        let res = block_on(crate::abort::scope(
            Some(fired_signal()),
            w._broadcast_tx(tx.clone()),
        ));
        assert_eq!(res.err(), Some(Error::Aborted));
        assert_eq!(count.load(SeqCst), 0);
    }

    // The caller drops a one-step call while it broadcasts: the wallet keeps nothing of it.
    #[test]
    fn dropped_one_shot_calls_keep_nothing() {
        use std::sync::atomic::AtomicBool;
        let addr = make_test_wallet().get_address().unwrap();
        for call in 0..3 {
            let broadcast = Arc::new(AtomicBool::new(false));
            let b = broadcast.clone();
            let url = fake_esplora(move |path| match path {
                "/tx" => {
                    b.store(true, SeqCst);
                    loop {
                        std::thread::park();
                    }
                }
                p if p.ends_with("/status") => ("200 OK", br#"{"confirmed":false}"#.to_vec()),
                p => scan_route(p),
            });
            let (mut w, online) = setup_at(&url);
            // a drain syncs first, and a sync keeps only confirmed funds here
            if call == 2 {
                confirmed_vanilla(&mut w);
            } else {
                fund_vanilla(&mut w, 100_000);
            }
            let before = state_but_bdk(&w);
            let addr = addr.clone();
            block_on(async {
                let mut fut: Pin<Box<dyn Future<Output = Result<(), Error>> + '_>> = match call {
                    0 => Box::pin(async {
                        w.create_utxos(online, false, false, Some(1), Some(1000), 1, true)
                            .await
                            .map(|_| ())
                    }),
                    1 => Box::pin(async {
                        w.send_btc(online, addr, 1000, 1, true).await.map(|_| ())
                    }),
                    _ => Box::pin(async { w.drain_to(online, addr, 1).await.map(|_| ()) }),
                };
                poll_fn(|cx| {
                    if broadcast.load(SeqCst) {
                        return Poll::Ready(());
                    }
                    let res = fut.as_mut().poll(cx);
                    assert!(res.is_pending(), "call {call}: {res:?}");
                    cx.waker().wake_by_ref();
                    Poll::Pending
                })
                .await;
            });
            assert_eq!(state_but_bdk(&w), before, "call {call}");
        }
    }

    // The signal fires while the end step broadcasts: the call returns the result of that step.
    #[test]
    fn one_shot_calls_keep_their_end_after_abort() {
        let addr = make_test_wallet().get_address().unwrap();
        for rejected in [false, true] {
            for create in [false, true] {
                let c = Arc::new(AbortController::new());
                let fire = c.clone();
                let (url, _) = counted(move |path, _| match path {
                    "/tx" => {
                        fire.abort();
                        if rejected {
                            ("400 Bad Request", b"min relay fee not met".to_vec())
                        } else {
                            ("200 OK", vec![])
                        }
                    }
                    p if p.ends_with("/status") => ("200 OK", br#"{"confirmed":false}"#.to_vec()),
                    "/blocks/tip/height" => ("200 OK", b"1".to_vec()),
                    _ => ("404 Not Found", vec![]),
                });
                let (mut w, online) = setup_at(&url);
                fund_vanilla(&mut w, 100_000);
                let res = block_on(w.with_abort(Some(c.signal()), async |w| {
                    if create {
                        w.create_utxos(online, false, false, Some(1), Some(1000), 1, true)
                            .await
                            .map(|_| None)
                    } else {
                        w.send_btc(online, addr.clone(), 1000, 1, true)
                            .await
                            .map(Some)
                    }
                }));
                assert!(c.signal().aborted());
                let rows = w.database.iter_wallet_transactions().unwrap();
                if rejected {
                    assert!(matches!(res, Err(Error::MinFeeNotMet { .. })), "{res:?}");
                    assert!(rows.is_empty());
                    continue;
                }
                let sent = res.unwrap();
                assert_eq!(rows.len(), 1);
                let txid = &rows[0].txid;
                if let Some(sent) = sent {
                    assert_eq!(&sent, txid);
                }
                if create {
                    assert!(
                        w.database
                            .iter_txos()
                            .unwrap()
                            .iter()
                            .any(|t| &t.txid == txid)
                    );
                }
            }
        }
    }
}
