use super::*;

/// The schema of an asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
pub enum AssetSchema {
    /// NIA schema
    Nia = 1,
    /// UDA schema
    Uda = 2,
    /// CFA schema
    Cfa = 3,
    /// IFA schema
    Ifa = 4,
    /// BFA schema
    Bfa = 5,
}

impl fmt::Display for AssetSchema {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl TryFrom<String> for AssetSchema {
    type Error = Error;

    fn try_from(schema_id: String) -> Result<Self, Self::Error> {
        Ok(match &schema_id[..] {
            SCHEMA_ID_NIA => AssetSchema::Nia,
            SCHEMA_ID_UDA => AssetSchema::Uda,
            SCHEMA_ID_CFA => AssetSchema::Cfa,
            SCHEMA_ID_IFA => AssetSchema::Ifa,
            SCHEMA_ID_BFA => AssetSchema::Bfa,
            _ => return Err(Error::UnknownRgbSchema { schema_id }),
        })
    }
}

impl TryFrom<SchemaId> for AssetSchema {
    type Error = Error;

    fn try_from(schema_id: SchemaId) -> Result<Self, Self::Error> {
        schema_id.to_string().try_into()
    }
}

impl AssetSchema {
    pub(crate) const VALUES: [Self; NUM_KNOWN_SCHEMAS] =
        [Self::Nia, Self::Uda, Self::Cfa, Self::Ifa, Self::Bfa];

    /// Get [`AssetSchema`] from [`SchemaId`].
    pub fn from_schema_id(schema_id: SchemaId) -> Result<Self, Error> {
        schema_id.try_into()
    }

    pub(crate) fn schema(&self) -> Schema {
        match self {
            Self::Nia => NonInflatableAsset::schema(),
            Self::Uda => UniqueDigitalAsset::schema(),
            Self::Cfa => CollectibleFungibleAsset::schema(),
            Self::Ifa => InflatableFungibleAsset::schema(),
            Self::Bfa => BridgedFungibleAsset::schema(),
        }
    }

    /// Whether the schema has state the given concrete `assignment` can refer to.
    pub(crate) fn supports_assignment(&self, assignment: &Assignment) -> bool {
        match assignment {
            Assignment::Fungible(_) => match self {
                Self::Nia | Self::Cfa | Self::Ifa | Self::Bfa => true,
                Self::Uda => false,
            },
            Assignment::NonFungible => match self {
                Self::Uda => true,
                Self::Nia | Self::Cfa | Self::Ifa | Self::Bfa => false,
            },
            Assignment::InflationRight(_) => match self {
                Self::Ifa => true,
                Self::Nia | Self::Uda | Self::Cfa | Self::Bfa => false,
            },
            Assignment::LinkRight => match self {
                Self::Ifa | Self::Bfa => true,
                Self::Nia | Self::Uda | Self::Cfa => false,
            },
            Assignment::MintRight => match self {
                Self::Bfa => true,
                Self::Nia | Self::Uda | Self::Cfa | Self::Ifa => false,
            },
            Assignment::Any => false,
        }
    }

    pub(crate) fn get_from_contract_id(
        contract_id: ContractId,
        runtime: &RgbRuntime,
    ) -> Result<Self, Error> {
        let schema_id = runtime.genesis(contract_id)?.schema_id;
        Self::from_schema_id(schema_id)
    }

    /// Whether the schema can carry a reject list.
    pub(crate) fn supports_reject_list(&self) -> bool {
        matches!(self, Self::Ifa | Self::Bfa)
    }

    pub(crate) fn supports_link(&self) -> bool {
        match self {
            Self::Ifa | Self::Bfa => true,
            Self::Nia | Self::Uda | Self::Cfa => false,
        }
    }

    pub(crate) fn supports_mint(&self) -> bool {
        match self {
            Self::Bfa => true,
            Self::Nia | Self::Uda | Self::Cfa | Self::Ifa => false,
        }
    }

    pub(crate) fn allowed_on_mainnet(&self) -> bool {
        match self {
            Self::Nia | Self::Uda | Self::Cfa => true,
            Self::Ifa | Self::Bfa => false,
        }
    }

