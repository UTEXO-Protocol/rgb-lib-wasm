export interface SignOptions {
    trustWitnessUtxo?: boolean;
    assumeHeight?: number | null;
    allowAllSighashes?: boolean;
    tryFinalize?: boolean;
    signWithTapInternalKey?: boolean;
    allowGrinding?: boolean;
}

/**
 * A versioned key-value store for the wallet backup. Each method may return a promise.
 * - A version is between 1 and 2^53-1. The library passes it as a BigInt, and the store returns a
 *   BigInt or a safe-integer Number. The library refuses a larger version.
 * - `read` returns null when the key is absent.
 * - `write` without `expectedVersion` creates the key and fails with a conflict when the key exists.
 * - `write` with `expectedVersion` writes only when the stored version is equal to it. Otherwise it
 *   fails with a conflict, also when the key is absent. It returns the new version: greater than
 *   `expectedVersion`, or 1 or more for a create. The library refuses any other numbering.
 * - `remove` with `version` removes only that version and fails with a conflict otherwise.
 *   Without `version` it removes the key, and an absent key is not an error.
 * - `list` returns the keys of the namespace.
 * To signal a conflict, throw an object with `code` equal to "CONFLICT".
 * The library keeps each wallet backup at key "wallet/<fingerprint>/<network>" of namespace "backup".
 */
export interface BackupStore {
    read(namespace: string, key: string): { value: Uint8Array; version: number | bigint } | null | Promise<{ value: Uint8Array; version: number | bigint } | null>;
    write(namespace: string, key: string, value: Uint8Array, expectedVersion?: bigint): number | bigint | Promise<number | bigint>;
    remove(namespace: string, key: string, version?: bigint): void | Promise<void>;
    list(namespace: string): string[] | Promise<string[]>;
}

export type AssetSchema = "Nia" | "Uda" | "Cfa" | "Ifa" | "Bfa";

export interface AssignmentsCollection {
    fungible: bigint;
    nonFungible: boolean;
    inflation: bigint;
    link: boolean;
    mint: bigint;
}

export type TransferStatus =
    | "Initiated"
    | "WaitingCounterparty"
    | "WaitingSafeHeight"
    | "WaitingBroadcast"
    | "WaitingConfirmations"
    | "Settled"
    | "Failed";

