# rgb-lib-wasm

A WebAssembly port of [rgb-lib](https://github.com/RGB-Tools/rgb-lib) for managing RGB protocol wallets in the browser.

> **Beta Software** — This library is under active development and has not been audited.
> APIs may change without notice between versions. Use at your own risk.

## What it does

rgb-lib-wasm lets you issue, send, and receive RGB assets from a web browser. It replaces the native Rust dependencies (filesystem, SQLite, TCP sockets) with browser-compatible alternatives:

- **In-memory database** with IndexedDB persistence
- **Esplora indexer** over HTTP
- **Encrypted backup** to a local file or a remote VSS server

Supported asset types:
- **NIA** (Non-Inflatable Asset)
- **UDA** (Unique Digital Asset)
- **CFA** (Collectible Fungible Asset)
- **IFA** (Inflatable Fungible Asset)
- **BFA** (Bridged Fungible Asset): issue, send, receive, burn and mint.

## Prerequisites

- Rust 1.94.0+ with the `wasm32-unknown-unknown` target
- [wasm-pack](https://rustwasm.github.io/wasm-pack/) 0.14+

```bash
rustup target add wasm32-unknown-unknown
cargo install wasm-pack@0.14.0
```

## Building

```bash
cd bindings/wasm
./build.sh
```

This produces the `pkg/` directory containing an npm-ready package (`rgb_lib_wasm_bindings.js`, its `.d.ts` types, and the `.wasm` binary).

### Trying the examples

```bash
cd bindings/wasm
python3 -m http.server 8000
# Open http://localhost:8000/examples/index.html
```

The `examples/` folder contains interactive pages that cover the full API, split by topic:

| Page | Description |
|------|-------------|
| [`index.html`](bindings/wasm/examples/index.html) | Quick start guide + automated "Run All" flow |
| [`wallet.html`](bindings/wasm/examples/wallet.html) | Key management, wallet creation, go online, fund, create UTXOs, wallet state queries, fee estimation |
| [`bitcoin.html`](bindings/wasm/examples/bitcoin.html) | Send BTC, drain wallet, PSBT sign/finalize utilities |
| [`rgb.html`](bindings/wasm/examples/rgb.html) | Issue NIA/IFA, blind/witness receive, send RGB, inflate IFA, refresh/fail/delete transfers |
| [`backup.html`](bindings/wasm/examples/backup.html) | Local encrypted backup, VSS cloud backup, check proxy URL, error handling tests |

All pages share `examples/lib/shared.js` (WASM init, helpers, regtest utilities). Each page is self-contained with its own wallet setup section. Online operations (funding, sending, etc.) require the regtest Docker services — see [DEV-ENVIRONMENT.md](DEV-ENVIRONMENT.md) for setup.

## Usage

```javascript
import init, {
  generateKeys, restoreKeys, checkProxyUrl, checkIndexerUrl, maxExpirationSecs,
  validateConsignment, inspectConsignment, inspectFascia, fillSpvProofs,
  restoreBackup, Wallet, Invoice, RecipientInfo, TransportEndpoint, Address,
} from '@utexo/rgb-lib-wasm'; // or './pkg/rgb_lib_wasm_bindings.js' after a local build

await init();
```

### Errors, numbers, bytes and maps

- Every call throws a JS `Error`. Its `name` and `code` hold the variant, for example
  `"InsufficientAssignments"`, and its other properties are the variant fields in camelCase. An
  argument the binding cannot read gives `code: "InvalidArgument"` with `details`. `refresh`
  failures and `lastSaveError()` have the same shape. The `.d.ts` declares the error as
  `RgbLibError`, a union keyed on `code`.
- A 64-bit argument is a BigInt or a safe-integer Number, also inside records and in the
  `BackupStore` versions. A string is refused. A 64-bit result is always a BigInt.
- `psbt` in a transfer, `details.fascia` and the backup keys are `Uint8Array`.
- A map with integer keys is a `Map`: the `refresh` result and `evmChains`. `goOnline` refuses
  `evmChains` when it is not a `Map`. A map with string keys is a plain object.
- A missing value is `null`.

### Key generation

```javascript
const keys = generateKeys('Regtest', 'Taproot');
// keys: { mnemonic, xpub, accountXpubVanilla, accountXpubColored, masterFingerprint, witnessVersion }

const restored = restoreKeys('Regtest', keys.mnemonic, 'Taproot');
```

### Creating a wallet

```javascript
const walletData = {
  dataDir: ':memory:',
  bitcoinNetwork: 'Regtest',
  databaseType: 'Sqlite',
  maxAllocationsPerUtxo: 5,
  supportedSchemas: ['Nia', 'Ifa'],
  allowRecklessSchemas: false,
  addressReuseVanilla: false,
  addressReuseColoredAuto: false,
};
const walletKeys = {
  accountXpubVanilla: keys.accountXpubVanilla,
  accountXpubColored: keys.accountXpubColored,
  masterFingerprint: keys.masterFingerprint,
  witnessVersion: keys.witnessVersion,
  mnemonic: keys.mnemonic,
  vanillaKeychain: null,
};

// create() opens the wallet stored under <dataDir>/<masterFingerprint>, or creates one
// In an app, open it under a Web Lock: see "Use a wallet from one place at a time"
const wallet = await Wallet.create(walletData, walletKeys);
```

On `Mainnet`, a wallet that supports `Ifa` or `Bfa` fails with `Cannot use <schema> schema on mainnet`.
Set `allowRecklessSchemas: true` to allow it. The wallet then logs a warning.
The field is optional and defaults to `false`. Other networks allow every schema.

#### Address reuse

- `addressReuseVanilla: true`: `getAddress` always returns the first vanilla address, and the bitcoin change of the wallet's transactions goes to it.
- `addressReuseColoredAuto: true`: the UTXOs of `createUtxos` and the change of RGB operations go to the first colored address. The wallet registers them before broadcast, so they are usable at once.
- Both fields are optional and default to `false`. Reuse links the wallet's payments on-chain.
- They are fixed when the wallet is created. A snapshot or backup with another value fails with code `WalletSettingMismatch`.
  In JavaScript, `create` and `restoreFromStore` reject with a message that starts with `Wallet setting '<setting>' cannot be changed`.

### Use a wallet from one place at a time

Use each wallet from one place at a time. These uses are not supported:

- the same wallet open in two tabs, windows or workers
- two `Wallet` objects on the same stored wallet (the same `dataDir` and `masterFingerprint`)
- a call on a `Wallet` object that starts before its previous async call settles
- a `restoreBackup` while the wallet it restores is open or opening elsewhere

They can corrupt the stored wallet state and lose assets.
Native rgb-lib refuses a second instance of a wallet with a directory lock.
This library does not prevent it. The app must make sure that it cannot happen.

Hold a [Web Lock](https://developer.mozilla.org/en-US/docs/Web/API/Web_Locks_API) on the wallet from before it opens until the app is done with it.
Use the same lock name for every `Wallet.create`, `Wallet.load` and `restoreBackup` of the wallet.
`navigator.locks` exists only in a secure context (HTTPS or localhost).

```javascript
// "wallets" and "wallets/" are the same data directory, so they must give the same name.
const dir = walletData.dataDir.replace(/\/$/, '');
const name = `rgb-lib-wasm:${dir}/${walletKeys.masterFingerprint}`;

// The browser holds the lock until the callback settles. A second request waits.
await navigator.locks.request(name, async () => {
  const wallet = await Wallet.create(walletData, walletKeys);
  try {
    // Resolves only when the app is done with the wallet and all its calls have settled.
    await runWallet(wallet);
  } finally {
    // Some calls return before they write their save. Keep the lock until all saves are written.
    await wallet.flush();
  }
});
```

### Persistence ordering

`Wallet.create()` and Rust `Wallet::new()` open the wallet stored under
`<dataDir>/<masterFingerprint>`, or create one. They finish IndexedDB restoration
before returning. They return an error instead of silently starting from fresh
state when a stored snapshot cannot be read or decoded. A stored wallet of
another network gives `BitcoinNetworkMismatch`.

Rust `Wallet::flush()` and JavaScript `wallet.flush()` resolve only after the
IndexedDB read-write transaction commits. Persist dependent application state,
acknowledge accepted RGB funding, or broadcast a transaction that depends on an
RGB mutation only after the flush succeeds. A failed flush leaves the current
in-memory wallet state intact and can be retried. A flush that writes nothing
fails. A wallet saves over a stored snapshot only if it loaded that snapshot
or wrote it itself.

Every save and backup stores the wallet settings and public keys, without the
mnemonic. `create` and `restoreFromStore` refuse a
changed vanilla keychain, account xpub, `addressReuseVanilla` or
`addressReuseColoredAuto` with `WalletSettingMismatch`.
`restoreFromStore` refuses a backup of another network with
`BitcoinNetworkMismatch`.
`create` saves a new wallet, or changed settings, before it returns. It returns a
`Database` error if the save fails.

Every call that changes the wallet saves it. Saves are written in order, and
none is dropped. An async call returns after its save commits, and returns a
`Database` error if the save fails. `sync`, the listing calls that sync, `refresh`,
`fail_transfers` and the begins that sync first also save when they keep a
change and then fail. `backup` and `backup_to_store` save the backup time. A sync call
(`issue_asset_*`, `get_address`, `delete_transfers`) queues its save
and returns before the write. It returns a `Database` error when an earlier save
failed and no save since has committed. Its change stays in memory and its save
is queued again. Await `flush()` to know that the state is stored.
`backup` returns its bytes also when a save failed. `lastSaveError()` returns
the error of the last failed save, until a save commits.

A call that fails keeps the addresses it revealed and the TXs it broadcast, as
rgb-lib does. An async call saves them before it returns. When that save fails,
it returns a `Database` error that holds the call's error. A sync call queues the
save. rgb-lib writes a broadcast TX to disk at once, while the call runs. Here it
is saved when the call returns, because each save stores one snapshot of the
whole wallet.

`color_psbt_and_consume`, `consume_fascia`, `upsert_witness` and
`accept_transfer_consignment` await their save. When it fails, they return the `Database` error and put the RGB stock back
as it was before the call.

### Going online

```javascript
const online = await wallet.goOnline({ indexerConfig: { Esplora: { url: 'http://localhost:8094/regtest/api' } }, skipConsistencyCheck: true, failedWitnessReceiveGraceSecs: 604800, proxyAuthKeys: {}, vanillaSyncLookback: 20, evmChains: new Map() });
await wallet.sync(online, { keychain: 'Colored', strategy: 'FastSync' });
await wallet.sync(online, { keychain: { Vanilla: { lookback: 20 } }, strategy: 'FastSync' });
```

Each `goOnline` takes its `Online` `id` from a process-wide counter, so the handle of another wallet gives `CannotChangeOnline`.

### Creating UTXOs

RGB allocations live on UTXOs. Before issuing or receiving assets you need colored UTXOs:

```javascript
const unsignedPsbt = await wallet.createUtxosBegin(online, true, false, 5, 1000, 1n, false, false);
const signedPsbt = wallet.signPsbt(unsignedPsbt);
const count = await wallet.createUtxosEnd(online, signedPsbt);
```

With `exact` false, the wallet creates as many UTXOs as its funds allow and returns the count. With `exact` true, the wallet creates exactly the requested number of UTXOs of `size` sats. The funds must pay for all of them and the fee. If they do not, the call fails with `Insufficient bitcoin funds: needed '<sats>', available '<sats>'` before it signs anything. `needed` includes the fee. If no vanilla UTXO is free, `needed` is the amount one vanilla UTXO must hold. `available` is the sats of the vanilla UTXOs that no other operation reserves. A failed call reserves no input and records no pending operation. With `upTo`, the requested number is `num` less the UTXOs that can already take an allocation. If none are missing, the call fails with `Allocations already available` in both modes. With `dryRun`, `createUtxosBegin` checks an exact request in the same way. If the free vanilla UTXOs hold more than `u64::MAX` sats in total, the call fails with `Internal`. rgb-lib panics here, and its bindings turn the panic into an error. In a browser, a panic traps the module and loses the wallet object. Thus this library returns the error itself.

### Issuing assets

```javascript
// NIA (fixed supply)
const nia = wallet.issueAssetNia('TICK', 'My Token', 0, [1000]);

// IFA (inflatable supply)
const ifa = wallet.issueAssetIfa('IFAT', 'Inflatable', 0, [1000], [500], undefined, false, null, false);
```

### Sending RGB assets

`send`, `sendBtc`, `inflate`, `createUtxos` and `drainTo` sign with the wallet keys in one call. For a separate signer, use the three-step PSBT workflow: **begin** (build unsigned PSBT) → **sign** → **end** (broadcast).

```javascript
const invoiceData = new Invoice(invoiceString).invoiceData();
const recipientMap = {
  [assetId]: [{
    recipientId: invoiceData.recipientId,
    witnessData: { amountSat: 1000n, blinding: null },
    assignment: { Fungible: 100n },
    transportEndpoints: ['rpc://localhost:3000/json-rpc'],
    // from the invoice: its `pk` and `enc` fields and its expiration
    publicKey: invoiceData.publicKey,
    encryption: invoiceData.encryption,
    expirationTimestamp: invoiceData.expirationTimestamp,
  }]
};
// the sender's own proxy, where the recipients post their ACK and get the signed TX from.
// Only a recipient with transport endpoints needs it: pass null when all recipients are out-of-band.
const senderEndpoint = 'rpc://localhost:3000/json-rpc';
const begin = await wallet.sendBegin(online, recipientMap, false, 1n, 1, Math.floor(Date.now() / 1000) + 3600, senderEndpoint, null, false);
// begin: { psbt, batchTransferIdx, details }; dryRun = true saves nothing and gives batchTransferIdx null
const signed = wallet.signPsbt(begin.psbt);
const result = await wallet.sendEnd(online, signed);
// result: { txid, batchTransferIdx, entropy }
```

### Sending BTC

```javascript
const psbt = await wallet.sendBtcBegin(online, address, 50000n, 1n, false, false);
const signed = wallet.signPsbt(psbt);
const txid = await wallet.sendBtcEnd(online, signed);
```

### Receiving assets

```javascript
// Blind receive (UTXO-based)
// The wallet reserves the invoice on its proxies, so it takes the Online object.
// With no transport endpoints ([]) the receive is out-of-band: online can be null.
// The last two arguments are the encryption preference and the quota.
// Encryption is 'Required' (default), 'Unsupported' or 'Optional'.
// The quota is the number of transfers (default 1). Above 1, it needs transport endpoints.
// The argument after the assignment is the receive amount policy: 'Whatever', 'Exact' or 'AtLeast'. 'Exact' and 'AtLeast' need a non-zero amount.
const blind = await wallet.blindReceive(online, null, 'Any', 'Whatever', Math.floor(Date.now() / 1000) + 86400, ['rpc://localhost:3000/json-rpc'], 1, null, null);
// blind: { invoice, recipientId, expirationTimestamp, batchTransferIdx, publicKey, address }

// Witness receive (address-based)
const witness = await wallet.witnessReceive(online, null, { Fungible: 100 }, 'Whatever', Math.floor(Date.now() / 1000) + 86400, ['rpc://localhost:3000/json-rpc'], 1, null, null);

// Witness receive that reuses the address of an earlier one (the last argument)
const again = await wallet.witnessReceive(online, null, { Fungible: 50 }, 'Whatever', Math.floor(Date.now() / 1000) + 86400, ['rpc://localhost:3000/json-rpc'], 1, null, null, witness.address);
```

A recipient with `transportEndpoints: []` is out-of-band. It needs no `publicKey` or `expirationTimestamp` (both are ignored), and its `witnessData.blinding` is the sender's choice (null gives a random one). The wallet contacts no proxy for it: the sender hands over the consignment (`getConsignment`), and the receiver calls `provideOutOfBandConsignment` with it. For a send that is not a donation, the sender then records the receiver's ACK with `provideOutOfBandAck`, which broadcasts the TX at the last ACK. A donation broadcasts at `sendEnd` and takes no ACK. Temporarily, a send that is not a donation cannot mix proxy and out-of-band recipients.

Rust callers can also give a consignment to `Wallet::accept_transfer_consignment(online, consignment, txid, vout, blinding)`. It takes the bytes in place of a path. It validates the transfer, checks the reject list and puts the transfer in the RGB stock only. It does not record a receive or an ACK. JavaScript does not export it, as the rgb-lib bindings do not.

A receive, and each recipient of a send, takes at most 1 transport endpoint. Each proxy enforces the invoice quota on its own. More endpoints fail with `Invalid transport endpoints: library supports at max 1 transport endpoints`.
An empty list (`[]`) selects the out-of-band exchange. The receive needs no proxy and no `online` (it can be `null`), and the wallet does not reserve the invoice. The consignment comes through `provideOutOfBandConsignment`.

`address` is the address a witness receive pays. It is `null` for a blind receive.
A witness receive can reuse a revealed colored address:
- Each receive has its own invoice. One batch cannot pay two invoices on the same address.
- It needs transport endpoints. Without them it fails with `Address reuse is not supported: <details>`.
- An address that is not a revealed colored address, or that an earlier out-of-band receive used, fails with `Cannot reuse address: <details>`.

An invoice with a quota above 1 is reusable: it can receive that number of transfers.
- A blind invoice can receive at most `maxAllocationsPerUtxo` transfers.
- `refresh` finds each payment on the proxies and creates one transfer for it.
- The wallet keeps the invoice, and the outputs it pays, until the proxies drop its transfers.
- A quota of 0, a quota above 1 with no transport endpoints, or a blind quota above the limit fails with `Invalid quota: <details>`.

A BFA mint claim is checked against the EVM bridge before validation, because the validator is synchronous and the browser fetches only asynchronously. The wallet reads the locks in order and stops where rgb-lib stops: at the first expired lock or the first failed read.

### Parsing invoices

```javascript
const invoice = new Invoice(invoiceString);
const data = invoice.invoiceData();
// data: { recipientId, assetSchema, assetId, assignment, assignmentName, network, expirationTimestamp, transportEndpoints, publicKey, encryption, unknownQueryParams }
// expirationTimestamp is a BigInt and unknownQueryParams is a plain object
const str = invoice.invoiceString(); // original string
```

### Querying wallet state

```javascript
const btcBalance = await wallet.getBtcBalance(online, false);
const assetBalance = wallet.getAssetBalance(assetId);
const metadata = wallet.getAssetMetadata(assetId);
// metadata: { assetSchema, name, ticker, precision, initialSupply, maxSupply, knownCirculatingSupply, timestamp, ... }
const assets = wallet.listAssets([]);              // all schemas
const transfers = wallet.listTransfers("AnyOrNone", "All"); // all transfers
const unspents = await wallet.listUnspents(online, false, false);
const transactions = await wallet.listTransactions(online, false);
const address = wallet.getAddress();
```

### Fee estimation

```javascript
const feeRate = await wallet.getFeeEstimation(online, 6); // target 6 blocks
```

### Draining the wallet

```javascript
const psbt = await wallet.drainToBegin(online, destinationAddress, 1n, false);
const signed = wallet.signPsbt(psbt);
const txid = await wallet.drainToEnd(online, signed);
```

### Inflating an IFA asset

```javascript
const { psbt } = await wallet.inflateBegin(online, assetId, [200], 1n, 1, false);
const signed = wallet.signPsbt(psbt);
const result = await wallet.inflateEnd(online, signed);
```

### Burning IFA or BFA units

```javascript
// the reason is optional: a hex-encoded 32-byte value, shown on the transfer as `burnReason`
const result = await wallet.burn(online, assetId, 50n, reason, 1n, 1);
```

`send`, `sendEnd`, `inflate`, `inflateEnd`, `burn`, `burnEnd` and `mintEnd` return `{ txid, batchTransferIdx, entropy }`,
where `entropy` is the MPC entropy of the commitment.
`inflateBegin` returns `{ psbt, batchTransferIdx, details: { fascia, minConfirmations, entropy } }`;
`batchTransferIdx` is null when `dryRun` is true.

### Local encrypted backup

Wallet state is encrypted with Scrypt + XChaCha20Poly1305 and returned as bytes:

```javascript
// Backup
const bytes = wallet.backup('my-password');
// bytes is a Uint8Array — save it as a file download

// Check if backup is needed
const needed = wallet.backupInfo(); // true if wallet changed since last backup

// Restore into a data directory that holds no wallet of this fingerprint,
// then open it. A directory that holds one gives WalletDirAlreadyExists.
// In an app, hold the wallet's Web Lock from before restoreBackup until the app is done
// with `restored`: see "Use a wallet from one place at a time"
await restoreBackup(bytes, 'my-password', dataDir);
const restored = await Wallet.load(dataDir, masterFingerprint, mnemonic);
```

### VSS cloud backup

[VSS](https://github.com/lightningdevkit/vss-server) (Versioned Storage Service) provides cloud backup with optimistic locking.
VSS backups are manual: nothing uploads on its own. The app checks `backupInfo()` and calls `backupToStore()`.

- The signing key signs the requests. The encryption key encrypts the backup. Derive them independently: with equal keys, each backup call fails.
- A restore needs both keys.
- The server URL must be `https`, or `http` on a loopback host.

```javascript
// Configure (each key is a 32-byte secp256k1 secret key in a Uint8Array; zero both after the call)
wallet.configureVssBackup('https://vss.example.com/vss', 'my-store-id', signingKey, encryptionKey);

// Upload the first backup, if the wallet has changes (returns null when none)
await wallet.ensureInitialBackup();

// Upload
if (wallet.backupInfo()) {
  const version = await wallet.backupToStore();
}

// Check status
const info = await wallet.backupStoreInfo();
// info: { backupExists, serverVersion, backupRequired, lastBackupError }

// Restore
await wallet.restoreFromStore();

// Disable
wallet.disableBackupStore();
```

#### Own backup store

An app can keep the backup in its own store instead of VSS. The store is a plain object with four
methods, each of which may return a promise:

```js
wallet.configureBackupStore(store, 'my-store', encryptionKey); // a Uint8Array(32)
await wallet.backupToStore();
```

- A version is between 1 and 2^53-1. It is a BigInt when the library passes it. The store returns a BigInt or a safe-integer Number. The library refuses a larger version.
- `read(namespace, key)` returns `{ value, version }`, or `null` when the key is absent.
- `write(namespace, key, value, expectedVersion?)` returns the new version: greater than
  `expectedVersion`, or 1 or more for a create. Without
  `expectedVersion` it creates the key. It throws an error with `code: 'CONFLICT'` when the key
  exists, or when the stored version is not `expectedVersion`.
- `remove(namespace, key, version?)` removes the key, only at `version` when it is set.
- `list(namespace)` returns the keys of the namespace.

The store receives only encrypted data. It must honour expected versions: the library relies on
them to never overwrite a newer backup. On a conflict, call
`restoreFromStore()` to take the stored backup; the library never overwrites it.
The backup of each wallet is at key `wallet/<fingerprint>/<network>` of namespace `backup`, so
one store keeps one backup per network.

### Transfer management

```javascript
const refreshResult = await wallet.refresh(online, null, [], false);
const failed = await wallet.failTransfers(online, null, false, false);
const deleted = wallet.deleteTransfers(null, false);
```

`refresh` returns a `Map` from batch transfer index to `{ updatedStatus, failure }`. A pending receive whose proxies answered with no transfer has no `failure`. When a proxy lookup fails and no other proxy has the transfer, `failure` names the kind: `ProxyUnreachable`, `ProxyTimeout`, `ProxyHttpError` (with a number `status`), `ProxyJsonRpcError` (with a number `jsonRpcCode`) or `ProxyInvalidResponse`. `failure` is an error as the calls throw it: `code` names the kind, and each kind has the proxy `endpoint`. All kinds except `ProxyHttpError` have `details`. `failure` and `updatedStatus` are `null` when they do not apply. The receive stays pending with its keys, and the next `refresh` tries again. `failTransfers` takes a failed lookup as no transfer, as rgb-lib does, so it can fail the receive while its proxy does not answer. A consignment that is not valid is refused, and its transfer becomes `Failed`.

`getConsignment(transferIdx)` takes the `idx` of a transfer from `listTransfers` and returns its consignment:

- A send, burn, link or mint gives the consignment the wallet sent.
- A blind or witness receive gives the consignment the wallet received and validated. It gives it while the receive is pending, also for a mint that waits for its lock, and after `Settled`.
- An issuance gives the contract.
- It gives `null` for an inflation, for a receive before its consignment arrives, and for a failed receive. A failed out-of-band receive gives the bytes it was given.
- An unknown `idx` fails.

### Stopping a call

```javascript
const controller = new AbortController();
await wallet.sync(online, { keychain: 'Colored', strategy: 'FullScan' }, controller.signal);
await wallet.refresh(online, null, [], false, AbortSignal.timeout(30000));
```

- Every call that fetches takes an `AbortSignal` as its last argument, except the `*End` calls and `provideOutOfBandAck`. When it fires, the call stops its requests.
- A one-shot call (`createUtxos`, `send`, `sendBtc`, `drainTo`, `inflate`, `burn`, `link`) stops only before its end step. After that, it returns the result of that step: success or its own error.
- `backupToStore` and `ensureInitialBackup` stop only before the upload. `restoreFromStore` stops only before it applies the backup.
- `failTransfers` fails no batch after the signal fires. It keeps the batches it handled when it made a proxy write, as `refresh` does.
- `blindReceive` and `witnessReceive` drop their local changes, but a proxy reservation they made stays.
- The promise rejects with code `Aborted` after the wallet is restored. The wallet can make the call again.
- A `refresh` that already broadcast a TX or wrote to a proxy keeps that change, as a failure at that point does.
- A `provideOutOfBandConsignment` that already broadcast a donation TX runs to the end.

### Utilities

```javascript
// Validate an RGB proxy server
await checkProxyUrl('http://localhost:3000/json-rpc');

// Validate an esplora indexer for the network, return its protocol ('Esplora')
const protocol = await checkIndexerUrl('http://localhost:8094/regtest/api', 'Regtest');

// Validate a consignment without a wallet. The offchainTxid witness comes from the consignment.
// The result has consignmentId, isTransfer, assetId, assetSchema, safeHeight, witnesses, warnings and inspection.
// inspect takes the filter of inspectConsignment; without it, inspection is null.
const validation = await validateConsignment(consignmentBytes, { Esplora: { url: 'http://localhost:8094/regtest/api' } }, new Map([[31337n, 'http://localhost:8545']]), 1, { bitcoinNetwork: 'Regtest', offchainTxid: txid, inspect: 'Terminals' });

// Inspect an RGB consignment without a wallet
// the filter is 'All', 'Terminals' or { Witness: txid }
const inspection = inspectConsignment(consignmentBytes, 'Terminals');

// Inspect the PSBT and fascia of a *Begin result without a wallet (entropy is optional; max fascia size in bytes and max bundle count)
const fasciaInspection = inspectFascia(begin.psbt, begin.details.fascia, begin.details.entropy, 1048576n, 10, 'Regtest', null);

// Fill in the SPV proofs a transfer consignment misses, from an esplora indexer
// consignment is null when no proof was set
const { withoutProof, rewritten, consignment } = await fillSpvProofs(consignmentBytes, { Esplora: { url: 'http://localhost:8094/regtest/api' } });

// PSBT signing and finalization (standalone)
const signed = wallet.signPsbt(unsignedPsbtBase64);
const finalized = wallet.finalizePsbt(signedPsbtBase64);
```

## Security

The wallet trusts every script on its page. A script in the same page can call every wallet method, read the wasm memory, which holds the mnemonic while the wallet exists, and read the IndexedDB snapshot, which holds the wallet database without the mnemonic. `getWalletData` and `Debug` output do not show the mnemonic. `getKeys` returns it, and null on a watch-only wallet. `getDescriptors` of a signing wallet returns the account private keys. This stops accidental leaks, not a hostile script.

To protect a wallet:

- Load no third-party scripts on the wallet's origin. Set a strict Content Security Policy and use Subresource Integrity on the scripts you load.
- Run the wallet on its own origin, for example in an iframe on a dedicated subdomain, and talk to it with `postMessage`. Scripts on the main page then cannot reach its memory or its storage.
- To keep the mnemonic out of the page, create the wallet with keys whose `mnemonic` is null (watch-only). Sign the PSBT of each `*Begin` call elsewhere, for example on a hardware wallet, and pass the signed PSBT to the matching `*End` call.

## API reference

### Standalone functions

| Function | Description |
|----------|-------------|
| `generateKeys(network, witnessVersion)` | Generate a new BIP39 mnemonic and derive xpubs; `witnessVersion` is `'Taproot'` (BIP86, P2TR) or `'SegWitV0'` (BIP84, P2WPKH) |
| `maxExpirationSecs()` | Maximum seconds in the future an expiration can be |
| `restoreKeys(network, mnemonic, witnessVersion)` | Restore xpubs from a mnemonic |
| `restoreBackup(bytes, password, dataDir)` | Restore an encrypted backup into `dataDir` (async); open it with `Wallet.load` |
| `checkProxyUrl(url, signal?)` | Validate an RGB proxy server URL |
| `checkIndexerUrl(url, network, signal?)` | Validate an indexer URL for the network and return its protocol ('Esplora') |
| `validateConsignment(bytes, indexerConfig, evmRpcUrls, minConfirmations, options, signal?)` | Validate a consignment without a wallet, as rgb-lib does. It checks each witness except `offchainTxid` against the chain. It checks mint claims through the EVM RPC, and checks the reject list. It returns `ConsignmentValidation`. With `options.inspect` (a bundle filter, as in `inspectConsignment`), it also inspects the valid consignment and returns the result in `inspection`. |
| `inspectConsignment(bytes, bundleFilter)` | Inspect an RGB consignment without a wallet |
| `inspectFascia(psbt, fascia, entropy?, maxFasciaSize, maxBundles, network, assetSchemas)` | Check that a PSBT commits to the fascia of its RGB operation and inspect the operation, without a wallet. Refuses a fascia larger than `maxFasciaSize` bytes (`bigint \| number`), with more than `maxBundles` bundles, or not disclosing every transition its bundles commit to. `assetSchemas` (`Record<string, AssetSchema> \| null`) holds the schemas of the assets to check: only the structure of their transitions is checked, and each operation reports its `checkedSchema` (`null` when unchecked) |
| `fillSpvProofs(bytes, indexerConfig, signal?)` | Fill in the SPV proofs a transfer consignment misses, from an esplora indexer. `indexerConfig` is `{ Esplora: { url } }`. Returns `{ withoutProof, rewritten, consignment }` |

Rust callers can use `no_wallet::validate_consignment_with_resolver`, with their own synchronous witness, claim and reject list resolvers. It takes the consignment bytes in place of a path, because a browser has no files. A resolver cannot block on network I/O in a browser, so it must already hold its data. JavaScript does not export it, as the rgb-lib bindings do not.

Network and witness version arguments take the exact names: `'Mainnet'`, `'Testnet'`, `'Testnet4'`, `'Signet'`, `'Regtest'`, `'SignetCustom'`; `'Taproot'`, `'SegWitV0'`.

### `Invoice`

| Method | Description |
|--------|-------------|
| `new(invoiceString)` | Parse and validate an RGB invoice string |
| `invoiceData()` | Return parsed `InvoiceData` as a JS object |
| `invoiceString()` | Return the original invoice string |

### `RecipientInfo`, `TransportEndpoint`, `Address`

| Method | Description |
|--------|-------------|
| `new RecipientInfo(recipientId)` | Parse a recipient ID; `network()` and `recipientType()` (`'Blind'` or `'Witness'`) |
| `new TransportEndpoint(endpoint)` | Parse a transport endpoint; `transportType()` (`'JsonRpc'`) |
| `new Address(address, network)` | Check that an address is valid for the network |

### `Wallet` methods

| Method | Async | Description |
|--------|-------|-------------|
| `create(walletData, keys)` | yes | Open the stored wallet or create one from a WalletData and a SinglesigKeys object; fails if restore fails |
| `load(dataDir, masterFingerprint, mnemonic?)` | yes | Load a saved wallet with its saved settings; `mnemonic` null loads it watch-only |
| `flush()` | yes | Durably commit current wallet state to IndexedDB |
| `getWalletData()` | no | Return WalletData as JS object |
| `getKeys()` | no | Return SinglesigKeys with the mnemonic; `mnemonic` is null on a watch-only wallet |
| `getDescriptors()` | no | Return `{colored, vanilla}`; a signing wallet's descriptors hold its account private keys |
| `getAddress()` | no | Get a new Bitcoin address, or the first one when `addressReuseVanilla` is on |
| `getBtcBalance(online?, skipSync, signal?)` | yes | Get BTC balance, after a sync unless `skipSync` |
| `getAssetBalance(assetId)` | no | Get balance for an RGB asset |
| `getAssetMetadata(assetId)` | no | Get metadata for an RGB asset (name, ticker, precision, supply, etc.) |
| `exportContract(assetId)` | no | Export the contract of an RGB asset (bytes, no bundles) with the bytes of its media, one per digest |
| `exportContractBytes(assetId)` | no | Export the contract of an RGB asset (bytes, no bundles), without its media |
| `importContract(contract, media)` | no | Import the contract of an RGB asset (bytes, no bundles); its media comes from the wallet or from `media` (Uint8Array[]) |
| `listAssets(schemas)` | no | List known RGB assets |
| `listTransfers(assetFilter, scope)` | no | List RGB transfers by asset filter and scope |
| `listUnspents(online?, settledOnly, skipSync, signal?)` | yes | List unspent outputs with RGB allocations, after a sync unless `skipSync` |
| `listRejectedAllocations(online, assetId, signal?)` | yes | List the settled allocations of an asset that its reject list rejects, as `{outpoint, assignment}`; empty when the asset has no reject list. It fails when the list cannot be read. Balances still count rejected allocations. It does not sync |
| `listTransactions(online?, skipSync, signal?)` | yes | List Bitcoin transactions, newest first, after a sync unless `skipSync` |
| `listPendingVanillaTxs()` | no | List begun vanilla operations that are not ended or aborted |
| `abortPendingVanillaTx(txid)` | yes | Abort a begun vanilla operation: delete it and release its inputs |
| `goOnline(onlineOptions, signal?)` | yes | Connect to an Esplora indexer. `evmChains` is a required `Map` from an EVM chain ID to `{rpcUrl, minMintLockBlocks, maxMintLockBlocks}`, for BFA; it is empty when unused. Unless `skipConsistencyCheck` is true, it checks the wallet's data against the RGB stock and a full scan, and fails on a mismatch. `failedWitnessReceiveGraceSecs` is how long, in seconds, the script of a failed witness receive stays tracked; a payment to it becomes an ordinary UTXO. `vanillaSyncLookback` is how many vanilla addresses before the last used one a `FastSync` checks. |
| `sync(online, {keychain, strategy}, signal?)` | yes | Sync one keychain (`"Colored"` or `{Vanilla: {lookback}}`) with the indexer, by `"FullScan"`, `"FullSync"` or `"FastSync"` |
| `createUtxos(online, upTo, exact, num?, size?, feeRate, skipSync, signal?)` | yes | Create colored UTXOs, signing with the wallet keys |
| `createUtxosBegin(online, upTo, exact, num?, size?, feeRate, skipSync, dryRun, signal?)` | yes | Prepare PSBT to create colored UTXOs, reserve its inputs unless dryRun |
| `createUtxosEnd(online, psbt)` | yes | Broadcast UTXO creation PSBT |
| `issueAssetNia(ticker, name, precision, amounts)` | no | Issue a Non-Inflatable Asset |
| `issueAssetCfa(name, details?, precision, amounts, media?)` | no | Issue a Collectible Fungible Asset; `media` is a Uint8Array |
| `issueAssetUda(ticker, name, details?, precision, media?, attachments)` | no | Issue a Unique Digital Asset; `attachments` is Uint8Array[], at most 20 |
| `issueAssetIfa(ticker?, name, precision, amounts, inflationAmounts, rejectListUrl?, linkRight, linkedFromContract?, skipContractChecks)` | no | Issue an Inflatable Fungible Asset, with its link right if `linkRight`; `skipContractChecks` skips the checks on `linkedFromContract`; the ticker is optional, 1 to 16 Unicode characters |
| `issueAssetBfa(ticker?, name, precision, mintRights, chainId, contractAddress, rejectListAddress?, linkRight, linkedFromContract?, skipContractChecks)` | no | Issue a Bridged Fungible Asset with mint rights and no units, with its link right if `linkRight`; `skipContractChecks` skips the checks on `linkedFromContract`; the ticker is optional, 1 to 16 Unicode characters |
| `blindReceive(..., quota?, signal?)` | yes | Create a blind receive invoice and reserve it on the proxies. With `[]` transport endpoints it is out-of-band: no reservation, and `online` can be `null`. `receiveAmountPolicy` checks the received amount (`'Exact'` and `'AtLeast'` need a non-zero amount). `quota` is the number of transfers it can receive (default 1) |
| `witnessReceive(..., quota?, address?, signal?)` | yes | Create a witness receive invoice and reserve it on the proxies. With `[]` transport endpoints it is out-of-band: no reservation, and `online` can be `null`. `receiveAmountPolicy` checks the received amount (`'Exact'` and `'AtLeast'` need a non-zero amount). `quota` is the number of transfers it can receive (default 1). `address` reuses the address of an earlier witness receive |
| `send(online, recipientMap, donation, feeRate, minConf, expiration, senderEndpoint?, signal?)` | yes | Send RGB assets, signing with the wallet keys |
| `sendBegin(..., signal?)` | yes | Prepare RGB send PSBT, save it as Initiated unless dryRun |
| `sendEnd(online, psbt)` | yes | Broadcast RGB send PSBT |
| `sendBtc(online, addr, amount, feeRate, skipSync, signal?)` | yes | Send BTC, signing with the wallet keys |
| `sendBtcBegin(..., signal?)` | yes | Prepare BTC send PSBT, reserve its inputs unless dryRun |
| `sendBtcEnd(online, psbt)` | yes | Broadcast BTC send PSBT |
| `getFeeEstimation(online, blocks, signal?)` | yes | Estimate fee rate for target blocks |
| `drainTo(online, addr, feeRate, signal?)` | yes | Drain all wallet funds, signing with the wallet keys |
| `drainToBegin(online, addr, feeRate, dryRun, signal?)` | yes | Prepare drain PSBT, reserve its inputs unless dryRun |
| `drainToEnd(online, psbt)` | yes | Broadcast drain PSBT |
| `inflate(online, assetId, amounts, feeRate, minConf, signal?)` | yes | Inflate an IFA asset, signing with the wallet keys |
| `inflateBegin(online, assetId, amounts, feeRate, minConf, dryRun, signal?)` | yes | Prepare IFA inflation PSBT, save it as Initiated unless dryRun |
| `inflateEnd(online, psbt)` | yes | Broadcast IFA inflation PSBT |
| `burn(online, assetId, amount, burnReason?, feeRate, minConf, signal?)` | yes | Burn IFA or BFA units, signing with the wallet keys |
| `burnBegin(online, assetId, amount, burnReason?, feeRate, minConf, dryRun, signal?)` | yes | Prepare burn PSBT. `burnReason` is an optional hex-encoded 32-byte value |
| `burnEnd(online, psbt)` | yes | Broadcast burn PSBT |
| `link(online, assetId, linkedToContract, feeRate, minConf, skipContractChecks, signal?)` | yes | Link an IFA or BFA asset to another contract, spending its link right, signing with the wallet keys |
| `linkBegin(online, assetId, linkedToContract, feeRate, minConf, skipContractChecks, dryRun, signal?)` | yes | Prepare link PSBT |
| `linkEnd(online, psbt)` | yes | Broadcast link PSBT |
| `mintBegin(online, assetId, recipient, beforeBlock, feeRate, minConf, senderEndpoint, signal?)` | yes | Prepare BFA mint PSBT and post the consignment to the recipient. The lock has to be included before `beforeBlock` |
| `mintEnd(online, psbt)` | yes | Broadcast mint PSBT once the lock on the EVM chain is finalized |
| `getReceivedMint(recipientId)` | no | Return what the lock of each checked mint received on a recipient ID has to match (`lockId`, `amount`, `beforeBlock`), one per transfer; an empty array if none |
| `getConsignment(transferIdx)` | no | Return the consignment of a transfer (`Uint8Array`) or `null` |
| `refresh(online, assetId?, filter, skipSync, signal?)` | yes | Refresh pending transfers |
| `provideOutOfBandConsignment(online, consignment, media, signal?)` | yes | Receive the consignment of out-of-band receives (bytes from the sender). `media` gives the bytes of the media an unknown asset needs. The wallet's media come first; a missing one fails the receive. Returns a `Map` as `refresh` does |
| `provideOutOfBandAck(online, recipientId)` | yes | Record the ACK of an out-of-band recipient of a `WaitingCounterparty` send. Returns the `OperationResult` when the last ACK broadcasts the TX, else `null`. Takes no signal |
| `failTransfers(online, batchIdx?, noAssetOnly, skipSync, signal?)` | yes | Fail pending transfers |
| `deleteTransfers(batchIdx?, noAssetOnly)` | no | Delete failed transfers |
| `signPsbt(psbt, signOptions?)` | no | Sign a PSBT. `signOptions` (`SignOptions`) takes `trustWitnessUtxo`, `assumeHeight`, `allowAllSighashes`, `tryFinalize`, `signWithTapInternalKey`, `allowGrinding`; an omitted field takes the BDK default |
| `finalizePsbt(psbt)` | no | Finalize a signed PSBT |
| `inspectPsbt(psbt)` | no | Inspect a PSBT: inputs, outputs, totals, fee, signature count and size, with the wallet's own ones marked. In JS, the amounts, totals, fee and size are BigInt; the fee is null when the outputs exceed the inputs |
| `inspectFascia(psbt, fascia, entropy?, maxFasciaSize, maxBundles)` | no | Check that a PSBT commits to the fascia this wallet built and inspect the operation, with spent allocations and the wallet's outputs. Checks the transitions against the schema rules of their assets. `entropy` is a BigInt, a safe-integer Number or null. Refuses a fascia larger than `maxFasciaSize` bytes (`bigint \| number`) or with more than `maxBundles` bundles |
| `backup(password)` | no | Create encrypted backup (returns bytes) |
| `backupInfo()` | no | Check if backup is needed |
| `configureVssBackup(url, storeId, signingKey, encryptionKey)` | no | Configure VSS cloud backup. Each key is a `Uint8Array(32)`, and the two keys must differ |
| `configureBackupStore(store, storeId, key)` | no | Configure an own backup store. `key` is a `Uint8Array(32)` |
| `disableBackupStore()` | no | Disable the backup store |
| `backupToStore(signal?)` | yes | Upload a backup to the backup store |
| `ensureInitialBackup(signal?)` | yes | Upload a backup if the wallet has changes |
| `restoreFromStore(signal?)` | yes | Restore from the backup store |
| `backupStoreInfo(signal?)` | yes | Query the backup store status |

## Cargo features

| Feature | Default | Description |
|---------|---------|-------------|
| `esplora` | yes | Online operations through an Esplora HTTP indexer. Without it, only the offline APIs are built, as in rgb-lib without an indexer feature. These include `create_consignments`, the validation types and `validate_consignment_with_resolver` |
| `camel_case` | no | camelCase JSON serialization for all types. The JS bindings enable it |


## Running tests

```bash
# Native unit tests (281 tests)
cargo test --lib

# WASM unit tests (headless Firefox)
wasm-pack test --headless --firefox --release -- --test keys_wasm
WASM_BINDGEN_TEST_TIMEOUT=300 wasm-pack test --headless --firefox --release --lib -- encryption::pow_tests::

# TypeScript check: no parameter or result is `any`
cd bindings/wasm && wasm-pack build --dev --target web --out-dir pkg
! awk '/^export interface InitOutput/,/^}/ {next} {print}' pkg/rgb_lib_wasm_bindings.d.ts | grep -vE '^\s*(/\*\*|\*)' | grep -nwE 'any'
cd ../..

# Integration tests (requires regtest Docker services)
cd tests && bash regtest.sh start
cd .. && wasm-pack test --headless --firefox --release -- --test wallet_wasm
wasm-pack test --headless --firefox --release bindings/wasm --test bindings_wasm
wasm-pack test --headless --firefox --release -- --test integration_wasm
wasm-pack test --headless --firefox --release --lib -- test_receive::
wasm-pack test --headless --firefox --release -- --test send_wasm
cd tests && bash regtest.sh stop
```

See [DEV-ENVIRONMENT.md](DEV-ENVIRONMENT.md) for the full regtest infrastructure setup, CI configuration, Docker Compose details, and troubleshooting.

## License

MIT