    /// What a request for [`Assignment::Any`] of the schema refers to: the only kind of state it
    /// can be requested for, or [`Assignment::Any`] itself if there is more than one.
    pub(crate) fn any_assignment(&self) -> Assignment {
        match self {
            Self::Nia | Self::Cfa => Assignment::Fungible(0),
            Self::Uda => Assignment::NonFungible,
            Self::Ifa | Self::Bfa => Assignment::Any,
        }
    }

    pub(crate) fn schema_rules(&self) -> SchemaRules {
        match self {
            Self::Nia => NonInflatableAsset::schema_rules(),
            Self::Uda => UniqueDigitalAsset::schema_rules(),
            Self::Cfa => CollectibleFungibleAsset::schema_rules(),
            Self::Ifa => InflatableFungibleAsset::schema_rules(),
            Self::Bfa => BridgedFungibleAsset::schema_rules(),
        }
    }

    pub(crate) fn schema_definition(&self) -> SchemaDefinition {
        match self {
            Self::Nia => NonInflatableAsset::schema_definition(),
            Self::Uda => UniqueDigitalAsset::schema_definition(),
            Self::Cfa => CollectibleFungibleAsset::schema_definition(),
            Self::Ifa => InflatableFungibleAsset::schema_definition(),
            Self::Bfa => BridgedFungibleAsset::schema_definition(),
        }
    }

    pub(crate) fn import_schema_definition(&self, runtime: &mut RgbRuntime) -> Result<(), Error> {
        runtime.import_schema_definition(self.schema_definition())?;
        Ok(())
    }
}

impl From<AssetSchema> for SchemaId {
    fn from(asset_schema: AssetSchema) -> Self {
        match asset_schema {
            AssetSchema::Cfa => SchemaId::from_str(SCHEMA_ID_CFA).unwrap(),
            AssetSchema::Ifa => SchemaId::from_str(SCHEMA_ID_IFA).unwrap(),
            AssetSchema::Nia => SchemaId::from_str(SCHEMA_ID_NIA).unwrap(),
            AssetSchema::Uda => SchemaId::from_str(SCHEMA_ID_UDA).unwrap(),
            AssetSchema::Bfa => SchemaId::from_str(SCHEMA_ID_BFA).unwrap(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum ColoringType {
    Receive = 1,
    Issue = 2,
    Input = 3,
    Change = 4,
}

impl ColoringType {
    /// The types of the colorings that assign allocations to a TXO.
    pub(crate) const INCOMING: [Self; 3] = [Self::Receive, Self::Change, Self::Issue];
}

/// How the received RGB amount is checked.
///
/// A mint must pay exactly the requested amount, whatever the policy. A donation is not checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
pub enum ReceiveAmountPolicy {
    /// The wallet accepts any received amount, whatever the invoice requests.
    Whatever = 1,
    /// The wallet refuses the transfer if the received amount differs from the requested one.
    /// This policy needs a non-zero amount, otherwise [`Error::NoReceiveAmount`](crate::Error::NoReceiveAmount)
    /// is returned.
    Exact = 2,
    /// The wallet refuses the transfer if the received amount is lower than the requested one.
    /// This policy needs a non-zero amount, otherwise [`Error::NoReceiveAmount`](crate::Error::NoReceiveAmount)
    /// is returned.
    AtLeast = 3,
}

/// The type of an RGB recipient
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum RecipientTypeFull {
    /// Receive via blinded UTXO
    Blind { unblinded_utxo: Outpoint },
    /// Receive via witness TX
    Witness { vout: Option<u32> },
}

/// The type of an RGB transport.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum TransportType {
    /// HTTP(s) JSON-RPC ([specification](https://github.com/RGB-Tools/rgb-http-json-rpc))
    JsonRpc = 1,
}

/// The role of a transport endpoint in a transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum TransportEndpointKind {
    /// The proxy of the recipient, where the sender posts the consignment
    RecipientProxy = 1,
    /// The proxy of the sender, where the recipient gets the signed TX
    SenderProxy = 2,
}

/// The consignment and media encryption preference of a recipient (mirrors
/// [`rgbinvoice::Encryption`]).
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, Deserialize, Serialize)]
pub enum Encryption {
    /// Encryption is mandatory for consignment and media (the recipient refuses cleartext)
    Required = 1,
    /// Encryption must not be used for consignment and media (the recipient refuses encrypted)
    Unsupported = 2,
    /// Encryption may be used for consignment and media (the recipient accepts both)
    Optional = 3,
}

impl From<rgbinvoice::Encryption> for Encryption {
    fn from(e: rgbinvoice::Encryption) -> Self {
        match e {
            rgbinvoice::Encryption::Required => Encryption::Required,
            rgbinvoice::Encryption::Unsupported => Encryption::Unsupported,
            rgbinvoice::Encryption::Optional => Encryption::Optional,
        }
    }
}

impl From<Encryption> for rgbinvoice::Encryption {
    fn from(e: Encryption) -> Self {
        match e {
            Encryption::Required => rgbinvoice::Encryption::Required,
            Encryption::Unsupported => rgbinvoice::Encryption::Unsupported,
            Encryption::Optional => rgbinvoice::Encryption::Optional,
        }
    }
}

/// The status of a [`crate::wallet::Transfer`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Ord, PartialOrd, Deserialize, Serialize)]
pub enum TransferStatus {
    /// Transfer has been initiated (PSBT prepared) but not yet finalized
    Initiated = 5,
    /// Waiting for the counterparty to take action
    WaitingCounterparty = 1,
    /// Waiting for safe height to be reached
    WaitingSafeHeight = 6,
    /// Waiting for the transfer transaction to be broadcasted
    WaitingBroadcast = 7,
    /// Waiting for the transfer transaction to reach the required number of confirmations
    WaitingConfirmations = 2,
    /// Settled transfer, this status is final
    Settled = 3,
    /// Failed transfer, this status is final
    Failed = 4,
}

impl TransferStatus {
    pub(crate) fn failed(&self) -> bool {
        self == &TransferStatus::Failed
    }