/** The variant of an error: `code` names it, and the other properties are its fields. */
export type RgbLibErrorVariant =
    | {
        code:
        | "Aborted"
        | "AllocationsAlreadyAvailable"
        | "BackupNotFound"
        | "BitcoinNetworkMismatch"
        | "CannotAbortPendingVanillaTx"
        | "CannotChangeOnline"
        | "CannotDeleteBatchTransfer"
        | "CannotEstimateFees"
        | "CannotFailBatchTransfer"
        | "CannotFinalizePsbt"
        | "CannotLinkToItself"
        | "ExpirationInvalid"
        | "FingerprintMismatch"
        | "HashMismatch"
        | "InvalidContentSignature"
        | "InvalidEndpointAuthSignature"
        | "InvalidProxyAuthSignature"
        | "InvoiceExpired"
        | "InvoiceNotReserved"
        | "InvoiceQuotaExceeded"
        | "NoMedia"
        | "OperationExpired"
        | "OperationNotFound"
        | "InexistentDataDir"
        | "InsufficientAllocationSlots"
        | "InvalidAmountZero"
        | "InvalidAssignment"
        | "InvalidBitcoinKeys"
        | "InvalidBackup"
        | "InvalidConsignment"
        | "InvalidContract"
        | "InvalidEstimationBlocks"
        | "InvalidExpiration"
        | "InvalidFascia"
        | "InvalidFingerprint"
        | "InvalidRecipientMap"
        | "InvalidRecipientID"
        | "InvalidRecipientNetwork"
        | "InvalidTxid"
        | "InvalidVanillaKeychain"
        | "LastMintRight"
        | "NoBurnAmount"
        | "NoClaimResolver"
        | "NoConsignment"
        | "NoInflationAmounts"
        | "NoIssuanceAmounts"
        | "NoMaxAllocationsPerUtxo"
        | "NoMintRights"
        | "NoReceiveAmount"
        | "NoRejectListResolver"
        | "NoSupportedSchemas"
        | "NoValidTransportEndpoint"
        | "Offline"
        | "OnlineNeeded"
        | "OutputBelowDustLimit"
        | "ProxyDraining"
        | "ProxyTooManyMedia"
        | "ProxyTxAlreadyReleased"
        | "RecipientIDAlreadyUsed"
        | "RecipientIDDuplicated"
        | "SendCancelled"
        | "SignedTxCleared"
        | "TooHighInflationAmounts"
        | "TooHighIssuanceAmounts"
        | "TooManySignaturesInPsbt"
        | "TransferIDDeleted"
        | "TransferIDInUse"
        | "UnsupportedTransportType"
        | "WatchOnly"
        | "WrongPassword";
    }
    | {
        code:
        | "BackupStoreError"
        | "BackupStoreVersionConflict"
        | "CannotProvideOutOfBandAck"
        | "CannotProvideOutOfBandConsignment"
        | "CannotReuseAddress"
        | "ConsignmentValidationFailed"
        | "Database"
        | "DuplicateProxyAuthKey"
        | "FailedBdkSync"
        | "FailedBroadcast"
        | "FailedIssuance"
        | "IO"
        | "Inconsistency"
        | "InvalidEncryptedBlob"
        | "Indexer"
        | "Internal"
        | "InvalidAddress"
        | "InvalidAttachments"
        | "InvalidBeforeBlock"
        | "InvalidColoringInfo"
        | "InvalidBurnReason"
        | "InvalidDetails"
        | "InvalidElectrum"
        | "InvalidEvmContractAddress"
        | "InvalidEvmChain"
        | "InvalidEvmRpcUrl"
        | "InvalidFeeRate"
        | "InvalidIndexer"
        | "InvalidInvoice"
        | "InvalidMnemonic"
        | "InvalidName"
        | "InvalidPrecision"
        | "InvalidProxyAuthKey"
        | "InvalidPsbt"
        | "InvalidPubkey"
        | "InvalidQuota"
        | "InvalidRecipientData"
        | "InvalidRejectList"
        | "InvalidRejectListUrl"
        | "InvalidTicker"
        | "InvalidTransportEndpoint"
        | "InvalidTransportEndpoints"
        | "Network"
        | "Proxy"
        | "ProxyCannotChange"
        | "PsbtInspection"
        | "RejectListService"
        | "RestClientBuild"
        | "RgbInspection"
        | "UnsupportedAddressReuse"
        | "VssAuth"
        | "InvalidArgument";
        details: string;
    }
    | { code: "AssetAlreadyKnown"; assetId: string }
    | { code: "AssetIdMismatch"; expected: string; actual: string }
    | { code: "AssetNotFound"; assetId: string }
    | { code: "BatchTransferNotFound"; idx: number }
    | { code: "CannotEndTransfer"; txid: string }
    | { code: "CannotUseSchemaOnMainnet"; assetSchema: AssetSchema }
    | { code: "ConsignmentRejected"; opouts: string[] }
    | { code: "EvmChainIdMismatch"; expected: bigint; actual: bigint }
    | { code: "EmptyFile"; filePath: string }
    | { code: "FileAlreadyExists"; path: string }
    | { code: "FileTooLarge"; maxSize: bigint }
    | { code: "InexistentWalletManifest"; path: string }
    | { code: "InsufficientAssignments"; assetId: string; available: AssignmentsCollection }
    | { code: "InsufficientBitcoins"; needed: bigint; available: bigint }
    | { code: "InvalidBitcoinNetwork"; network: string }
    | { code: "InvalidContractId"; contractId: string }
    | { code: "InvalidFilePath"; filePath: string }
    | { code: "InvalidLinkedContract"; contractId: string; details: string }
    | { code: "InvalidProxyProtocol"; version: string }
    | { code: "InvalidWitnessVersion"; witnessVersion: string }
    | { code: "MaxFeeExceeded"; txid: string }
    | { code: "MinFeeNotMet"; txid: string }
    | { code: "MintLockExpired"; opid: string; beforeBlock: bigint }
    | { code: "MintLockNotFound"; opid: string }
    | { code: "MissingTransferArtifacts"; txid: string }
    | { code: "NoEvmRpcUrl"; chainId: bigint }
    | { code: "OffchainTxidNotFound"; txid: string }
    | { code: "ProxyHttpError"; endpoint: string; status: number }
    | { code: "ProxyInvalidResponse"; endpoint: string; details: string }
    | { code: "ProxyJsonRpcError"; endpoint: string; jsonRpcCode: number; details: string }
    | { code: "ProxyTimeout"; endpoint: string; details: string }
    | { code: "ProxyUnreachable"; endpoint: string; details: string }
    | { code: "UnknownLinkedContract"; contractId: string }
    | { code: "UnknownRgbSchema"; schemaId: string }
    | { code: "UnknownTransfer"; txid: string }
    | { code: "UnsupportedBackupVersion"; version: string }
    | { code: "UnsupportedBurn"; assetSchema: AssetSchema }
    | { code: "UnsupportedMint"; assetSchema: AssetSchema }
    | { code: "UnsupportedInflation"; assetSchema: AssetSchema }
    | { code: "UnsupportedLayer1"; layer1: string }
    | { code: "UnsupportedLink"; assetSchema: AssetSchema }
    | { code: "UnsupportedSchema"; assetSchema: AssetSchema }
    | { code: "UnsupportedWalletManifestVersion"; version: string }
    | { code: "WalletDirAlreadyExists"; path: string }
    | { code: "WalletSettingMismatch"; setting: string; expected: string; provided: string }
    | { code: "WrongOperation"; txid: string };