    pub(crate) fn initiated(&self) -> bool {
        self == &TransferStatus::Initiated
    }

    pub(crate) fn pending(&self) -> bool {
        [
            TransferStatus::Initiated,
            TransferStatus::WaitingCounterparty,
            TransferStatus::WaitingSafeHeight,
            TransferStatus::WaitingConfirmations,
            TransferStatus::WaitingBroadcast,
        ]
        .contains(self)
    }

    pub(crate) fn settled(&self) -> bool {
        self == &TransferStatus::Settled
    }

    pub(crate) fn waiting_confirmations(&self) -> bool {
        self == &TransferStatus::WaitingConfirmations
    }

    pub(crate) fn waiting_counterparty(&self) -> bool {
        self == &TransferStatus::WaitingCounterparty
    }

    #[cfg_attr(not(feature = "esplora"), allow(dead_code))]
    pub(crate) fn waiting(&self) -> bool {
        [
            TransferStatus::WaitingCounterparty,
            TransferStatus::WaitingSafeHeight,
            TransferStatus::WaitingConfirmations,
            TransferStatus::WaitingBroadcast,
        ]
        .contains(self)
    }

    #[cfg_attr(not(feature = "esplora"), allow(dead_code))]
    pub(crate) fn is_fallible(&self) -> bool {
        [
            TransferStatus::Initiated,
            TransferStatus::WaitingCounterparty,
            TransferStatus::WaitingSafeHeight,
            TransferStatus::WaitingBroadcast,
        ]
        .contains(self)
    }
}

/// The type of a vanilla wallet transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum WalletTransactionType {
    /// Transaction used to create UTXOs
    CreateUtxos = 1,
    /// Transaction used to drain the wallet
    Drain = 2,
    /// Transaction used to send BTC
    SendBtc = 3,
}

/// An RGB assignment.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Ord, PartialOrd, Deserialize, Serialize)]
pub enum Assignment {
    /// Fungible value in RGB units (not considering precision)
    Fungible(u64),
    /// Non-fungible value
    NonFungible,
    /// Inflation right
    InflationRight(u64),
    /// Link right
    LinkRight,
    /// Mint right
    MintRight,
    /// Any assignment
    Any,
}