/** An error the library throws. `name` and `code` hold the variant, and `message` its text. */
export type RgbLibError = Error & RgbLibErrorVariant;

export interface RefreshedTransfer {
    updatedStatus: TransferStatus | null;
    failure: RgbLibError | null;
}

/** The refreshed transfers by batch transfer index. */
export type RefreshResult = Map<number, RefreshedTransfer>;

export interface BackupStoreInfo {
    backupExists: boolean;
    serverVersion: bigint | null;
    backupRequired: boolean;
    lastBackupError: RgbLibError | null;
}

// Records. A result type has the Rust name. Its argument form, when it differs, is `<Name>Input`.

export type BitcoinNetwork = "Mainnet" | "Testnet" | "Testnet4" | "Signet" | "Regtest" | "SignetCustom";
export type WitnessVersion = "SegWitV0" | "Taproot";
export type DatabaseType = "Sqlite";
export type Encryption = "Required" | "Unsupported" | "Optional";
export type ReceiveAmountPolicy = "Whatever" | "Exact" | "AtLeast";
export type TransportType = "JsonRpc";
export type RecipientType = "Blind" | "Witness";
export type IndexerProtocol = "Esplora";
export type IndexerConfig = { Esplora: { url: string } };
export type TransferKind = "Issuance" | "ReceiveBlind" | "ReceiveWitness" | "Send" | "Inflation" | "Burn" | "Link" | "Mint";
export type TransactionType = "RgbSend" | "Drain" | "CreateUtxos" | "SendBtc" | "Incoming";
export type WalletTransactionType = "CreateUtxos" | "Drain" | "SendBtc";
export type RefreshTransferStatus = "WaitingCounterparty" | "WaitingSafeHeight" | "WaitingBroadcast" | "WaitingConfirmations";
export type TypeOfAssignment = "Asset" | "InflationRight" | "LinkRight" | "MintRight";
export type TypeOfTransition = "Inflate" | "Transfer" | "Burn" | "Link" | "Mint" | "TransferInflation" | "TransferLink" | "Propagate";
export type CloseMethod = "OpretFirst" | "TapretFirst";
export type AssetFilter = "AnyOrNone" | "None" | { Id: string };
export type TransferScope = "All" | { Txid: string } | { BatchTransfer: number };
export type BundleFilter = "All" | "Terminals" | { Witness: string };
export type SyncKeychain = "Colored" | { Vanilla: { lookback: number } };
export type SyncStrategy = "FullScan" | "FullSync" | "FastSync";

export type Assignment =
    | { Fungible: bigint }
    | "NonFungible"
    | { InflationRight: bigint }
    | "LinkRight"
    | "MintRight"
    | "Any";
export type AssignmentInput =
    | { Fungible: bigint | number }
    | "NonFungible"
    | { InflationRight: bigint | number }
    | "LinkRight"
    | "MintRight"
    | "Any";

export interface WalletData {
    dataDir: string;
    bitcoinNetwork: BitcoinNetwork;
    databaseType: DatabaseType;
    maxAllocationsPerUtxo: number;
    supportedSchemas: AssetSchema[];
    allowRecklessSchemas: boolean;
    addressReuseVanilla: boolean;
    addressReuseColoredAuto: boolean;
}
export interface WalletDataInput {
    dataDir: string;
    bitcoinNetwork: BitcoinNetwork;
    databaseType: DatabaseType;
    maxAllocationsPerUtxo: number | bigint;
    supportedSchemas: AssetSchema[];
    allowRecklessSchemas: boolean;
    addressReuseVanilla?: boolean;
    addressReuseColoredAuto?: boolean;
}

export interface SinglesigKeys {
    accountXpubVanilla: string;
    accountXpubColored: string;
    vanillaKeychain: number | null;
    masterFingerprint: string;
    mnemonic: string | null;
    witnessVersion: WitnessVersion;
}
export interface SinglesigKeysInput {
    accountXpubVanilla: string;
    accountXpubColored: string;
    vanillaKeychain: number | bigint | null;
    masterFingerprint: string;
    mnemonic?: string | null;
    witnessVersion?: WitnessVersion;
}

export interface Keys {
    mnemonic: string;
    xpub: string;
    accountXpubVanilla: string;
    accountXpubColored: string;
    masterFingerprint: string;
    witnessVersion: WitnessVersion;
}

export interface WalletDescriptors {
    colored: string;
    vanilla: string;
}

export interface Online {
    id: bigint;
}

export interface EvmChain {
    rpcUrl: string;
    minMintLockBlocks: bigint | number;
    maxMintLockBlocks: bigint | number;
}

export interface OnlineOptions {
    indexerConfig: IndexerConfig;
    skipConsistencyCheck: boolean;
    vanillaSyncLookback: number;
    failedWitnessReceiveGraceSecs: number;
    proxyAuthKeys: Record<string, string>;
    /** The EVM chains by chain ID. It must be a `Map`. */
    evmChains: Map<bigint | number, EvmChain>;
}

export interface SyncOptions {
    keychain: SyncKeychain;
    strategy: SyncStrategy;
}

export interface Balance {
    settled: bigint;
    future: bigint;
    spendable: bigint;
}

export interface BtcBalance {
    vanilla: Balance;
    colored: Balance;
}

export interface Media {
    filePath: string;
    digest: string;
    mime: string;
}

export interface EmbeddedMedia {
    mime: string;
    data: Uint8Array;
}

export interface ProofOfReserves {
    utxo: Outpoint;
    proof: Uint8Array;
}

export interface Token {
    index: number;
    ticker: string | null;
    name: string | null;
    details: string | null;
    embeddedMedia: EmbeddedMedia | null;
    media: Media | null;
    attachments: Record<string, Media>;
    reserves: ProofOfReserves | null;
}

export interface TokenLight extends Omit<Token, "embeddedMedia" | "reserves"> {
    embeddedMedia: boolean;
    reserves: boolean;
}

export interface RgbEvmContractInfo {
    chainId: bigint;
    address: string;
}
export type RgbBridgeLocationInfo = { Evm: RgbEvmContractInfo };
export type RgbRejectListInfo = { Url: string } | { Evm: RgbEvmContractInfo };

interface AssetCommon {
    assetId: string;
    ticker: string;
    name: string;
    details: string | null;
    precision: number;
    timestamp: bigint;
    addedAt: bigint;
    balance: Balance;
    media: Media | null;
}

export interface AssetNIA extends AssetCommon {
    issuedSupply: bigint;
}

export interface AssetUDA extends AssetCommon {
    token: TokenLight | null;
}

export interface AssetCFA extends Omit<AssetCommon, "ticker"> {
    issuedSupply: bigint;
}

export interface AssetIFA extends Omit<AssetCommon, "ticker"> {
    ticker: string | null;
    initialSupply: bigint;
    maxSupply: bigint;
    knownCirculatingSupply: bigint;
    rejectList: RgbRejectListInfo | null;
}

export interface AssetBFA extends Omit<AssetCommon, "ticker"> {
    ticker: string | null;
    knownCirculatingSupply: bigint;
    bridgeLocation: RgbBridgeLocationInfo;
    rejectList: RgbRejectListInfo | null;
}

export interface Assets {
    nia: AssetNIA[] | null;
    uda: AssetUDA[] | null;
    cfa: AssetCFA[] | null;
    ifa: AssetIFA[] | null;
    bfa: AssetBFA[] | null;
}

export interface Metadata {
    assetSchema: AssetSchema;
    initialSupply: bigint;
    maxSupply: bigint;
    knownCirculatingSupply: bigint;
    timestamp: bigint;
    name: string;
    precision: number;
    ticker: string | null;
    details: string | null;
    token: Token | null;
    bridgeLocation: RgbBridgeLocationInfo | null;
    rejectList: RgbRejectListInfo | null;
    linkedFromContract: string | null;
    linkedToContract: string | null;
}