impl Assignment {
    pub(crate) fn from_opout_and_state(opout: Opout, state: &AllocatedState) -> Self {
        match state {
            AllocatedState::Amount(amt) if opout.ty == OS_ASSET => Self::Fungible(amt.as_u64()),
            AllocatedState::Amount(amt) if opout.ty == OS_INFLATION => {
                Self::InflationRight(amt.as_u64())
            }
            AllocatedState::Data(_) => Self::NonFungible,
            AllocatedState::Void if opout.ty == OS_LINK => Self::LinkRight,
            AllocatedState::Void if opout.ty == OS_MINT => Self::MintRight,
            _ => unreachable!(),
        }
    }

    #[cfg(feature = "esplora")]
    pub(crate) fn add_to_assignments(&self, assignments: &mut AssignmentsCollection) {
        match self {
            Self::Fungible(amt) => assignments.fungible += amt,
            Self::NonFungible => assignments.non_fungible = true,
            Self::InflationRight(amt) => assignments.inflation += amt,
            Self::LinkRight => assignments.link = true,
            Self::MintRight => assignments.mint += 1,
            _ => unreachable!("when using this method we should know the assignment type"),
        }
    }

    pub(crate) fn amount(&self) -> Option<u64> {
        match self {
            Self::Fungible(amt) | Self::InflationRight(amt) => Some(*amt),
            _ => None,
        }
    }

    /// The name of the contract state the assignment refers to, if it is a concrete one.
    pub(crate) fn state_name(&self) -> Option<&'static str> {
        match self {
            Self::Fungible(_) | Self::NonFungible => Some(RGB_STATE_ASSET_OWNER),
            Self::InflationRight(_) => Some(RGB_STATE_INFLATION_ALLOWANCE),
            Self::LinkRight => Some(RGB_STATE_LINK_RIGHT),
            Self::MintRight => Some(RGB_STATE_MINT_RIGHT),
            Self::Any => None,
        }
    }

    // the amount requested by an invoice, if any (a zero amount means any amount)
    pub(crate) fn requested_amount(&self) -> Option<u64> {
        self.amount().filter(|a| *a > 0)
    }

    pub(crate) fn main_amount(&self) -> u64 {
        if let Self::Fungible(amt) = self {
            *amt
        } else if let Self::NonFungible = self {
            1
        } else {
            0
        }
    }

    #[cfg(feature = "esplora")]
    pub(crate) fn inflation_amount(&self) -> u64 {
        if let Self::InflationRight(amt) = self {
            *amt
        } else {
            0
        }
    }

    /// Get the assignment at the given index of the given typed assignments, returning `None` for
    /// assignment types unknown to the supported schemas.
    pub(crate) fn from_typed_assigns<Seal: ExposedSeal>(
        ty: AssignmentType,
        typed_assigns: &TypedAssigns<Seal>,
        no: u16,
    ) -> Option<Self> {
        let no = no as usize;
        match typed_assigns {
            TypedAssigns::Fungible(assigns) => {
                let amount = assigns.get(no)?.state.as_u64();
                match ty {
                    OS_ASSET => Some(Self::Fungible(amount)),
                    OS_INFLATION => Some(Self::InflationRight(amount)),
                    _ => None,
                }
            }
            TypedAssigns::Structured(assigns) => match ty {
                OS_ASSET => assigns.get(no).map(|_| Self::NonFungible),
                _ => None,
            },
            TypedAssigns::Declarative(assigns) => match ty {
                OS_LINK => assigns.get(no).map(|_| Self::LinkRight),
                OS_MINT => assigns.get(no).map(|_| Self::MintRight),
                _ => None,
            },
        }
    }
}

/// Type of RGB assignment
#[derive(Debug, Copy, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub enum TypeOfAssignment {
    /// The asset itself, fungible or not
    Asset,
    /// An inflation right, allowing to issue new tokens
    InflationRight,
    /// A link right, allowing to link the asset to a contract on another chain
    LinkRight,
    /// A mint right, allowing to mint tokens backed by the ones locked on the external chain
    MintRight,
}

impl TypeOfAssignment {
    /// Get the type of the given RGB assignment type, returning `None` for the ones unknown to the
    /// supported schemas.
    pub(crate) fn from_assignment_type(ty: AssignmentType) -> Option<Self> {
        match ty {
            OS_ASSET => Some(Self::Asset),
            OS_INFLATION => Some(Self::InflationRight),
            OS_LINK => Some(Self::LinkRight),
            OS_MINT => Some(Self::MintRight),
            _ => None,
        }
    }
}