export interface ExportedContract {
    contract: Uint8Array;
    media: Uint8Array[];
}

export interface Outpoint {
    txid: string;
    vout: number;
}

export interface TransferTransportEndpoint {
    endpoint: string;
    transportType: TransportType;
    used: boolean;
}

export interface Transfer {
    idx: number;
    batchTransferIdx: number;
    createdAt: bigint;
    updatedAt: bigint;
    status: TransferStatus;
    requestedAssignment: Assignment | null;
    receiveAmountPolicy: ReceiveAmountPolicy | null;
    assignments: Assignment[];
    kind: TransferKind;
    txid: string | null;
    recipientId: string | null;
    receiveUtxo: Outpoint | null;
    changeUtxos: Outpoint[];
    expirationTimestamp: bigint | null;
    transportEndpoints: TransferTransportEndpoint[];
    senderTransportEndpoint: string | null;
    invoiceString: string | null;
    psbt: Uint8Array | null;
    burnReason: string | null;
}

export interface Utxo {
    outpoint: Outpoint;
    btcAmount: bigint;
    colorable: boolean;
    exists: boolean;
    derivationIndex: number | null;
}

export interface RgbAllocation {
    assetId: string | null;
    assignment: Assignment;
    settled: boolean;
}

export interface RejectedAllocation {
    outpoint: Outpoint;
    assignment: Assignment;
}

export interface Unspent {
    utxo: Utxo;
    rgbAllocations: RgbAllocation[];
    pendingBlinded: number;
}

export interface BlockTime {
    height: number;
    timestamp: bigint;
}

export interface Transaction {
    transactionType: TransactionType;
    txid: string;
    received: bigint;
    sent: bigint;
    fee: bigint;
    confirmationTime: BlockTime | null;
}

export interface PendingVanillaTx {
    txid: string;
    type: WalletTransactionType;
}

export interface PsbtInputInfo {
    outpoint: Outpoint;
    amountSat: bigint;
    isMine: boolean;
}

export interface PsbtOutputInfo {
    address: string | null;
    scriptPubkeyHex: string;
    amountSat: bigint;
    isOpReturn: boolean;
    isMine: boolean;
}

export interface PsbtInspection {
    txid: string;
    inputs: PsbtInputInfo[];
    outputs: PsbtOutputInfo[];
    totalInputSat: bigint;
    totalOutputSat: bigint;
    feeSat: bigint | null;
    signatureCount: number;
    sizeVbytes: bigint;
}

export interface Opout {
    opid: string;
    assignmentType: TypeOfAssignment;
    index: number;
}

export interface RgbInputInfo {
    opout: Opout;
    vin: number | null;
    assignment: Assignment | null;
}

export interface RgbOutputInfo {
    txid: string | null;
    vout: number | null;
    blinding: bigint | null;
    assignment: Assignment;
    isConcealed: boolean;
    recipientId: string | null;
    /** Whether the output is the wallet's, or null without a wallet. An output on a spent outpoint is not the wallet's, also if this PSBT spends it. The wallet learns of spends from its own broadcasts and from outputs that a sync first records. A spend made elsewhere of a known outpoint still reports it as the wallet's. */
    isOurs: boolean | null;
    isTerminal: boolean | null;
}

export type TransitionGlobal =
    | { IssuedSupply: bigint }
    | { BurnedAsset: bigint }
    | { BurnedInflation: bigint }
    | { BurnReason: string }
    | { LinkedToContract: string };

export type TransitionMetadata = { AllowedInflation: bigint } | { BeforeBlock: bigint };

export interface RgbTransitionInfo {
    type: TypeOfTransition;
    opid: string;
    inputs: RgbInputInfo[];
    outputs: RgbOutputInfo[];
    globals: TransitionGlobal[];
    metadata: TransitionMetadata[];
}

export interface RgbOperationInfo {
    assetId: string;
    committedTransitionCount: number;
    committedInputCount: number;
    transitions: RgbTransitionInfo[];
    checkedSchema: AssetSchema | null;
}

export interface RgbInspection {
    txid: string;
    closeMethod: CloseMethod;
    commitmentHex: string;
    operations: RgbOperationInfo[];
}

export interface RgbMediaInfo {
    digest: string;
    mime: string;
}

export interface RgbGenesisInfo {
    chainNet: string;
    timestamp: bigint;
    issuer: string;
    name: string;
    ticker: string | null;
    details: string | null;
    precision: number;
    issuedSupply: bigint | null;
    maxSupply: bigint | null;
    linkedFromContract: string | null;
    bridgeLocation: RgbBridgeLocationInfo | null;
    rejectList: RgbRejectListInfo | null;
    media: RgbMediaInfo[];
    outputs: RgbOutputInfo[];
}

export interface ConsignmentInspection {
    consignmentId: string;
    version: number;
    isTransfer: boolean;
    assetId: string;
    assetSchema: AssetSchema;
    genesis: RgbGenesisInfo;
    witnesses: RgbInspection[];
}

export interface ReceiveData {
    invoice: string;
    recipientId: string;
    expirationTimestamp: bigint;
    batchTransferIdx: number;
    publicKey: string;
    address: string | null;
}

export interface WitnessDataInput {
    amountSat: bigint | number;
    blinding?: bigint | number | null;
}

export interface RecipientInput {
    recipientId: string;
    witnessData?: WitnessDataInput | null;
    assignment: AssignmentInput;
    transportEndpoints: string[];
    publicKey?: string | null;
    encryption: Encryption;
    expirationTimestamp?: bigint | number | null;
}

export interface RefreshFilter {
    status: RefreshTransferStatus;
    incoming: boolean;
}

export interface OperationResult {
    txid: string;
    batchTransferIdx: number;
    entropy: bigint;
}

interface FasciaDetails {
    fascia: Uint8Array;
    minConfirmations: number;
    entropy: bigint;
}
export interface SendDetails extends FasciaDetails {
    isDonation: boolean;
}
export interface BurnDetails extends FasciaDetails {
    burnReason: string | null;
}
export type LinkDetails = FasciaDetails;
export type InflateDetails = FasciaDetails;
export interface MintDetails extends FasciaDetails {
    opid: string;
}

interface BeginResult<D> {
    psbt: string;
    batchTransferIdx: number | null;
    details: D;
}
export type SendBeginResult = BeginResult<SendDetails>;
export type BurnBeginResult = BeginResult<BurnDetails>;
export type LinkBeginResult = BeginResult<LinkDetails>;
export type InflateBeginResult = BeginResult<InflateDetails>;
export type MintBeginResult = BeginResult<MintDetails> & { batchTransferIdx: number };

export interface ReceivedMint {
    opid: string;
    lockId: string;
    amount: bigint;
    beforeBlock: bigint;
    evmChainId: bigint;
    bridgeContract: string;
}

export interface InvoiceData {
    recipientId: string;
    assetSchema: AssetSchema | null;
    assetId: string | null;
    assignment: Assignment;
    assignmentName: string | null;
    network: BitcoinNetwork;
    expirationTimestamp: bigint | null;
    transportEndpoints: string[];
    publicKey: string | null;
    encryption: Encryption;
    unknownQueryParams: Record<string, string>;
}

export interface WitnessWithoutProof {
    txid: string;
    details: string;
}

export interface SpvProofFill {
    withoutProof: WitnessWithoutProof[];
    rewritten: boolean;
    /** The consignment with the added proofs, or null when nothing changed. */
    consignment: Uint8Array | null;
}

export interface ValidationOptions {
    bitcoinNetwork: BitcoinNetwork;
    /** TXID of a witness to take from the consignment. It can be unbroadcast. */
    offchainTxid?: string | null;
    /** ID of the asset the consignment must be for. */
    expectedAssetId?: string | null;
    /** The bundles to inspect after the consignment is valid, as in inspectConsignment. */
    inspect?: BundleFilter | null;
}

export type WitnessValidationStatus =
    /** Hash of the block the SPV proof proves the witness in, or null. */
    | { mined: { height: number; timestamp: bigint; blockHash: string | null } }
    | "tentative"
    | "ignored"
    | "archived";

export interface ValidatedWitness {
    txid: string;
    status: WitnessValidationStatus;
    fromConsignment: boolean;
}

export type ValidationWarning =
    | { unsafeHistory: { txids: string[] } }
    | { invalidSpvProof: { bundleId: string; txid: string } }
    | { other: { details: string } };

export interface ConsignmentValidation {
    consignmentId: string;
    isTransfer: boolean;
    assetId: string;
    assetSchema: AssetSchema;
    safeHeight: number | null;
    witnesses: ValidatedWitness[];
    warnings: ValidationWarning[];
    /** Inspection of the validated consignment, or null when not requested. */
    inspection: ConsignmentInspection | null;
}