/// Type of RGB transition
#[derive(Debug, Copy, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub enum TypeOfTransition {
    /// Inflation transition (issuing new tokens)
    Inflate = 1,
    /// Transfer transition (moving existing tokens)
    Transfer = 2,
    /// Burn transition (burning existing tokens)
    Burn = 3,
    /// Link transition (spending the link right to link the asset to another contract)
    Link = 4,
    /// Mint transition (minting assets backed by tokens locked on the external chain)
    Mint = 7,
    /// Transfer of inflation rights. The main transition of an operation cannot move them.
    TransferInflation = 5,
    /// Transfer of link rights. The main transition of an operation cannot move them.
    TransferLink = 6,
    /// Propagation of mint rights to other wallets, for later mint transitions.
    Propagate = 8,
}

impl TypeOfTransition {
    pub(crate) fn type_name(&self) -> &'static str {
        match self {
            Self::Inflate => "inflate",
            Self::Transfer => "transfer",
            Self::Burn => "burn",
            Self::Link => "link",
            Self::Mint => "mint",
            Self::TransferInflation => "transferInflation",
            Self::TransferLink => "transferLink",
            Self::Propagate => "propagate",
        }
    }
}

impl TryFrom<TransitionType> for TypeOfTransition {
    type Error = ();

    fn try_from(transition_type: TransitionType) -> Result<Self, Self::Error> {
        Ok(match transition_type {
            TS_TRANSFER => Self::Transfer,
            TS_INFLATION => Self::Inflate,
            TS_BURN => Self::Burn,
            TS_LINK => Self::Link,
            TS_MINT => Self::Mint,
            TS_TRANSFER_INFLATION => Self::TransferInflation,
            TS_TRANSFER_LINK => Self::TransferLink,
            TS_PROPAGATE => Self::Propagate,
            _ => return Err(()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The SCHEMA_ID_* constants must match the schemas actually shipped by the
    // rgb-schemas crate: every receive path maps a consignment's schema ID back
    // to an AssetSchema through them, and a stale constant makes that mapping
    // fail with UnknownRgbSchema before the ack/refuse step (issue #126).
    #[test]
    fn schema_id_constants_match_rgb_schemas_crate() {
        let mut seen = HashSet::new();
        for asset_schema in AssetSchema::VALUES {
            let id = SchemaId::from(asset_schema);
            assert_eq!(
                id,
                asset_schema.schema_definition().schema.schema_id(),
                "SCHEMA_ID constant for {asset_schema} is stale"
            );
            assert_eq!(asset_schema.schema().schema_id(), id);
            assert_eq!(AssetSchema::try_from(id).unwrap(), asset_schema);
            assert!(seen.insert(id));
        }
        assert_eq!(seen.len(), 5);
    }

    #[test]
    fn schema_predicates() {
        use AssetSchema::*;
        let assignments = [
            Assignment::Fungible(1),
            Assignment::NonFungible,
            Assignment::InflationRight(1),
            Assignment::LinkRight,
            Assignment::MintRight,
            Assignment::Any,
        ];
        // supported assignments in the order above, then link, mint, reject list, mainnet
        let cases = [
            (
                Nia,
                [true, false, false, false, false, false],
                [false, false, false, true],
            ),
            (
                Uda,
                [false, true, false, false, false, false],
                [false, false, false, true],
            ),
            (
                Cfa,
                [true, false, false, false, false, false],
                [false, false, false, true],
            ),
            (
                Ifa,
                [true, false, true, true, false, false],
                [true, false, true, false],
            ),
            (
                Bfa,
                [true, false, false, true, true, false],
                [true, true, true, false],
            ),
        ];
        for (schema, supported, rules) in cases {
            for (assignment, expected) in assignments.iter().zip(supported) {
                assert_eq!(
                    schema.supports_assignment(assignment),
                    expected,
                    "{schema} {assignment:?}"
                );
            }
            assert_eq!(
                [
                    schema.supports_link(),
                    schema.supports_mint(),
                    schema.supports_reject_list(),
                    schema.allowed_on_mainnet(),
                ],
                rules,
                "{schema}"
            );
        }
        assert_eq!(Nia.any_assignment(), Assignment::Fungible(0));
        assert_eq!(Uda.any_assignment(), Assignment::NonFungible);
        assert_eq!(Cfa.any_assignment(), Assignment::Fungible(0));
        assert_eq!(Ifa.any_assignment(), Assignment::Any);
        assert_eq!(Bfa.any_assignment(), Assignment::Any);
    }

    #[test]
    fn assignment_amounts() {
        assert_eq!(Assignment::Fungible(100).amount(), Some(100));
        assert_eq!(Assignment::Fungible(0).amount(), Some(0));
        assert_eq!(Assignment::InflationRight(500).amount(), Some(500));
        assert_eq!(Assignment::NonFungible.amount(), None);
        assert_eq!(Assignment::LinkRight.amount(), None);
        assert_eq!(Assignment::MintRight.amount(), None);
        assert_eq!(
            Assignment::Fungible(1).state_name(),
            Some(RGB_STATE_ASSET_OWNER)
        );
        assert_eq!(
            Assignment::NonFungible.state_name(),
            Some(RGB_STATE_ASSET_OWNER)
        );
        assert_eq!(
            Assignment::InflationRight(1).state_name(),
            Some(RGB_STATE_INFLATION_ALLOWANCE)
        );
        assert_eq!(
            Assignment::LinkRight.state_name(),
            Some(RGB_STATE_LINK_RIGHT)
        );
        assert_eq!(
            Assignment::MintRight.state_name(),
            Some(RGB_STATE_MINT_RIGHT)
        );
        assert_eq!(Assignment::Any.state_name(), None);
        assert_eq!(Assignment::Any.amount(), None);

        assert_eq!(Assignment::Fungible(100).requested_amount(), Some(100));
        assert_eq!(Assignment::Fungible(0).requested_amount(), None);
        assert_eq!(
            Assignment::InflationRight(500).requested_amount(),
            Some(500)
        );
        assert_eq!(Assignment::InflationRight(0).requested_amount(), None);
        assert_eq!(Assignment::NonFungible.requested_amount(), None);
        assert_eq!(Assignment::Any.requested_amount(), None);
    }

    #[test]
    fn test_transfer_status_methods() {
        assert!(TransferStatus::Initiated.pending());
        assert!(TransferStatus::WaitingCounterparty.pending());
        assert!(TransferStatus::WaitingConfirmations.pending());
        assert!(TransferStatus::WaitingSafeHeight.pending());
        assert!(TransferStatus::WaitingBroadcast.pending());
        assert!(!TransferStatus::Settled.pending());
        assert!(!TransferStatus::Failed.pending());

        assert!(TransferStatus::WaitingCounterparty.waiting());
        assert!(TransferStatus::WaitingConfirmations.waiting());
        assert!(TransferStatus::WaitingSafeHeight.waiting());
        assert!(TransferStatus::WaitingBroadcast.waiting());
        assert!(!TransferStatus::Initiated.waiting());
        assert!(!TransferStatus::Settled.waiting());
        assert!(!TransferStatus::Failed.waiting());

        assert!(TransferStatus::Initiated.is_fallible());
        assert!(TransferStatus::WaitingCounterparty.is_fallible());
        assert!(TransferStatus::WaitingSafeHeight.is_fallible());
        assert!(TransferStatus::WaitingBroadcast.is_fallible());
        assert!(!TransferStatus::WaitingConfirmations.is_fallible());
        assert!(!TransferStatus::Settled.is_fallible());
        assert!(!TransferStatus::Failed.is_fallible());

        assert!(!TransferStatus::WaitingSafeHeight.failed());
        assert!(!TransferStatus::WaitingSafeHeight.initiated());
        assert!(!TransferStatus::WaitingSafeHeight.settled());
        assert!(!TransferStatus::WaitingSafeHeight.waiting_confirmations());
        assert!(!TransferStatus::WaitingSafeHeight.waiting_counterparty());
    }

    #[test]
    fn test_encryption_conversions() {
        // every variant maps both ways between the DB enum and the rgb-invoicing enum, and keeps a
        // stable on-disk num_value (the DB persistence contract)
        for (encryption, num_value) in [
            (Encryption::Required, 1u8),
            (Encryption::Unsupported, 2),
            (Encryption::Optional, 3),
        ] {
            // DB -> invoicing maps to the matching concrete variant
            let to_invoicing: rgbinvoice::Encryption = encryption.into();
            let invoicing_ok = matches!(
                (encryption, &to_invoicing),
                (Encryption::Required, rgbinvoice::Encryption::Required)
                    | (Encryption::Unsupported, rgbinvoice::Encryption::Unsupported)
                    | (Encryption::Optional, rgbinvoice::Encryption::Optional)
            );
            assert!(
                invoicing_ok,
                "{encryption:?} mapped to the wrong invoicing variant"
            );
            // invoicing -> DB round-trips back to the original variant
            let back: Encryption = to_invoicing.into();
            assert_eq!(back, encryption);
            // the integer stored in the DB must not change across versions
            assert_eq!(encryption as u8, num_value);
        }
    }

    #[test]
    fn type_of_transition_variants() {
        for (variant, discriminant, name) in [
            (TypeOfTransition::Inflate, 1, "inflate"),
            (TypeOfTransition::Transfer, 2, "transfer"),
            (TypeOfTransition::Burn, 3, "burn"),
            (TypeOfTransition::Link, 4, "link"),
            (TypeOfTransition::TransferInflation, 5, "transferInflation"),
            (TypeOfTransition::TransferLink, 6, "transferLink"),
            (TypeOfTransition::Mint, 7, "mint"),
            (TypeOfTransition::Propagate, 8, "propagate"),
        ] {
            assert_eq!(variant as u8, discriminant);
            assert_eq!(variant.type_name(), name);
        }
    }

    #[cfg(feature = "esplora")]
    #[test]
    fn assignment_from_typed_assigns() {
        let seal = || BuilderSeal::Revealed(GraphSeal::new_random_vout(0));

        let fungible: TypedAssigns<GraphSeal> = TypedAssigns::Fungible(AssignVec::with(
            NonEmptyVec::with(Assign::with(seal(), RevealedValue::new(7))),
        ));
        assert_eq!(
            Assignment::from_typed_assigns(OS_ASSET, &fungible, 0),
            Some(Assignment::Fungible(7))
        );
        assert_eq!(Assignment::from_typed_assigns(OS_ASSET, &fungible, 1), None);
        assert_eq!(
            Assignment::from_typed_assigns(OS_INFLATION, &fungible, 0),
            Some(Assignment::InflationRight(7))
        );
        assert_eq!(Assignment::from_typed_assigns(OS_LINK, &fungible, 0), None);

        let structured: TypedAssigns<GraphSeal> = TypedAssigns::Structured(AssignVec::with(
            NonEmptyVec::with(Assign::with(seal(), RevealedData::default())),
        ));
        assert_eq!(
            Assignment::from_typed_assigns(OS_ASSET, &structured, 0),
            Some(Assignment::NonFungible)
        );
        assert_eq!(
            Assignment::from_typed_assigns(OS_ASSET, &structured, 1),
            None
        );
        assert_eq!(
            Assignment::from_typed_assigns(OS_LINK, &structured, 0),
            None
        );

        let declarative: TypedAssigns<GraphSeal> = TypedAssigns::Declarative(AssignVec::with(
            NonEmptyVec::with(Assign::with(seal(), VoidState::default())),
        ));
        assert_eq!(
            Assignment::from_typed_assigns(OS_LINK, &declarative, 0),
            Some(Assignment::LinkRight)
        );
        assert_eq!(
            Assignment::from_typed_assigns(OS_LINK, &declarative, 1),
            None
        );
        assert_eq!(
            Assignment::from_typed_assigns(OS_MINT, &declarative, 0),
            Some(Assignment::MintRight)
        );
        assert_eq!(
            Assignment::from_typed_assigns(OS_MINT, &declarative, 1),
            None
        );
        assert_eq!(
            Assignment::from_typed_assigns(OS_ASSET, &declarative, 0),
            None
        );
    }
}
