use wasm_bindgen_test::*;

use super::offline::{
    MOCK_ISSUE_MEDIA, MOCK_MAX_TRANSPORT_ENDPOINTS, MOCK_MAX_UTXO_ASSET_ALLOCATIONS,
    MOCK_TOKEN_DATA,
};
use super::online::{
    MOCK_ACCEPT_MULTIPLE_ALLOCATIONS, MOCK_ACK_PENDING, MOCK_BROADCAST_FAIL,
    MOCK_SPAM_HIDDEN_SPENDS, MOCK_SPAM_RECIPIENT_ASSIGNMENTS, RECEIVED_CONSIGNMENT_VALIDATIONS,
    SendBeginResult, UTXO_SIZE, tx_inputs,
};
use super::test_bfa::utils::*;
use super::test_bfa::{funded_wallet, s, send, send_and_settle, settle_both, wallet_data};
use super::test_receive::new_wallet;
use crate::database::memory_db::{
    ActiveValue, DbBatchTransferActMod, DbTransferActMod, DbTxoActMod,
};
use crate::no_wallet::inspection::tests::{
    bump_nonce, commit_to_bundles, fascia_with_bumped_nonce, recommitted, unbalanced_transfer,
};
use crate::no_wallet::{
    RgbTransitionInfo, SpvProofFill, ValidationOptions, ValidationWarning, WitnessValidationStatus,
    WitnessWithoutProof, fill_spv_proofs, inspect_fascia, parse_fascia, validate_consignment,
};
use crate::utils::{ABORT_AT, BROADCAST_TXIDS, INDEXER_SYNCS, TRANSITION_BUILDERS_LOADED};
use crate::wallet::idb_store::{load_snapshot, save_snapshot};
use crate::wallet::offline::test_wallet::{assert_no_partial_change, state};
use crate::wallet::online::assert_abort_restores;
use crate::wallet::rust_only::{AssetColoringInfo, ColoringInfo};
use crate::wallet::{
    AssetFilter, AssignmentsCollection, Balance, Online, OperationResult, Outpoint, ReceiveData,
    Recipient, RefreshFilter, RefreshTransferStatus, RefreshedTransfer, RgbAllocation,
    SinglesigKeys, Transfer, TransferScope, Unspent, Wallet, WalletData, WitnessData,
};
use crate::{
    AbortController, AssetSchema, AssignVec, Assignment, Attachment, BitcoinNetwork, BuilderSeal,
    Bytes32, Conceal, Encryption, Error, GraphSeal, KnownTransition, MediaType, NonEmptyVec,
    OS_ASSET, Operation, ReceiveAmountPolicy, RgbTransfer, SpvProof, TransferKind, TransferStatus,
    TransitionBundle, TypeOfTransition, TypedAssigns, WitnessBundle, sha256_digest,
};
use amplify::confinement::Confined;
use bdk_wallet::bitcoin::absolute::LockTime;
use bdk_wallet::bitcoin::psbt::Psbt;
use bdk_wallet::bitcoin::psbt::raw::ProprietaryKey;
use bdk_wallet::bitcoin::{
    Amount as BdkAmount, FeeRate, OutPoint, ScriptBuf, TxMerkleNode, Txid, hashes::Hash,
};
use bdk_wallet::{KeychainKind, TxOrdering};
use rgbstd::ContractId;
use rgbstd::Txid as RgbTxid;
use rgbstd::containers::FileContent;
use rgbstd::persistence::RgbStore;
use rgbstd::validation::{ResolveWitness, WitnessStatus};
use rgbstd::vm::WitnessOrd;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::num::NonZeroU32;
use std::pin::{Pin, pin};
use std::rc::Rc;
use std::str::FromStr;
use wasm_bindgen_futures::JsFuture;

const AMOUNT: u64 = 1000;

/// Reset the mocks when a test ends, as all lib tests share one thread.
pub(super) struct ResetMocks;

impl Drop for ResetMocks {
    fn drop(&mut self) {
        MOCK_SPAM_RECIPIENT_ASSIGNMENTS.set(None);
        MOCK_SPAM_HIDDEN_SPENDS.set(None);
        MOCK_MAX_UTXO_ASSET_ALLOCATIONS.set(None);
        MOCK_ACCEPT_MULTIPLE_ALLOCATIONS.set(false);
        MOCK_ACK_PENDING.set(false);
        MOCK_BROADCAST_FAIL.set(false);
        MOCK_ISSUE_MEDIA.set(None);
        MOCK_MAX_TRANSPORT_ENDPOINTS.set(None);
        MOCK_TOKEN_DATA.set(None);
    }
}

pub(super) fn validations() -> usize {
    RECEIVED_CONSIGNMENT_VALIDATIONS.with_borrow(|n| *n)
}

/// A text attachment whose content is `media`.
pub(super) fn test_media() -> Attachment {
    Attachment {
        ty: MediaType::with("text/plain"),
        digest: Bytes32::from_byte_array(sha256_digest(b"media")),
    }
}

/// Make the proxy answer every `media.get` with the base64 of `content`.
pub(super) fn serve_media(content: &str) {
    clear_rpc_hooks();
    rpc_hook(
        PROXY_URL,
        "media.get",
        &format!("return {{ jsonrpc: '2.0', id: res.id, result: btoa('{content}') }};"),
    );
}

pub(super) async fn nia_wallet(utxos: u8) -> (Wallet, Online) {
    funded_wallet(wallet_data(vec![AssetSchema::Nia]), utxos).await
}

pub(super) fn issue(wallet: &Wallet, amounts: Vec<u64>) -> String {
    wallet
        .issue_asset_nia("TST".to_string(), "Test".to_string(), 0, amounts)
        .unwrap()
        .asset_id
}

pub(super) fn esplora_config() -> crate::no_wallet::IndexerConfig {
    crate::no_wallet::IndexerConfig::Esplora {
        url: ESPLORA_URL.to_string(),
    }
}

pub(super) async fn invoice(
    wallet: &mut Wallet,
    online: &Online,
    assignment: Assignment,
    urls: &[&str],
) -> String {
    blind_rcv(
        wallet,
        online,
        None,
        assignment,
        default_rcv_expiration(),
        urls.iter().map(|u| transport_endpoint(u)).collect(),
    )
    .await
    .unwrap()
    .recipient_id
}

/// Begin the send of `map` and return its PSBT.
pub(super) async fn begin_map(
    wallet: &mut Wallet,
    online: &Online,
    map: HashMap<String, Vec<Recipient>>,
    donation: bool,
) -> Result<String, Error> {
    wallet
        .send_begin(
            online.clone(),
            map,
            donation,
            1,
            1,
            default_send_expiration(),
            Some(transport_endpoint(PROXY_URL)),
            None,
            false,
        )
        .await
        .map(|r| r.psbt)
}

/// Begin a send of `amount` to `rid` through `url` and sign it. Return the PSBT and its txid.
async fn begin(
    wallet: &mut Wallet,
    online: &Online,
    asset_id: &str,
    rid: &str,
    amount: u64,
    url: &str,
    donation: bool,
) -> (String, String) {
    let map = HashMap::from([(
        asset_id.to_string(),
        vec![recipient(rid, amount, None, url)],
    )]);
    let unsigned = begin_map(wallet, online, map, donation).await.unwrap();
    let signed = wallet.sign_psbt(unsigned, None).unwrap();
    let txid = Psbt::from_str(&signed)
        .unwrap()
        .unsigned_tx
        .compute_txid()
        .to_string();
    (signed, txid)
}

async fn end(wallet: &mut Wallet, online: &Online, signed: String) {
    wallet.send_end(online.clone(), signed).await.unwrap();
}

async fn send_to(
    wallet: &mut Wallet,
    online: &Online,
    asset_id: &str,
    rid: &str,
    amount: u64,
    url: &str,
    donation: bool,
) -> String {
    let (signed, txid) = begin(wallet, online, asset_id, rid, amount, url, donation).await;
    end(wallet, online, signed).await;
    txid
}

/// Poll `call` until the proxy accepts its consignment, and hold the answer until [`release_rpc`].
/// Return the posted consignment hash.
async fn run_until_posted<F: Future>(mut call: Pin<&mut F>) -> String {
    spy_rpc();
    clear_rpc_hooks();
    let mut held = pin!(JsFuture::from(hold_rpc(PROXY_URL, "consignment.post")));
    let params = std::future::poll_fn(|cx| {
        let held = held.as_mut().poll(cx);
        if held.is_pending() {
            assert!(call.as_mut().poll(cx).is_pending(), "no accepted post");
        }
        held
    })
    .await
    .unwrap();
    js_sys::Reflect::get(&params, &"consignment_hash".into())
        .unwrap()
        .as_string()
        .unwrap()
}

fn sent(wallet: &Wallet, txid: &str) -> Transfer {
    wallet
        .list_transfers(AssetFilter::AnyOrNone, TransferScope::All)
        .unwrap()
        .into_iter()
        .find(|t| t.kind == TransferKind::Send && t.txid.as_deref() == Some(txid))
        .unwrap()
}

/// Send to `rid` and check that both sides fail the transfer.
async fn send_refused(
    sender: &mut Wallet,
    sender_online: &Online,
    receiver: &mut Wallet,
    receiver_online: &Online,
    asset_id: &str,
    rid: &str,
    amount: u64,
) {
    let txid = send_to(
        sender,
        sender_online,
        asset_id,
        rid,
        amount,
        PROXY_URL,
        false,
    )
    .await;
    refresh(receiver, receiver_online).await;
    assert_eq!(transfer_of(receiver, rid).status, TransferStatus::Failed);
    refresh(sender, sender_online).await;
    assert_eq!(sent(sender, &txid).status, TransferStatus::Failed);
}

// a send of another asset to an invoice of one asset is refused, and the receiver learns nothing of it
#[wasm_bindgen_test]
async fn wrong_asset_fail() {
    let (mut s, s_on) = nia_wallet(5).await;
    let (mut r, r_on) = nia_wallet(5).await;
    let a = issue(&r, vec![1000]);
    let b = issue(&s, vec![1000]);
    let rid = blind_rcv(
        &mut r,
        &r_on,
        Some(a),
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap()
    .recipient_id;
    assert_eq!(
        transfer_of(&r, &rid).status,
        TransferStatus::WaitingCounterparty
    );
    send_refused(&mut s, &s_on, &mut r, &r_on, &b, &rid, 66).await;
    assert!(matches!(
        r.list_transfers(AssetFilter::Id(b.clone()), TransferScope::All),
        Err(Error::AssetNotFound { asset_id }) if asset_id == b
    ));
}

/// The allocations of the only colored unspent of `wallet`.
async fn colored_allocations(wallet: &mut Wallet) -> Vec<RgbAllocation> {
    let mut colored: Vec<_> = wallet
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .into_iter()
        .filter(|u| !u.rgb_allocations.is_empty())
        .collect();
    assert_eq!(colored.len(), 1);
    colored.remove(0).rgb_allocations
}

fn balance(wallet: &Wallet, asset_id: &str) -> Balance {
    wallet.get_asset_balance(asset_id.to_string()).unwrap()
}

pub(super) fn witness_ords(wallet: &Wallet) -> BTreeMap<RgbTxid, WitnessOrd> {
    wallet
        .rgb_runtime()
        .unwrap()
        .stock
        .as_store()
        .all_witness_ords()
        .unwrap()
}

pub(super) fn witness_ord(wallet: &Wallet, txid: &str) -> Option<WitnessOrd> {
    witness_ords(wallet)
        .get(&RgbTxid::from_str(txid).unwrap())
        .copied()
}

pub(super) fn assert_no_rgb_data(psbt: &Psbt) {
    assert!(psbt.proprietary.is_empty());
    assert!(psbt.inputs.iter().all(|i| i.proprietary.is_empty()));
    assert!(psbt.outputs.iter().all(|o| o.proprietary.is_empty()));
}

/// A PSBT that spends the colored UTXO and pays 500 sat to the wallet.
pub(super) async fn psbt_to_color(wallet: &mut Wallet, op_return: bool) -> Psbt {
    let outpoint: OutPoint = wallet
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .into_iter()
        .find(|u| !u.rgb_allocations.is_empty())
        .unwrap()
        .utxo
        .outpoint
        .into();
    let script = wallet
        .bdk_wallet
        .peek_address(KeychainKind::External, 0)
        .script_pubkey();
    let mut builder = wallet.bdk_wallet.build_tx();
    builder
        .add_utxo(outpoint)
        .unwrap()
        .manually_selected_only()
        .ordering(TxOrdering::Untouched)
        .fee_rate(FeeRate::from_sat_per_vb_u32(1));
    if op_return {
        builder.add_recipient(ScriptBuf::new_op_return([]), BdkAmount::ZERO);
    }
    builder.add_recipient(script, BdkAmount::from_sat(500));
    builder.finish().unwrap()
}

/// Send `amount` of the asset to the 500 sat output, because color_psbt supports no change.
pub(super) fn coloring_info(asset_id: &str, amount: u64) -> ColoringInfo {
    ColoringInfo {
        asset_info_map: HashMap::from([(
            ContractId::from_str(asset_id).unwrap(),
            AssetColoringInfo {
                output_map: HashMap::from([(0, amount)]),
                static_blinding: Some(777),
            },
        )]),
        static_blinding: Some(777),
        nonce: None,
    }
}

#[wasm_bindgen_test]
async fn color_psbt_strips_rgb_data() {
    let _reset = ResetMocks;
    let (mut a, _a_on) = nia_wallet(1).await;
    let asset_id = issue(&a, vec![AMOUNT]);
    let mut psbt = psbt_to_color(&mut a, false).await;

    let (fascia, _) = a
        .color_psbt(&mut psbt, coloring_info(&asset_id, AMOUNT))
        .unwrap();
    assert_no_rgb_data(&psbt);

    // consume_fascia saves the stock before it returns
    let id = fascia.witness_id().to_string();
    let before = state(&a)["stock"].clone();
    a.consume_fascia(fascia, Some(WitnessOrd::Tentative))
        .await
        .unwrap();
    let b = Wallet::new(a.get_wallet_data(), a.get_keys())
        .await
        .unwrap();
    assert_eq!(state(&b)["stock"], state(&a)["stock"]);
    assert_ne!(state(&a)["stock"], before);
    assert_eq!(witness_ord(&b, &id), Some(WitnessOrd::Tentative));
}

// as in rgb-lib, a non-Taproot output puts the OP_RETURN last
#[wasm_bindgen_test]
async fn color_psbt_uda_cfa() {
    use crate::{BuilderSeal, TokenData, TokenIndex, TxPtr};
    use amplify::Wrapper;
    use bdk_wallet::bitcoin::WPubkeyHash;
    let _reset = ResetMocks;
    MOCK_TOKEN_DATA.set(Some(TokenData {
        index: TokenIndex::from_inner(7),
        ..Default::default()
    }));
    let (mut a, _a_on) = funded_wallet(
        wallet_data(vec![AssetSchema::Nia, AssetSchema::Uda, AssetSchema::Cfa]),
        1,
    )
    .await;
    let uda = a
        .issue_asset_uda(s("UDA"), s("Uda"), None, 0, None, vec![])
        .unwrap()
        .asset_id;
    let cfa = a
        .issue_asset_cfa(s("Cfa"), None, 0, vec![AMOUNT], None)
        .unwrap()
        .asset_id;
    let colored: Vec<_> = a
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .into_iter()
        .filter(|u| !u.rgb_allocations.is_empty())
        .collect();
    assert_eq!(colored.len(), 1);
    assert_eq!(colored[0].rgb_allocations.len(), 2);
    let outpoint: OutPoint = colored[0].utxo.outpoint.clone().into();
    let uda_cid = ContractId::from_str(&uda).unwrap();
    let cfa_cid = ContractId::from_str(&cfa).unwrap();

    let script = ScriptBuf::new_p2wpkh(&WPubkeyHash::from_byte_array([1; 20]));
    let mut builder = a.bdk_wallet.build_tx();
    builder
        .add_utxo(outpoint)
        .unwrap()
        .manually_selected_only()
        .drain_to(script)
        .fee_rate(FeeRate::from_sat_per_vb_u32(1));
    let psbt = builder.finish().unwrap();
    assert_eq!(psbt.unsigned_tx.input.len(), 1);
    assert_eq!(psbt.unsigned_tx.output.len(), 1);
    let info = |uda_amount: u64| ColoringInfo {
        asset_info_map: HashMap::from([
            (
                uda_cid,
                AssetColoringInfo {
                    output_map: HashMap::from([(0, uda_amount)]),
                    static_blinding: None,
                },
            ),
            (
                cfa_cid,
                AssetColoringInfo {
                    output_map: HashMap::from([(0, AMOUNT)]),
                    static_blinding: None,
                },
            ),
        ]),
        static_blinding: None,
        nonce: Some(42),
    };
    let db = state(&a)["db"].clone();
    let result = a.color_psbt(&mut psbt.clone(), info(2));
    assert!(
        matches!(&result, Err(Error::InvalidColoringInfo { details })
            if details == "total amount in output_map (2) greater than available (1)"),
        "{result:?}"
    );
    let mut colored_psbt = psbt.clone();
    let (fascia, beneficiaries) = a.color_psbt(&mut colored_psbt, info(1)).unwrap();
    assert_no_rgb_data(&colored_psbt);
    let outputs = &colored_psbt.unsigned_tx.output;
    assert_eq!(outputs.len(), 2);
    assert!(outputs.last().unwrap().script_pubkey.is_op_return());
    assert_eq!(fascia.bundles().len(), 2);

    let bundle = &fascia.bundles()[&uda_cid];
    assert_eq!(bundle.input_map.keys().len(), 1);
    assert_eq!(bundle.known_transitions.len(), 1);
    let assignments = &bundle.known_transitions[0].transition.assignments;
    assert_eq!(assignments.len(), 1);
    let structured = assignments.values().next().unwrap().as_structured();
    assert_eq!(structured.len(), 1);
    let allocation = rgbstd::Allocation::from(structured[0].as_revealed().unwrap().1.clone());
    assert_eq!(u32::from(allocation.token_index()), 7);
    assert_eq!(allocation.fraction().to_inner(), 1);
    let seal = structured[0].revealed_seal().unwrap();
    assert_eq!((seal.txid, seal.vout.into_u32()), (TxPtr::WitnessTx, 0));
    let BuilderSeal::Revealed(seal) = beneficiaries[&uda_cid][0] else {
        panic!("revealed seal expected");
    };
    assert_eq!((seal.txid, seal.vout.into_u32()), (TxPtr::WitnessTx, 0));

    let bundle = &fascia.bundles()[&cfa_cid];
    let assignments = &bundle.known_transitions[0].transition.assignments;
    let fungible = assignments.values().next().unwrap().as_fungible();
    assert_eq!(fungible.len(), 1);
    assert_eq!(
        fungible[0].as_revealed().map(|(_, a)| a.as_u64()),
        Some(AMOUNT)
    );
    assert_eq!(fungible[0].revealed_seal().unwrap().vout.into_u32(), 0);
    assert_eq!(state(&a)["db"], db);
}

// a call dropped in its save keeps the consumed fascia, and the next save stores it
#[wasm_bindgen_test]
async fn dropped_color_psbt_and_consume_keeps_the_saved_stock() {
    use std::task::Poll;
    let _reset = ResetMocks;
    let (mut a, _a_on) = nia_wallet(1).await;
    let asset_id = issue(&a, vec![AMOUNT]);
    let mut psbt = psbt_to_color(&mut a, false).await;
    let before = state(&a);
    {
        let mut call = pin!(a.color_psbt_and_consume(&mut psbt, coloring_info(&asset_id, AMOUNT)));
        // the genesis needs no SPV proof, so one poll stops the call in its save
        std::future::poll_fn(|cx| {
            assert!(call.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
    }
    let consumed = state(&a);
    assert_ne!(consumed["stock"], before["stock"]);
    a.flush().await.unwrap();
    let a2 = Wallet::new(a.get_wallet_data(), a.get_keys())
        .await
        .unwrap();
    assert_eq!(state(&a2)["stock"], consumed["stock"]);
}

// a failed save puts the stock back, so a later save cannot store the failed call
#[wasm_bindgen_test]
async fn stock_calls_restore_the_stock_when_their_save_fails() {
    let _reset = ResetMocks;
    let (mut a, _a_on) = nia_wallet(1).await;
    let asset_id = issue(&a, vec![AMOUNT]);
    let mut psbt = psbt_to_color(&mut a, false).await;
    let (fascia, _) = a
        .color_psbt(&mut psbt.clone(), coloring_info(&asset_id, AMOUNT))
        .unwrap();
    let witness = fascia.witness_id();
    a.flush().await.unwrap();
    let before = state(&a);
    let allocations_before = allocations(&mut a).await;

    // IndexedDB refuses every put, so each save fails
    js_sys::eval(
        "globalThis.__put = IDBObjectStore.prototype.put;
        IDBObjectStore.prototype.put = function () {
            throw new DOMException('put rejected', 'UnknownError');
        };",
    )
    .unwrap();
    let mut results = vec![];
    let res = a
        .color_psbt_and_consume(&mut psbt, coloring_info(&asset_id, AMOUNT))
        .await
        .map(|_| ());
    results.push((res, state(&a)));
    let res = a.consume_fascia(fascia, None).await;
    results.push((res, state(&a)));
    let res = a.upsert_witness(witness, WitnessOrd::Tentative).await;
    results.push((res, state(&a)));
    js_sys::eval("IDBObjectStore.prototype.put = globalThis.__put;").unwrap();

    for (i, (res, after)) in results.into_iter().enumerate() {
        assert!(
            matches!(&res, Err(Error::Database { details })
                if details.starts_with("IndexedDB put error") && details.contains("put rejected")),
            "call {i}: {res:?}"
        );
        assert_eq!(after, before, "call {i}");
    }

    a.flush().await.unwrap();
    let mut a2 = Wallet::new(a.get_wallet_data(), a.get_keys())
        .await
        .unwrap();
    assert_eq!(allocations(&mut a2).await, allocations_before);
    assert_eq!(state(&a2)["stock"], before["stock"]);
}

#[wasm_bindgen_test]
async fn color_psbt_checks_the_psbt_parses_back() {
    let _reset = ResetMocks;
    let (mut a, _a_on) = nia_wallet(1).await;
    let asset_id = issue(&a, vec![AMOUNT]);
    // with an OP_RETURN output, color_psbt keeps the given PSBT
    let mut psbt = psbt_to_color(&mut a, true).await;
    // a non-RGB value over the 4 MB global map limit survives the strip
    psbt.proprietary.insert(
        ProprietaryKey {
            prefix: b"OTHER".to_vec(),
            subtype: 0,
            key: vec![],
        },
        vec![0; 5_000_000],
    );

    let err = a
        .color_psbt(&mut psbt, coloring_info(&asset_id, AMOUNT))
        .unwrap_err();
    assert!(
        matches!(&err, Error::Internal { details } if details.starts_with("PSBT can't be parsed back")),
        "unexpected error: {err:?}"
    );
}

/// The RGB allocations of each unspent of `wallet`, keyed by outpoint.
async fn allocations(wallet: &mut Wallet) -> HashMap<Outpoint, Vec<RgbAllocation>> {
    wallet
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .into_iter()
        .map(|u| {
            let mut allocations = u.rgb_allocations;
            allocations.sort();
            (u.utxo.outpoint, allocations)
        })
        .collect()
}

// a send enters the stock at its broadcast, and a dry run never does
// its inputs stay reserved until that broadcast
#[wasm_bindgen_test]
async fn send_enters_the_stock_at_broadcast() {
    let _reset = ResetMocks;
    let (mut a, a_on) = nia_wallet(3).await;
    let (mut r, r_on) = nia_wallet(1).await;
    let asset_id = issue(&a, vec![AMOUNT]);
    let ords = witness_ords(&a);

    let rid = invoice(&mut r, &r_on, Assignment::Fungible(100), &[PROXY_URL]).await;
    let map = HashMap::from([(
        asset_id.clone(),
        vec![recipient(&rid, 100, None, PROXY_URL)],
    )]);
    a.send_begin(
        a_on.clone(),
        map,
        false,
        1,
        1,
        default_send_expiration(),
        Some(transport_endpoint(PROXY_URL)),
        None,
        true,
    )
    .await
    .unwrap();
    assert_eq!(witness_ords(&a), ords);

    let (signed, txid) = begin(&mut a, &a_on, &asset_id, &rid, 100, PROXY_URL, false).await;
    assert_no_rgb_data(&Psbt::from_str(&signed).unwrap());
    assert_eq!(witness_ords(&a), ords);
    assert!(a.get_send_consignment(&asset_id, &txid).is_none());
    let inputs = tx_inputs(&Psbt::from_str(&signed).unwrap().unsigned_tx);
    assert_eq!(a.get_reserved_outpoints().unwrap(), inputs);
    // a drain spends the inputs of the pending send, which keep the send's reservation
    let drain = a
        .drain_to_begin(a_on.clone(), r.get_address().unwrap(), 1, false)
        .await
        .unwrap();
    let drain = Psbt::from_str(&drain).unwrap().unsigned_tx;
    let drain_inputs = tx_inputs(&drain);
    assert!(inputs.iter().all(|i| drain_inputs.contains(i)));
    assert_eq!(
        a.get_reserved_vanilla_outpoints().unwrap().len(),
        drain_inputs.len() - inputs.len()
    );
    assert_eq!(a.get_reserved_outpoints().unwrap(), inputs);
    a.abort_pending_vanilla_tx(drain.compute_txid().to_string())
        .await
        .unwrap();
    assert_eq!(a.get_reserved_outpoints().unwrap(), inputs);
    assert!(a.get_reserved_vanilla_outpoints().unwrap().is_empty());
    // a colored send has no abort
    assert_eq!(
        a.abort_pending_vanilla_tx(txid.clone()).await,
        Err(Error::CannotAbortPendingVanillaTx)
    );
    a.flush().await.unwrap();
    let copy = Wallet::new(a.get_wallet_data(), a.get_keys())
        .await
        .unwrap();
    assert_eq!(copy.get_reserved_outpoints().unwrap(), inputs);
    end(&mut a, &a_on, signed).await;
    assert_eq!(a.get_reserved_outpoints().unwrap(), inputs);
    assert_eq!(witness_ord(&a, &txid), None);
    settle_both(&mut a, &a_on, &mut r, &r_on).await;
    assert!(a.get_reserved_outpoints().unwrap().is_empty());
    assert!(witness_ord(&a, &txid).is_some());

    // a donation enters the stock at its end
    let rid = invoice(&mut r, &r_on, Assignment::Fungible(50), &[PROXY_URL]).await;
    let (signed, txid) = begin(&mut a, &a_on, &asset_id, &rid, 50, PROXY_URL, true).await;
    assert_eq!(witness_ord(&a, &txid), None);
    // a donation whose commit fails after the broadcast ends again, and does not post again
    spy_rpc();
    clear_rpc_hooks();
    crate::utils::FAULT.with(|f| f.set(Some("send_end")));
    assert_eq!(
        a.send_end(a_on.clone(), signed.clone()).await.err(),
        Some(Error::Internal {
            details: s("fault injected in send_end")
        })
    );
    assert_eq!(witness_ord(&a, &txid), None);
    assert_eq!(rpc_count("consignment.post"), 1);
    clear_rpc_hooks();
    assert!(!a.get_reserved_outpoints().unwrap().is_empty());
    end(&mut a, &a_on, signed).await;
    assert!(a.get_reserved_outpoints().unwrap().is_empty());
    assert_eq!(rpc_count("consignment.post"), 0);
    assert!(witness_ord(&a, &txid).is_some());
    assert!(a.get_consignment(sent(&a, &txid).idx).unwrap().is_some());
}

// a donation that fails after its broadcast reports its failed save with the operation error
#[wasm_bindgen_test]
async fn donation_send_end_reports_a_failed_save() {
    let _reset = ResetMocks;
    let (mut a, a_on) = nia_wallet(2).await;
    let (mut r, r_on) = nia_wallet(1).await;
    let asset_id = issue(&a, vec![AMOUNT]);
    let rid = invoice(&mut r, &r_on, Assignment::Fungible(50), &[PROXY_URL]).await;
    let (signed, _) = begin(&mut a, &a_on, &asset_id, &rid, 50, PROXY_URL, true).await;
    let (data, keys) = (a.get_wallet_data(), a.get_keys());
    crate::utils::FAULT.with(|f| f.set(Some("after_broadcast")));
    let mut call = Box::pin(a.send_end(a_on.clone(), signed));
    run_until_posted(call.as_mut()).await;
    // another wallet saves, so IndexedDB refuses the next writes of `a`
    let other = Wallet::new(data, keys).await.unwrap();
    other.flush().await.unwrap();
    release_rpc();
    let res = call.await;
    crate::utils::FAULT.with(|f| f.set(None));
    assert!(
        matches!(res, Err(Error::Database { ref details })
            if details.contains("IndexedDB keeps snapshot")
                && details.contains("fault injected in after_broadcast")),
        "{res:?}"
    );
}

// the DB-only end with no consignments reports the failed save with its own error
#[wasm_bindgen_test]
async fn send_end_db_update_only_reports_a_failed_save() {
    let (mut a, a_on) = nia_wallet(2).await;
    let (mut r, r_on) = nia_wallet(1).await;
    let asset_id = issue(&a, vec![AMOUNT]);
    let rid = invoice(&mut r, &r_on, Assignment::Fungible(50), &[PROXY_URL]).await;
    let (signed, _) = begin(&mut a, &a_on, &asset_id, &rid, 50, PROXY_URL, true).await;
    // another wallet saves, so IndexedDB refuses the writes of `a`
    Wallet::new(a.get_wallet_data(), a.get_keys())
        .await
        .unwrap()
        .flush()
        .await
        .unwrap();
    let res = a.send_end_db_update_only(a_on.clone(), signed).await;
    assert!(
        matches!(res, Err(Error::Database { ref details })
            if details.contains("IndexedDB keeps snapshot")
                && details.contains("consignment for asset")),
        "{res:?}"
    );
}

#[wasm_bindgen_test]
async fn send_one_step() {
    let _reset = ResetMocks;
    let (mut a, a_on) = nia_wallet(3).await;
    let (mut r, r_on) = nia_wallet(1).await;
    let asset_id = issue(&a, vec![AMOUNT]);
    let map = |rid: &str, amount: u64| {
        HashMap::from([(
            asset_id.clone(),
            vec![recipient(rid, amount, None, PROXY_URL)],
        )])
    };

    let rid = invoice(&mut r, &r_on, Assignment::Fungible(100), &[PROXY_URL]).await;
    let res = a
        .send(
            a_on.clone(),
            map(&rid, 100),
            false,
            1,
            1,
            default_send_expiration(),
            Some(transport_endpoint(PROXY_URL)),
        )
        .await
        .unwrap();
    let transfer = sent(&a, &res.txid);
    assert_eq!(transfer.status, TransferStatus::WaitingCounterparty);
    assert_eq!(transfer.batch_transfer_idx, res.batch_transfer_idx);
    settle_both(&mut a, &a_on, &mut r, &r_on).await;
    assert_eq!(sent(&a, &res.txid).status, TransferStatus::Settled);
    assert_eq!(r.get_asset_balance(asset_id.clone()).unwrap().settled, 100);

    // a donation applies its TX locally, with no sync
    // the signal fires after the broadcast: the call keeps the result of its end step
    let rid = invoice(&mut r, &r_on, Assignment::Fungible(50), &[PROXY_URL]).await;
    INDEXER_SYNCS.set(0);
    let controller = Rc::new(AbortController::new());
    ABORT_AT.with_borrow_mut(|at| *at = Some(("after_broadcast", controller.clone())));
    let res = a
        .with_abort(Some(controller.signal()), async |w| {
            w.send(
                a_on.clone(),
                map(&rid, 50),
                true,
                1,
                1,
                default_send_expiration(),
                Some(transport_endpoint(PROXY_URL)),
            )
            .await
        })
        .await;
    ABORT_AT.with_borrow_mut(|at| *at = None);
    assert!(controller.signal().aborted());
    let res = res.unwrap();
    assert_eq!(INDEXER_SYNCS.get(), 0);
    assert!(
        a.database
            .iter_txos()
            .unwrap()
            .iter()
            .any(|t| t.txid == res.txid && t.exists && !t.spent)
    );
    assert_eq!(
        sent(&a, &res.txid).status,
        TransferStatus::WaitingConfirmations
    );
    settle_both(&mut a, &a_on, &mut r, &r_on).await;

    let rid = invoice(&mut r, &r_on, Assignment::Fungible(10), &[PROXY_URL]).await;
    assert_no_partial_change(&mut a, "send", 0, async |w| {
        w.send(
            a_on.clone(),
            map(&rid, 10),
            false,
            1,
            1,
            default_send_expiration(),
            Some(transport_endpoint(PROXY_URL)),
        )
        .await
    })
    .await;

    // a send skips the recipient proxies it cannot use (three proxies need a raised limit)
    MOCK_MAX_TRANSPORT_ENDPOINTS.set(Some(3));
    let rid = invoice(
        &mut r,
        &r_on,
        Assignment::Fungible(10),
        &[PROXY_URL, PROXY_B_URL],
    )
    .await;
    // the first proxy is down, the second one drains
    let mut rcpt = recipient(&rid, 10, None, PROXY_URL);
    rcpt.transport_endpoints = vec![
        s("rpc://127.0.0.1:1/json-rpc"),
        transport_endpoint(PROXY_URL),
        transport_endpoint(PROXY_B_URL),
    ];
    rpc_hook(
        PROXY_URL,
        "consignment.post",
        "res.error = { code: -115, message: 'draining' }; delete res.result; return res;",
    );
    let res = a
        .send(
            a_on.clone(),
            HashMap::from([(asset_id.clone(), vec![rcpt])]),
            false,
            1,
            1,
            default_send_expiration(),
            Some(transport_endpoint(PROXY_URL)),
        )
        .await;
    clear_rpc_hooks();
    let used: Vec<_> = sent(&a, &res.unwrap().txid)
        .transport_endpoints
        .into_iter()
        .filter(|e| e.used)
        .map(|e| e.endpoint)
        .collect();
    assert_eq!(used.len(), 1);
    assert!(used[0].contains("3010"), "{used:?}");
}

// a consignment that does not pay the recipient is refused
#[wasm_bindgen_test]
async fn recipient_refuses_consignment_not_paying_it() {
    let _reset = ResetMocks;
    let (mut a, a_on) = nia_wallet(5).await;
    let (mut r1, r1_on) = nia_wallet(1).await;
    let (mut r2, r2_on) = nia_wallet(1).await;
    let asset_id = issue(&a, vec![AMOUNT]);

    let rid1 = invoice(&mut r1, &r1_on, Assignment::Fungible(66), &[PROXY_URL]).await;
    let (signed, tx1) = begin(&mut a, &a_on, &asset_id, &rid1, 66, PROXY_URL, false).await;
    end(&mut a, &a_on, signed).await;
    let bytes_1 = a.get_send_consignment(&asset_id, &tx1).unwrap();
    settle_both(&mut a, &a_on, &mut r1, &r1_on).await;

    // the second send posts the consignment of the first one
    let rid2 = invoice(&mut r2, &r2_on, Assignment::Any, &[PROXY_URL]).await;
    let (signed, tx2) = begin(&mut a, &a_on, &asset_id, &rid2, 66, PROXY_URL, false).await;
    a.set_send_consignment_bytes(&tx2, &asset_id, bytes_1)
        .unwrap();
    end(&mut a, &a_on, signed).await;
    refresh(&mut r2, &r2_on).await;

    assert_eq!(transfer_of(&r2, &rid2).status, TransferStatus::Failed);
    assert!(
        r2.list_unspents(None, false, true)
            .await
            .unwrap()
            .iter()
            .flat_map(|u| &u.rgb_allocations)
            .all(|a| a.asset_id.as_deref() != Some(asset_id.as_str()))
    );
}

// a consignment that pays the recipient in two bundles is refused
#[wasm_bindgen_test]
async fn receive_paying_two_destinations_refused() {
    let _reset = ResetMocks;
    let (mut a, a_on) = nia_wallet(5).await;
    let (mut r, r_on) = nia_wallet(1).await;
    let asset_id = issue(&a, vec![AMOUNT]);
    // an invoice on two proxies needs a raised limit
    MOCK_MAX_TRANSPORT_ENDPOINTS.set(Some(2));
    let rid = invoice(
        &mut r,
        &r_on,
        Assignment::Fungible(100),
        &[PROXY_URL, PROXY_B_URL],
    )
    .await;
    MOCK_MAX_TRANSPORT_ENDPOINTS.set(None);

    // the first payment goes to proxy B only and settles on the sender side
    let tx1 = send_to(&mut a, &a_on, &asset_id, &rid, 100, PROXY_B_URL, true).await;
    for _ in 0..3 {
        mine_blocks(1).await;
        wait_for_esplora_sync().await;
        a.full_sync(a_on.clone()).await.unwrap();
        refresh(&mut a, &a_on).await;
    }
    assert_eq!(sent(&a, &tx1).status, TransferStatus::Settled);

    // the second payment spends the change of the first one, so its consignment pays R twice
    send_to(&mut a, &a_on, &asset_id, &rid, 100, PROXY_URL, true).await;
    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    r.full_sync(r_on.clone()).await.unwrap();
    refresh(&mut r, &r_on).await;

    assert_eq!(transfer_of(&r, &rid).status, TransferStatus::Failed);
    assert!(
        r.list_assets(vec![AssetSchema::Nia])
            .unwrap()
            .nia
            .unwrap()
            .is_empty()
    );
}

// a consignment that pays the recipient more than one allocation is refused
#[wasm_bindgen_test]
async fn receive_multiple_allocations_refused() {
    let _reset = ResetMocks;
    let (mut a, a_on) = nia_wallet(5).await;
    let (mut r, r_on) = nia_wallet(1).await;
    let (mut r2, r2_on) = nia_wallet(1).await;
    let asset_id = issue(&a, vec![AMOUNT]);
    send_and_settle(&mut a, &a_on, &mut r, &r_on, &asset_id, 100).await;

    let rid = invoice(&mut r, &r_on, Assignment::Fungible(50), &[PROXY_URL]).await;
    MOCK_SPAM_RECIPIENT_ASSIGNMENTS.set(Some((1, 1)));
    let v = validations();
    send_refused(&mut a, &a_on, &mut r, &r_on, &asset_id, &rid, 50).await;
    // the consignment is validated before its payment is checked
    assert_eq!(validations(), v + 1);
    assert!(MOCK_SPAM_RECIPIENT_ASSIGNMENTS.with_borrow(|m| m.is_none()));

    assert_eq!(balance(&a, &asset_id).spendable, 900);
    assert_eq!(balance(&r, &asset_id).spendable, 100);
    assert_eq!(colored_allocations(&mut r).await.len(), 1);
    send_and_settle(&mut r, &r_on, &mut r2, &r2_on, &asset_id, 100).await;
    assert_eq!(balance(&r2, &asset_id).settled, 100);
}

// a consignment processed again replaces the colorings of the first processing
#[wasm_bindgen_test]
async fn receive_processed_again_counted_once() {
    let _reset = ResetMocks;
    let (mut a, a_on) = nia_wallet(5).await;
    let (mut r, r_on) = nia_wallet(1).await;
    r.wallet_data.max_allocations_per_utxo = 2;
    let asset_id = issue(&a, vec![AMOUNT]);
    send_and_settle(&mut a, &a_on, &mut r, &r_on, &asset_id, 100).await;

    let rid = invoice(&mut r, &r_on, Assignment::Fungible(100), &[PROXY_URL]).await;
    send_to(&mut a, &a_on, &asset_id, &rid, 100, PROXY_URL, false).await;
    MOCK_ACK_PENDING.set(true);
    let res = r.refresh(r_on.clone(), None, vec![], false).await.unwrap();
    assert!(res.values().all(|t| t.failure.is_none()), "{res:?}");
    assert!(!MOCK_ACK_PENDING.take());
    assert_eq!(
        transfer_of(&r, &rid).status,
        TransferStatus::WaitingCounterparty
    );

    settle_both(&mut a, &a_on, &mut r, &r_on).await;
    assert_eq!(transfer_of(&r, &rid).status, TransferStatus::Settled);
    assert_eq!(colored_allocations(&mut r).await.len(), 2);
    assert_eq!(balance(&r, &asset_id).settled, 200);
}

// a media that does not match the contract fails the refresh and a later refresh tries again
#[wasm_bindgen_test]
async fn receive_media_mismatch_retried() {
    let _reset = ResetMocks;
    let (mut a, a_on) = nia_wallet(5).await;
    let (mut r, r_on) = nia_wallet(2).await;
    let (mut c, c_on) = nia_wallet(1).await;
    MOCK_ISSUE_MEDIA.set(Some(test_media()));
    let asset_id = issue(&a, vec![AMOUNT]);
    assert!(MOCK_ISSUE_MEDIA.with_borrow(|m| m.is_none()));
    let rcv = blind_rcv_enc(
        &mut r,
        &r_on,
        None,
        Assignment::Fungible(100),
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
        Some(Encryption::Optional),
    )
    .await
    .unwrap();
    send_to(
        &mut a,
        &a_on,
        &asset_id,
        &rcv.recipient_id,
        100,
        PROXY_URL,
        false,
    )
    .await;

    for _ in 0..2 {
        serve_media("other");
        let res = r.refresh(r_on.clone(), None, vec![], false).await.unwrap();
        assert!(
            matches!(
                res[&rcv.batch_transfer_idx].failure,
                Some(Error::HashMismatch)
            ),
            "{res:?}"
        );
        assert_eq!(
            transfer_of(&r, &rcv.recipient_id).status,
            TransferStatus::WaitingCounterparty
        );
        assert!(r.database.check_asset_exists(asset_id.clone()).is_err());
        assert!(r.media.borrow().is_empty());
        assert!(
            r.list_unspents(None, false, true)
                .await
                .unwrap()
                .iter()
                .all(|u| u.rgb_allocations.is_empty())
        );
    }

    serve_media("media");
    let res = r.refresh(r_on.clone(), None, vec![], false).await.unwrap();
    clear_rpc_hooks();
    let refreshed = &res[&rcv.batch_transfer_idx];
    assert!(refreshed.failure.is_none(), "{res:?}");
    assert_eq!(
        refreshed.updated_status,
        Some(TransferStatus::WaitingConfirmations)
    );
    assert!(
        r.database
            .check_asset_exists(asset_id.clone())
            .unwrap()
            .media_idx
            .is_some()
    );
    let digest = hex::encode(sha256_digest(b"media"));
    assert_eq!(r.media.borrow().get(&digest), Some(&b"media".to_vec()));
    settle_both(&mut a, &a_on, &mut r, &r_on).await;
    assert_eq!(
        transfer_of(&r, &rcv.recipient_id).status,
        TransferStatus::Settled
    );
    assert_eq!(balance(&r, &asset_id).settled, 100);

    // r posts the stored media when it sends the asset on, so c needs no hook
    let rid = invoice(&mut c, &c_on, Assignment::Fungible(50), &[PROXY_URL]).await;
    send_to(&mut r, &r_on, &asset_id, &rid, 50, PROXY_URL, false).await;
    let res = c.refresh(c_on.clone(), None, vec![], false).await.unwrap();
    assert!(res.values().all(|t| t.failure.is_none()), "{res:?}");
    assert_eq!(
        transfer_of(&c, &rid).status,
        TransferStatus::WaitingConfirmations
    );
    assert_eq!(c.media.borrow().get(&digest), Some(&b"media".to_vec()));

    // r does not fetch again a media it stores: a fetch would get the wrong bytes
    MOCK_ISSUE_MEDIA.set(Some(test_media()));
    let other_id = issue(&a, vec![AMOUNT]);
    let rid = invoice(&mut r, &r_on, Assignment::Fungible(100), &[PROXY_URL]).await;
    send_to(&mut a, &a_on, &other_id, &rid, 100, PROXY_URL, false).await;
    serve_media("other");
    let res = r.refresh(r_on.clone(), None, vec![], false).await.unwrap();
    clear_rpc_hooks();
    assert!(res.values().all(|t| t.failure.is_none()), "{res:?}");
    assert_eq!(
        transfer_of(&r, &rid).status,
        TransferStatus::WaitingConfirmations
    );
}

// with no validated copy in memory, settlement validates the stored consignment again
#[wasm_bindgen_test]
async fn receive_settles_after_reload() {
    let (mut a, a_on) = nia_wallet(5).await;
    let (mut r, r_on) = nia_wallet(1).await;
    let asset_id = issue(&a, vec![AMOUNT]);
    let rid = invoice(&mut r, &r_on, Assignment::Fungible(100), &[PROXY_URL]).await;
    let row = |w: &Wallet| {
        w.database
            .iter_transfers()
            .unwrap()
            .into_iter()
            .find(|t| t.incoming && t.recipient_id.as_deref() == Some(&rid))
            .unwrap()
    };
    let mut transfer: DbTransferActMod = row(&r).into();
    transfer.receive_dir = ActiveValue::Set(Some("custom_dir".to_string()));
    r.database.update_transfer(&mut transfer).unwrap();
    let txid = send_to(&mut a, &a_on, &asset_id, &rid, 100, PROXY_URL, false).await;
    let consignment = |w: &Wallet| w.get_consignment(transfer_of(w, &rid).idx).unwrap();
    // no consignment before it arrives
    assert_eq!(consignment(&r), None);
    refresh(&mut r, &r_on).await;
    assert_eq!(
        transfer_of(&r, &rid).status,
        TransferStatus::WaitingConfirmations
    );
    assert!(consignment(&r).is_some());
    assert_eq!(consignment(&r), consignment(&a));
    assert!(r.received_consignments.contains_key("custom_dir"));
    assert!(!r.received_consignments.contains_key(&rid));
    // A NIA consignment has no reject list, so no DAG is built.
    assert!(
        r.received_valid_consignments["custom_dir"]
            .validation_status()
            .ops_dag
            .is_none()
    );

    let mut r = Wallet::new(r.get_wallet_data(), r.get_keys())
        .await
        .unwrap();
    let r_on = r.go_online(go_online_options(false)).await.unwrap();

    // a stored consignment that fails validation again is an error and the receive waits
    let stored = r.received_consignments["custom_dir"].clone();
    let mut invalid = RgbTransfer::load(&stored[..]).unwrap();
    assert!(invalid.modify_bundle(RgbTxid::from_str(&txid).unwrap(), bump_nonce));
    let mut invalid_bytes = vec![];
    invalid.save(&mut invalid_bytes).unwrap();
    r.received_consignments
        .insert(s("custom_dir"), invalid_bytes);
    refresh(&mut a, &a_on).await;
    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    r.full_sync(r_on.clone()).await.unwrap();
    let res = r.refresh(r_on.clone(), None, vec![], false).await.unwrap();
    let failure = &res[&transfer_of(&r, &rid).batch_transfer_idx].failure;
    assert!(
        matches!(failure, Some(Error::Internal { details })
            if details.starts_with("received consignment failed re-validation")),
        "{failure:?}"
    );
    assert_eq!(
        transfer_of(&r, &rid).status,
        TransferStatus::WaitingConfirmations
    );
    r.received_consignments.insert(s("custom_dir"), stored);

    let v = validations();
    settle_both(&mut a, &a_on, &mut r, &r_on).await;
    assert_eq!(transfer_of(&r, &rid).status, TransferStatus::Settled);
    assert_eq!(balance(&r, &asset_id).settled, 100);
    // with no copy in memory, settlement validates once
    assert_eq!(validations(), v + 1);
    // the sender and the recipient keep the consignment after settlement
    assert!(consignment(&r).is_some());
    assert_eq!(consignment(&r), consignment(&a));
}

// extra allocations listed as spent by a transition the consignment does not carry are refused
#[wasm_bindgen_test]
async fn receive_hidden_multiple_allocations_refused() {
    let _reset = ResetMocks;
    let (mut a, a_on) = nia_wallet(5).await;
    let (mut r, r_on) = nia_wallet(1).await;
    let asset_id = issue(&a, vec![AMOUNT]);

    MOCK_SPAM_RECIPIENT_ASSIGNMENTS.set(Some((2, 1)));
    MOCK_SPAM_HIDDEN_SPENDS.set(Some(()));
    let rid = invoice(&mut r, &r_on, Assignment::Fungible(50), &[PROXY_URL]).await;
    send_refused(&mut a, &a_on, &mut r, &r_on, &asset_id, &rid, 50).await;
    assert!(MOCK_SPAM_RECIPIENT_ASSIGNMENTS.with_borrow(|m| m.is_none()));
    assert!(MOCK_SPAM_HIDDEN_SPENDS.with_borrow(|m| m.is_none()));

    assert_eq!(balance(&a, &asset_id).spendable, AMOUNT);
    assert!(matches!(
        r.get_asset_balance(asset_id),
        Err(Error::AssetNotFound { .. })
    ));
}

// a receive that puts more allocations on the UTXO than the limit is refused
#[wasm_bindgen_test]
async fn utxo_freeze_limit() {
    let _reset = ResetMocks;
    MOCK_MAX_UTXO_ASSET_ALLOCATIONS.set(Some(2));
    let (mut a, a_on) = nia_wallet(5).await;
    let (mut r, r_on) = nia_wallet(1).await;
    let (mut r2, r2_on) = nia_wallet(1).await;
    let asset_id = issue(&a, vec![AMOUNT]);
    send_and_settle(&mut a, &a_on, &mut r, &r_on, &asset_id, 100).await;
    send_and_settle(&mut a, &a_on, &mut r, &r_on, &asset_id, 100).await;
    assert_eq!(colored_allocations(&mut r).await.len(), 2);

    // the UTXO is full, so the wallet does not pick it for an invoice
    assert!(matches!(
        blind_rcv(
            &mut r,
            &r_on,
            None,
            Assignment::Fungible(100),
            default_rcv_expiration(),
            vec![transport_endpoint(PROXY_URL)],
        )
        .await,
        Err(Error::InsufficientAllocationSlots)
    ));
    MOCK_MAX_UTXO_ASSET_ALLOCATIONS.set(Some(3));
    let rid = invoice(&mut r, &r_on, Assignment::Fungible(100), &[PROXY_URL]).await;
    MOCK_MAX_UTXO_ASSET_ALLOCATIONS.set(Some(2));
    send_refused(&mut a, &a_on, &mut r, &r_on, &asset_id, &rid, 100).await;
    assert_eq!(colored_allocations(&mut r).await.len(), 2);

    assert_eq!(balance(&r, &asset_id).spendable, 200);
    send_and_settle(&mut r, &r_on, &mut r2, &r2_on, &asset_id, 200).await;
    assert_eq!(balance(&r2, &asset_id).settled, 200);
}

// allocations of a pending receive count toward the limit
#[wasm_bindgen_test]
async fn utxo_freeze_concurrent_receives() {
    let _reset = ResetMocks;
    MOCK_MAX_UTXO_ASSET_ALLOCATIONS.set(Some(2));
    let (mut a, a_on) = nia_wallet(5).await;
    let (mut r, r_on) = nia_wallet(1).await;
    let asset_id = issue(&a, vec![AMOUNT, AMOUNT]);

    let rid1 = invoice(&mut r, &r_on, Assignment::Fungible(50), &[PROXY_URL]).await;
    let rid2 = invoice(&mut r, &r_on, Assignment::Fungible(50), &[PROXY_URL]).await;
    assert_eq!(
        transfer_of(&r, &rid1).receive_utxo,
        transfer_of(&r, &rid2).receive_utxo
    );
    let tx1 = send_to(&mut a, &a_on, &asset_id, &rid1, 50, PROXY_URL, false).await;
    let tx2 = send_to(&mut a, &a_on, &asset_id, &rid2, 50, PROXY_URL, false).await;
    assert_ne!(tx1, tx2);

    MOCK_MAX_UTXO_ASSET_ALLOCATIONS.set(Some(1));
    refresh(&mut r, &r_on).await;
    let statuses = [transfer_of(&r, &rid1).status, transfer_of(&r, &rid2).status];
    assert!(statuses.contains(&TransferStatus::WaitingConfirmations));
    assert!(statuses.contains(&TransferStatus::Failed));
    let (accepted, refused) = if statuses[0] == TransferStatus::Failed {
        (tx2, tx1)
    } else {
        (tx1, tx2)
    };

    settle_both(&mut a, &a_on, &mut r, &r_on).await;
    assert_eq!(sent(&a, &accepted).status, TransferStatus::Settled);
    assert_eq!(sent(&a, &refused).status, TransferStatus::Failed);
    assert_eq!(colored_allocations(&mut r).await.len(), 1);
    assert_eq!(balance(&r, &asset_id).settled, 50);
}

// a receive that puts more allocations of any asset on the UTXO than the wallet setting allows
// is refused
#[wasm_bindgen_test]
async fn receive_max_allocations_per_utxo() {
    let _reset = ResetMocks;
    let (mut a, a_on) = nia_wallet(5).await;
    let (mut r, r_on) = nia_wallet(1).await;
    r.wallet_data.max_allocations_per_utxo = 3;
    let asset_id = issue(&a, vec![AMOUNT]);
    let other = issue(&a, vec![AMOUNT + 1]);
    send_and_settle(&mut a, &a_on, &mut r, &r_on, &other, 100).await;
    send_and_settle(&mut a, &a_on, &mut r, &r_on, &asset_id, 100).await;

    let rid = invoice(&mut r, &r_on, Assignment::Fungible(100), &[PROXY_URL]).await;
    r.wallet_data.max_allocations_per_utxo = 2;
    send_refused(&mut a, &a_on, &mut r, &r_on, &asset_id, &rid, 100).await;
    assert_eq!(colored_allocations(&mut r).await.len(), 2);

    r.wallet_data.max_allocations_per_utxo = 3;
    send_and_settle(&mut a, &a_on, &mut r, &r_on, &asset_id, 100).await;
    assert_eq!(colored_allocations(&mut r).await.len(), 3);
    assert_eq!(balance(&r, &asset_id).settled, 200);
    assert_eq!(balance(&r, &other).settled, 100);
}

// each other unpaid invoice on the UTXO counts for one allocation
#[wasm_bindgen_test]
async fn receive_counts_unpaid_invoices() {
    let _reset = ResetMocks;
    let (mut a, a_on) = nia_wallet(5).await;
    let (mut r, r_on) = nia_wallet(1).await;
    r.wallet_data.max_allocations_per_utxo = 3;
    let asset_id = issue(&a, vec![AMOUNT]);
    send_and_settle(&mut a, &a_on, &mut r, &r_on, &asset_id, 100).await;

    let rid1 = invoice(&mut r, &r_on, Assignment::Fungible(100), &[PROXY_URL]).await;
    let rid2 = invoice(&mut r, &r_on, Assignment::Fungible(100), &[PROXY_URL]).await;
    assert_eq!(
        transfer_of(&r, &rid1).receive_utxo,
        transfer_of(&r, &rid2).receive_utxo
    );
    r.wallet_data.max_allocations_per_utxo = 2;
    send_refused(&mut a, &a_on, &mut r, &r_on, &asset_id, &rid2, 100).await;

    send_to(&mut a, &a_on, &asset_id, &rid1, 100, PROXY_URL, false).await;
    settle_both(&mut a, &a_on, &mut r, &r_on).await;
    assert_eq!(transfer_of(&r, &rid1).status, TransferStatus::Settled);
    assert_eq!(colored_allocations(&mut r).await.len(), 2);

    // the invoice also counts toward the allocations a bundle can spend
    r.wallet_data.max_allocations_per_utxo = 10;
    let rid3 = invoice(&mut r, &r_on, Assignment::Fungible(100), &[PROXY_URL]).await;
    let rid4 = invoice(&mut r, &r_on, Assignment::Fungible(100), &[PROXY_URL]).await;
    assert_eq!(
        transfer_of(&r, &rid3).receive_utxo,
        transfer_of(&r, &rid4).receive_utxo
    );
    MOCK_MAX_UTXO_ASSET_ALLOCATIONS.set(Some(3));
    send_refused(&mut a, &a_on, &mut r, &r_on, &asset_id, &rid4, 100).await;

    send_to(&mut a, &a_on, &asset_id, &rid3, 100, PROXY_URL, false).await;
    settle_both(&mut a, &a_on, &mut r, &r_on).await;
    assert_eq!(transfer_of(&r, &rid3).status, TransferStatus::Settled);
    assert_eq!(colored_allocations(&mut r).await.len(), 3);
}

/// The RGB unspent of `wallet` at `outpoint`.
async fn unspent_at(wallet: &mut Wallet, outpoint: &Outpoint) -> Unspent {
    wallet
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .into_iter()
        .find(|u| &u.utxo.outpoint == outpoint)
        .unwrap()
}

// a send skips a UTXO that takes its inputs past the allocations a bundle can spend
#[wasm_bindgen_test]
async fn utxo_allocations_limit_across_inputs() {
    let _reset = ResetMocks;
    MOCK_ACCEPT_MULTIPLE_ALLOCATIONS.set(true);
    MOCK_MAX_UTXO_ASSET_ALLOCATIONS.set(Some(10));
    let (mut a, a_on) = nia_wallet(5).await;
    let (mut wd, keys) = wallet_data(vec![AssetSchema::Nia]);
    wd.max_allocations_per_utxo = u32::MAX;
    let (mut r, r_on) = funded_wallet((wd, keys), 3).await;
    let (mut r2, r2_on) = nia_wallet(1).await;
    let asset_id = issue(&a, vec![33_000 + 34_000 + 50_000 + AMOUNT]);

    // A and B get 6 allocations each, C gets 1, each on its own UTXO
    let mut receive_utxos = vec![];
    for (amount, spam) in [
        (33_000, Some((5, 1))),
        (34_000, Some((5, 1))),
        (50_000, None),
    ] {
        let rid = invoice(&mut r, &r_on, Assignment::Fungible(amount), &[PROXY_URL]).await;
        receive_utxos.push(transfer_of(&r, &rid).receive_utxo.unwrap());
        MOCK_SPAM_RECIPIENT_ASSIGNMENTS.set(spam);
        send_to(&mut a, &a_on, &asset_id, &rid, amount, PROXY_URL, false).await;
        settle_both(&mut a, &a_on, &mut r, &r_on).await;
        assert!(MOCK_SPAM_RECIPIENT_ASSIGNMENTS.with_borrow(|m| m.is_none()));
    }
    assert_eq!(receive_utxos.iter().collect::<HashSet<_>>().len(), 3);
    let mut allocations: Vec<(u64, usize)> = r
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .iter()
        .filter(|u| !u.rgb_allocations.is_empty())
        .map(|u| {
            let sum = u
                .rgb_allocations
                .iter()
                .map(|a| a.assignment.main_amount())
                .sum();
            (sum, u.rgb_allocations.len())
        })
        .collect();
    allocations.sort();
    assert_eq!(allocations, vec![(33_000, 6), (34_000, 6), (50_000, 1)]);

    // A comes first, B is skipped and C is selected
    send_and_settle(&mut r, &r_on, &mut r2, &r2_on, &asset_id, 40_000).await;
    assert_eq!(balance(&r2, &asset_id).settled, 40_000);
    assert_eq!(
        unspent_at(&mut r, &receive_utxos[1])
            .await
            .rgb_allocations
            .len(),
        6
    );
}

/// Send assets X and Y together from a wallet with two UTXOs. UTXO 1 holds X and 6 allocations
/// of Y. UTXO 2 holds 6 allocations of Y. Only UTXO 1 can be spent.
async fn utxo_allocations_limit_across_assets(x_first: bool) {
    let _reset = ResetMocks;
    MOCK_ACCEPT_MULTIPLE_ALLOCATIONS.set(true);
    MOCK_MAX_UTXO_ASSET_ALLOCATIONS.set(Some(10));
    let (mut a, a_on) = nia_wallet(5).await;
    let (mut wd, keys) = wallet_data(vec![AssetSchema::Nia]);
    wd.max_allocations_per_utxo = u32::MAX;
    let (mut r, r_on) = funded_wallet((wd, keys), 1).await;
    let (mut r2, r2_on) = nia_wallet(2).await;

    // the send selects inputs in asset ID order
    let mut ids = [issue(&a, vec![AMOUNT]), issue(&a, vec![AMOUNT + 1])];
    ids.sort();
    let [first, second] = ids;
    let (x, y) = if x_first {
        (first, second)
    } else {
        (second, first)
    };

    let rid = invoice(&mut r, &r_on, Assignment::Fungible(100), &[PROXY_URL]).await;
    send_to(&mut a, &a_on, &x, &rid, 100, PROXY_URL, false).await;
    settle_both(&mut a, &a_on, &mut r, &r_on).await;
    let rid = invoice(&mut r, &r_on, Assignment::Fungible(60), &[PROXY_URL]).await;
    MOCK_SPAM_RECIPIENT_ASSIGNMENTS.set(Some((5, 10)));
    send_to(&mut a, &a_on, &y, &rid, 60, PROXY_URL, false).await;
    settle_both(&mut a, &a_on, &mut r, &r_on).await;
    assert_eq!(colored_allocations(&mut r).await.len(), 7);

    let unsigned = r
        .create_utxos_begin(r_on.clone(), false, false, Some(1), None, 1, true, false)
        .await
        .unwrap();
    let signed = r.sign_psbt(unsigned, None).unwrap();
    r.create_utxos_end(r_on.clone(), signed).await.unwrap();
    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    r.full_sync(r_on.clone()).await.unwrap();
    let rid = invoice(&mut r, &r_on, Assignment::Fungible(30), &[PROXY_URL]).await;
    let utxo_2 = transfer_of(&r, &rid).receive_utxo.unwrap();
    MOCK_SPAM_RECIPIENT_ASSIGNMENTS.set(Some((5, 5)));
    send_to(&mut a, &a_on, &y, &rid, 30, PROXY_URL, false).await;
    settle_both(&mut a, &a_on, &mut r, &r_on).await;
    assert!(MOCK_SPAM_RECIPIENT_ASSIGNMENTS.with_borrow(|m| m.is_none()));

    let rid_x = invoice(&mut r2, &r2_on, Assignment::Fungible(100), &[PROXY_URL]).await;
    // with X first, UTXO 2 alone covers Y but takes Y past the limit
    let y_amount = if x_first { 20 } else { 50 };
    let rid_y = invoice(
        &mut r2,
        &r2_on,
        Assignment::Fungible(y_amount),
        &[PROXY_URL],
    )
    .await;
    let map = HashMap::from([
        (x.clone(), vec![recipient(&rid_x, 100, None, PROXY_URL)]),
        (
            y.clone(),
            vec![recipient(&rid_y, y_amount, None, PROXY_URL)],
        ),
    ]);
    let unsigned = r
        .send_begin(
            r_on.clone(),
            map,
            false,
            1,
            1,
            default_send_expiration(),
            Some(transport_endpoint(PROXY_URL)),
            None,
            false,
        )
        .await
        .unwrap()
        .psbt;
    let signed = r.sign_psbt(unsigned, None).unwrap();
    let txid = r.send_end(r_on.clone(), signed).await.unwrap().txid;
    settle_both(&mut r, &r_on, &mut r2, &r2_on).await;
    assert_eq!(sent(&r, &txid).status, TransferStatus::Settled);
    assert_eq!(balance(&r2, &x).settled, 100);
    assert_eq!(balance(&r2, &y).settled, y_amount);
    assert_eq!(unspent_at(&mut r, &utxo_2).await.rgb_allocations.len(), 6);
}

#[wasm_bindgen_test]
async fn utxo_allocations_limit_across_assets_x_first() {
    utxo_allocations_limit_across_assets(true).await;
}

#[wasm_bindgen_test]
async fn utxo_allocations_limit_across_assets_y_first() {
    utxo_allocations_limit_across_assets(false).await;
}

/// A send loads one transition builder for all the extra allocations of an asset.
#[wasm_bindgen_test]
async fn extra_allocations_share_one_builder() {
    let _reset = ResetMocks;
    MOCK_ACCEPT_MULTIPLE_ALLOCATIONS.set(true);
    let (mut a, a_on) = nia_wallet(5).await;
    let (mut wd, keys) = wallet_data(vec![AssetSchema::Nia]);
    wd.max_allocations_per_utxo = u32::MAX;
    let (mut r, r_on) = funded_wallet((wd, keys), 1).await;
    let (mut r2, r2_on) = nia_wallet(1).await;
    let x = issue(&a, vec![AMOUNT]);
    let y = issue(&a, vec![AMOUNT + 1]);

    let rid = invoice(&mut r, &r_on, Assignment::Fungible(100), &[PROXY_URL]).await;
    send_to(&mut a, &a_on, &x, &rid, 100, PROXY_URL, false).await;
    settle_both(&mut a, &a_on, &mut r, &r_on).await;
    let rid = invoice(&mut r, &r_on, Assignment::Fungible(60), &[PROXY_URL]).await;
    MOCK_SPAM_RECIPIENT_ASSIGNMENTS.set(Some((5, 10)));
    send_to(&mut a, &a_on, &y, &rid, 60, PROXY_URL, false).await;
    settle_both(&mut a, &a_on, &mut r, &r_on).await;
    // the only colored UTXO holds 1 allocation of X and 6 of Y
    assert_eq!(colored_allocations(&mut r).await.len(), 7);

    let rid = invoice(&mut r2, &r2_on, Assignment::Fungible(50), &[PROXY_URL]).await;
    TRANSITION_BUILDERS_LOADED.set(0);
    let (signed, txid) = begin(&mut r, &r_on, &x, &rid, 50, PROXY_URL, false).await;
    // the 6 allocations of Y are extra and share one builder
    assert_eq!(TRANSITION_BUILDERS_LOADED.get(), 1);
    end(&mut r, &r_on, signed).await;
    settle_both(&mut r, &r_on, &mut r2, &r2_on).await;

    assert_eq!(sent(&r, &txid).status, TransferStatus::Settled);
    assert_eq!(balance(&r2, &x).settled, 50);
    assert_eq!(balance(&r, &x).settled, 50);
    assert_eq!(balance(&r, &y).settled, 60);
    let y_allocations = r
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .into_iter()
        .flat_map(|u| u.rgb_allocations)
        .filter(|a| a.asset_id == Some(y.clone()))
        .count();
    assert_eq!(y_allocations, 6);
}

/// A funded wallet with no UTXOs.
async fn noutxo_wallet((wd, keys): (WalletData, SinglesigKeys)) -> (Wallet, Online) {
    let mut wallet = Wallet::new(wd, keys).await.unwrap();
    let online = wallet.go_online(go_online_options(false)).await.unwrap();
    fund_and_sync(&mut wallet, &online, "1.0").await;
    (wallet, online)
}

async fn create_utxos(wallet: &mut Wallet, online: &Online, num: u8, size: Option<u32>) {
    let unsigned = wallet
        .create_utxos_begin(
            online.clone(),
            false,
            false,
            Some(num),
            size,
            1,
            true,
            false,
        )
        .await
        .unwrap();
    let signed = wallet.sign_psbt(unsigned, None).unwrap();
    wallet
        .create_utxos_end(online.clone(), signed)
        .await
        .unwrap();
    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    wallet.full_sync(online.clone()).await.unwrap();
}

async fn utxo_num_allocations(wallet: &mut Wallet, outpoint: &Outpoint) -> Option<usize> {
    wallet
        .list_unspents(None, true, true)
        .await
        .unwrap()
        .into_iter()
        .find(|u| &u.utxo.outpoint == outpoint)
        .map(|u| u.rgb_allocations.len())
}

/// Begin a send of `amount` to `rid` and return the result.
async fn begin_result(
    wallet: &mut Wallet,
    online: &Online,
    asset_id: &str,
    rid: &str,
    amount: u64,
) -> Result<(), Error> {
    let map = HashMap::from([(
        asset_id.to_string(),
        vec![recipient(rid, amount, None, PROXY_URL)],
    )]);
    begin_map(wallet, online, map, false).await.map(|_| ())
}

// the RGB change does not take a UTXO past the limit with the slots of its unpaid invoices
#[wasm_bindgen_test]
async fn change_respects_invoice_slots() {
    let _reset = ResetMocks;
    let (mut a, a_on) = nia_wallet(5).await;
    let (mut wd, keys) = wallet_data(vec![AssetSchema::Nia]);
    wd.max_allocations_per_utxo = 3;
    let (mut r, r_on) = noutxo_wallet((wd, keys)).await;
    let (mut r2, r2_on) = nia_wallet(1).await;
    // tiny UTXOs, so that a send at 1 sat/vB has no BTC change
    create_utxos(&mut r, &r_on, 2, Some(400)).await;
    let asset_id = issue(&a, vec![AMOUNT]);
    for _ in 0..3 {
        send_and_settle(&mut a, &a_on, &mut r, &r_on, &asset_id, 100).await;
    }

    // the invoice goes on the UTXO with 1 allocation (U), the send spends the other one
    let rid = invoice(&mut r, &r_on, Assignment::Any, &[PROXY_URL]).await;
    let utxo_u = transfer_of(&r, &rid).receive_utxo.unwrap();
    assert_eq!(utxo_num_allocations(&mut r, &utxo_u).await, Some(1));
    let rid2 = invoice(&mut r2, &r2_on, Assignment::Any, &[PROXY_URL]).await;
    let res = begin_result(&mut r, &r_on, &asset_id, &rid2, 1).await;
    assert!(
        matches!(res, Err(Error::InsufficientAllocationSlots)),
        "{res:?}"
    );

    // with another UTXO the RGB change goes there
    create_utxos(&mut r, &r_on, 1, None).await;
    let txid = send_to(&mut r, &r_on, &asset_id, &rid2, 1, PROXY_URL, false).await;
    let change_utxos = sent(&r, &txid).change_utxos;
    assert_eq!(change_utxos.len(), 1);
    assert_ne!(change_utxos[0], utxo_u);
    settle_both(&mut r, &r_on, &mut r2, &r2_on).await;
    assert_eq!(sent(&r, &txid).status, TransferStatus::Settled);

    // the invoice can still be paid
    send_to(&mut a, &a_on, &asset_id, &rid, 100, PROXY_URL, false).await;
    settle_both(&mut a, &a_on, &mut r, &r_on).await;
    assert_eq!(transfer_of(&r, &rid).status, TransferStatus::Settled);
    assert_eq!(utxo_num_allocations(&mut r, &utxo_u).await, Some(2));
}

// the RGB change does not take a UTXO past the allocations a bundle can spend
#[wasm_bindgen_test]
async fn change_utxo_allocations_limit() {
    let _reset = ResetMocks;
    MOCK_ACCEPT_MULTIPLE_ALLOCATIONS.set(true);
    MOCK_MAX_UTXO_ASSET_ALLOCATIONS.set(Some(10));
    let (mut a, a_on) = nia_wallet(5).await;
    let (mut wd, keys) = wallet_data(vec![AssetSchema::Nia]);
    wd.max_allocations_per_utxo = u32::MAX;
    let (mut r, r_on) = noutxo_wallet((wd, keys)).await;
    let (mut r2, r2_on) = nia_wallet(1).await;
    // tiny UTXOs, so that a send at 1 sat/vB has no BTC change
    create_utxos(&mut r, &r_on, 2, Some(400)).await;
    let asset_id = issue(&a, vec![1_000_000 + 118]);

    // D gets 1 allocation, S gets 10
    let rid_d = invoice(&mut r, &r_on, Assignment::Any, &[PROXY_URL]).await;
    send_to(
        &mut a, &a_on, &asset_id, &rid_d, 1_000_000, PROXY_URL, false,
    )
    .await;
    settle_both(&mut a, &a_on, &mut r, &r_on).await;
    let rid_s = invoice(&mut r, &r_on, Assignment::Any, &[PROXY_URL]).await;
    MOCK_SPAM_RECIPIENT_ASSIGNMENTS.set(Some((9, 2)));
    send_to(&mut a, &a_on, &asset_id, &rid_s, 118, PROXY_URL, false).await;
    settle_both(&mut a, &a_on, &mut r, &r_on).await;
    assert!(MOCK_SPAM_RECIPIENT_ASSIGNMENTS.with_borrow(|m| m.is_none()));
    let utxo_d = transfer_of(&r, &rid_d).receive_utxo.unwrap();
    let utxo_s = transfer_of(&r, &rid_s).receive_utxo.unwrap();
    assert_ne!(utxo_d, utxo_s);
    assert_eq!(utxo_num_allocations(&mut r, &utxo_d).await, Some(1));
    assert_eq!(utxo_num_allocations(&mut r, &utxo_s).await, Some(10));

    // the send spends S and its 10 allocations go to the change, which D cannot take
    let rid2 = invoice(&mut r2, &r2_on, Assignment::Any, &[PROXY_URL]).await;
    let res = begin_result(&mut r, &r_on, &asset_id, &rid2, 1).await;
    assert!(
        matches!(res, Err(Error::InsufficientAllocationSlots)),
        "{res:?}"
    );

    // with another UTXO the RGB change goes there
    create_utxos(&mut r, &r_on, 1, None).await;
    let txid = send_to(&mut r, &r_on, &asset_id, &rid2, 1, PROXY_URL, false).await;
    let change_utxos = sent(&r, &txid).change_utxos;
    assert_eq!(change_utxos.len(), 1);
    let utxo_change = change_utxos[0].clone();
    assert_ne!(utxo_change, utxo_d);
    assert_ne!(utxo_change, utxo_s);
    settle_both(&mut r, &r_on, &mut r2, &r2_on).await;
    assert_eq!(sent(&r, &txid).status, TransferStatus::Settled);
    assert_eq!(utxo_num_allocations(&mut r, &utxo_d).await, Some(1));
    assert_eq!(utxo_num_allocations(&mut r, &utxo_change).await, Some(10));
}

// the RGB change goes to the BTC change output and to other UTXOs, as many as needed
#[wasm_bindgen_test]
async fn change_spread_over_utxos() {
    let _reset = ResetMocks;
    let (mut a, a_on) = nia_wallet(5).await;
    let (mut wd, keys) = wallet_data(vec![AssetSchema::Nia]);
    wd.max_allocations_per_utxo = 4;
    let (mut r, r_on) = noutxo_wallet((wd, keys)).await;
    let (mut r2, r2_on) = nia_wallet(1).await;
    let ids: Vec<String> = (0..5).map(|_| issue(&a, vec![AMOUNT])).collect();

    // S gets 1 allocation of A, B, C and D
    create_utxos(&mut r, &r_on, 1, None).await;
    for asset_id in &ids[..4] {
        send_and_settle(&mut a, &a_on, &mut r, &r_on, asset_id, 100).await;
    }
    let utxo_s = r
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .into_iter()
        .find(|u| !u.rgb_allocations.is_empty())
        .unwrap()
        .utxo
        .outpoint;
    assert_eq!(utxo_num_allocations(&mut r, &utxo_s).await, Some(4));

    // the 4 change allocations do not fit on the BTC change output alone
    r.wallet_data.max_allocations_per_utxo = 2;
    let rid2 = invoice(&mut r2, &r2_on, Assignment::Any, &[PROXY_URL]).await;
    let res = begin_result(&mut r, &r_on, &ids[0], &rid2, 10).await;
    assert!(
        matches!(res, Err(Error::InsufficientAllocationSlots)),
        "{res:?}"
    );
    r.wallet_data.max_allocations_per_utxo = 4;

    // U1 and U2 get 1 allocation of E each
    create_utxos(&mut r, &r_on, 2, None).await;
    let mut utxos_u = vec![];
    for _ in 0..2 {
        let rid = invoice(&mut r, &r_on, Assignment::Any, &[PROXY_URL]).await;
        utxos_u.push(transfer_of(&r, &rid).receive_utxo.unwrap());
        send_to(&mut a, &a_on, &ids[4], &rid, 100, PROXY_URL, false).await;
        settle_both(&mut a, &a_on, &mut r, &r_on).await;
    }
    assert_ne!(utxos_u[0], utxos_u[1]);
    assert!(!utxos_u.contains(&utxo_s));

    // the BTC change output gets 2 of the 4 change allocations, U1 and U2 get 1 each
    r.wallet_data.max_allocations_per_utxo = 2;
    let txid = send_to(&mut r, &r_on, &ids[0], &rid2, 10, PROXY_URL, false).await;
    let change_utxos = sent(&r, &txid).change_utxos;
    assert_eq!(change_utxos.len(), 1);
    assert_eq!(change_utxos[0].txid, txid);
    settle_both(&mut r, &r_on, &mut r2, &r2_on).await;
    assert_eq!(sent(&r, &txid).status, TransferStatus::Settled);
    assert_eq!(utxo_num_allocations(&mut r, &utxo_s).await, None);
    for utxo in [&change_utxos[0], &utxos_u[0], &utxos_u[1]] {
        assert_eq!(utxo_num_allocations(&mut r, utxo).await, Some(2));
    }
    assert_eq!(balance(&r, &ids[0]).spendable, 90);
    for asset_id in &ids[1..4] {
        assert_eq!(balance(&r, asset_id).spendable, 100);
    }
}

// each change allocation takes its own slot
#[wasm_bindgen_test]
async fn change_allocations_placed_separately() {
    let _reset = ResetMocks;
    let (mut a, a_on) =
        funded_wallet(wallet_data(vec![AssetSchema::Nia, AssetSchema::Ifa]), 5).await;
    let (mut r, r_on) =
        funded_wallet(wallet_data(vec![AssetSchema::Nia, AssetSchema::Ifa]), 1).await;
    let asset_id = a
        .issue_asset_ifa(
            Some(s("IFA")),
            s("Inflatable"),
            0,
            vec![AMOUNT],
            vec![AMOUNT],
            None,
            false,
            None,
            false,
        )
        .unwrap()
        .asset_id;

    a.wallet_data.max_allocations_per_utxo = 1;
    let rid_f = invoice(&mut r, &r_on, Assignment::Any, &[PROXY_URL]).await;
    let rid_i = invoice(&mut r, &r_on, Assignment::Any, &[PROXY_URL]).await;
    let rec_f = recipient(&rid_f, 66, None, PROXY_URL);
    let rec_i = Recipient {
        assignment: Assignment::InflationRight(42),
        ..recipient(&rid_i, 42, None, PROXY_URL)
    };
    let map = HashMap::from([(asset_id.clone(), vec![rec_f, rec_i])]);
    let unsigned = begin_map(&mut a, &a_on, map, false).await.unwrap();
    let signed = a.sign_psbt(unsigned, None).unwrap();
    let txid = a.send_end(a_on.clone(), signed).await.unwrap().txid;
    settle_both(&mut a, &a_on, &mut r, &r_on).await;
    let t = sent(&a, &txid);
    assert_eq!(t.status, TransferStatus::Settled);

    // the BTC change output and a pre-existing UTXO get 1 allocation each
    assert_eq!(t.change_utxos.len(), 2);
    assert_eq!(t.change_utxos.iter().filter(|o| o.txid == txid).count(), 1);
    let unspents = a.list_unspents(None, false, true).await.unwrap();
    let mut change: Vec<Assignment> = t
        .change_utxos
        .iter()
        .flat_map(|o| {
            let unspent = unspents.iter().find(|u| &u.utxo.outpoint == o).unwrap();
            assert_eq!(unspent.rgb_allocations.len(), 1);
            unspent.rgb_allocations.iter().map(|a| a.assignment.clone())
        })
        .collect();
    change.sort();
    let mut expected = vec![
        Assignment::Fungible(AMOUNT - 66),
        Assignment::InflationRight(AMOUNT - 42),
    ];
    expected.sort();
    assert_eq!(change, expected);
}

// a received assignment of a type the invoice does not request is refused
#[wasm_bindgen_test]
async fn receive_assignment_of_another_type() {
    let amount = 42;
    let (mut a, a_on) = funded_wallet(wallet_data(vec![AssetSchema::Ifa]), 5).await;
    let (mut r, r_on) = funded_wallet(wallet_data(vec![AssetSchema::Ifa]), 3).await;
    let asset_id = a
        .issue_asset_ifa(
            Some(s("IFA")),
            s("Inflatable"),
            0,
            vec![AMOUNT],
            vec![AMOUNT],
            None,
            false,
            None,
            false,
        )
        .unwrap()
        .asset_id;
    let pay = async |a: &mut Wallet, rid: &str, donation: bool| {
        let right = Recipient {
            assignment: Assignment::InflationRight(amount),
            ..recipient(rid, amount, None, PROXY_URL)
        };
        let map = HashMap::from([(asset_id.clone(), vec![right])]);
        let unsigned = begin_map(a, &a_on, map, donation).await.unwrap();
        let signed = a.sign_psbt(unsigned, None).unwrap();
        a.send_end(a_on.clone(), signed).await.unwrap().txid
    };

    // an inflation right that pays a fungible invoice is refused, even with the requested amount
    let rid_a = invoice(&mut r, &r_on, Assignment::Fungible(amount), &[PROXY_URL]).await;
    let txid_a = pay(&mut a, &rid_a, false).await;
    refresh(&mut r, &r_on).await;
    assert_eq!(transfer_of(&r, &rid_a).status, TransferStatus::Failed);
    refresh(&mut a, &a_on).await;
    assert_eq!(sent(&a, &txid_a).status, TransferStatus::Failed);

    // an invoice that requests any assignment accepts it
    let rid_b = invoice(&mut r, &r_on, Assignment::Any, &[PROXY_URL]).await;
    let txid_b = pay(&mut a, &rid_b, false).await;
    settle_both(&mut a, &a_on, &mut r, &r_on).await;
    assert_eq!(transfer_of(&r, &rid_b).status, TransferStatus::Settled);
    assert_eq!(sent(&a, &txid_b).status, TransferStatus::Settled);

    // a donation is accepted: the sender broadcasts it at once, so only the receiver refreshes
    let rid_c = invoice(&mut r, &r_on, Assignment::Fungible(amount), &[PROXY_URL]).await;
    pay(&mut a, &rid_c, true).await;
    refresh(&mut r, &r_on).await;
    let t = transfer_of(&r, &rid_c);
    assert_eq!(t.status, TransferStatus::WaitingConfirmations);
    assert_eq!(t.requested_assignment, Some(Assignment::Fungible(amount)));
    assert_eq!(t.assignments, vec![Assignment::InflationRight(amount)]);
}

// a received amount is checked according to the receive amount policy
#[wasm_bindgen_test]
async fn receive_amount_policy() {
    use ReceiveAmountPolicy::*;
    let amount = 66;
    let (mut a, a_on) = nia_wallet(5).await;
    let (mut r, r_on) = nia_wallet(3).await;
    let asset_id = issue(&a, vec![AMOUNT]);
    let rcv = async |r: &mut Wallet, witness: bool, policy| {
        let assignment = Assignment::Fungible(amount);
        let data = rcv_with_policy(r, &r_on, witness, assignment, policy);
        data.await.unwrap().recipient_id
    };
    let pay = async |a: &mut Wallet, recipients: Vec<Recipient>| {
        let map = HashMap::from([(asset_id.clone(), recipients)]);
        let unsigned = begin_map(a, &a_on, map, false).await.unwrap();
        let signed = a.sign_psbt(unsigned, None).unwrap();
        a.send_end(a_on.clone(), signed).await.unwrap().txid
    };
    let blind = |rid: &str, amt| recipient(rid, amt, None, PROXY_URL);
    let witness = |rid: &str, amt| recipient(rid, amt, Some(1000), PROXY_URL);

    // refused: exact underpaid (blind), exact overpaid (witness), at least underpaid (witness)
    let exact_under = rcv(&mut r, false, Exact).await;
    let exact_over = rcv(&mut r, true, Exact).await;
    let at_least_under = rcv(&mut r, true, AtLeast).await;
    let recipients = vec![
        blind(&exact_under, amount - 1),
        witness(&exact_over, amount + 1),
        witness(&at_least_under, amount - 1),
    ];
    let txid = pay(&mut a, recipients).await;
    refresh(&mut r, &r_on).await;
    for (rid, policy) in [
        (&exact_under, Exact),
        (&exact_over, Exact),
        (&at_least_under, AtLeast),
    ] {
        let t = transfer_of(&r, rid);
        assert_eq!(t.status, TransferStatus::Failed);
        assert_eq!(t.receive_amount_policy, Some(policy));
    }
    refresh(&mut a, &a_on).await;
    assert_eq!(sent(&a, &txid).status, TransferStatus::Failed);

    // accepted: exact (blind), at least overpaid (witness), whatever underpaid (witness)
    let exact = rcv(&mut r, false, Exact).await;
    let at_least_over = rcv(&mut r, true, AtLeast).await;
    let whatever_under = rcv(&mut r, true, Whatever).await;
    let recipients = vec![
        blind(&exact, amount),
        witness(&at_least_over, amount + 1),
        witness(&whatever_under, amount - 1),
    ];
    let txid = pay(&mut a, recipients).await;
    settle_both(&mut a, &a_on, &mut r, &r_on).await;
    for (rid, paid) in [
        (&exact, amount),
        (&at_least_over, amount + 1),
        (&whatever_under, amount - 1),
    ] {
        let t = transfer_of(&r, rid);
        assert_eq!(t.status, TransferStatus::Settled);
        assert_eq!(t.assignments, vec![Assignment::Fungible(paid)]);
    }
    assert_eq!(sent(&a, &txid).status, TransferStatus::Settled);
    let balance = r.get_asset_balance(asset_id.clone()).unwrap();
    assert_eq!(balance.settled, amount * 3);
}

pub(super) fn consignment(wallet: &Wallet, asset_id: &str, txid: &str) -> RgbTransfer {
    let bytes = &wallet.transfer_artifacts[txid].consignment_bytes.borrow()[asset_id].clone();
    RgbTransfer::load(&bytes[..]).unwrap()
}

pub(super) fn proven(consignment: &RgbTransfer) -> HashMap<String, bool> {
    consignment
        .bundles
        .iter()
        .map(|bw| (bw.witness_id().to_string(), bw.spv_proof.is_some()))
        .collect()
}

fn stored_proof(wallet: &Wallet, txid: &str) -> bool {
    let runtime = wallet.rgb_runtime().unwrap();
    let txid = RgbTxid::from_str(txid).unwrap();
    runtime
        .stock
        .as_store()
        .witness_spv_proof(txid)
        .unwrap()
        .is_some()
}

/// Stop refusing transaction lookups when a test ends.
struct AllowTxLookups;

impl Drop for AllowTxLookups {
    fn drop(&mut self) {
        refuse_tx_lookups(&[]);
    }
}

// send_end_db_update_only ends a donation with no post, and broadcasts before it reads the
// consignments
#[wasm_bindgen_test]
async fn send_end_db_update_only_donation() {
    let (mut a, a_on) = nia_wallet(4).await;
    let (mut r, r_on) = nia_wallet(2).await;
    let asset_id = issue(&a, vec![AMOUNT, AMOUNT]);
    let donation_begin = async |a: &mut Wallet, r: &mut Wallet| {
        let rid = invoice(r, &r_on, Assignment::Fungible(AMOUNT), &[PROXY_URL]).await;
        let map = HashMap::from([(
            asset_id.clone(),
            vec![recipient(&rid, AMOUNT, None, PROXY_URL)],
        )]);
        let begin = a
            .send_begin(
                a_on.clone(),
                map,
                true,
                1,
                1,
                default_send_expiration(),
                Some(transport_endpoint(PROXY_URL)),
                None,
                false,
            )
            .await
            .unwrap();
        let signed = a.sign_psbt(begin.psbt.clone(), None).unwrap();
        let txid = Psbt::from_str(&signed)
            .unwrap()
            .unsigned_tx
            .compute_txid()
            .to_string();
        (begin, signed, txid)
    };

    let (begin, signed, txid) = donation_begin(&mut a, &mut r).await;
    a.create_consignments(begin.psbt.clone()).await.unwrap();
    let bytes = a.get_send_consignment(&asset_id, &txid);
    assert!(bytes.is_some());
    let b = Wallet::new(a.get_wallet_data(), a.get_keys())
        .await
        .unwrap();
    assert_eq!(b.get_send_consignment(&asset_id, &txid), bytes);
    spy_rpc();
    clear_rpc_hooks();
    let res = a
        .send_end_db_update_only(a_on.clone(), signed.clone())
        .await
        .unwrap();
    assert_eq!(rpc_count("consignment.post"), 0);
    let row = a
        .database
        .get_transfer(sent(&a, &txid).idx)
        .unwrap()
        .unwrap();
    assert_eq!(
        row.consignment_hash,
        Some(hex::encode(sha256_digest(bytes.as_ref().unwrap())))
    );
    assert_eq!(res.txid, txid);
    assert_eq!(res.batch_transfer_idx, begin.batch_transfer_idx.unwrap());
    assert_eq!(res.entropy, begin.details.entropy);
    assert_eq!(sent(&a, &txid).status, TransferStatus::WaitingConfirmations);
    assert_eq!(a.get_send_consignment(&asset_id, &txid), bytes);
    assert!(matches!(
        a.send_end_db_update_only(a_on.clone(), signed).await,
        Err(Error::CannotEndTransfer { txid: t }) if t == txid
    ));

    // with no consignments, the TX is broadcast and kept, and the transfer stays initiated
    let (_, signed_2, txid_2) = donation_begin(&mut a, &mut r).await;
    assert!(matches!(
        a.send_end_db_update_only(a_on.clone(), signed_2).await,
        Err(Error::IO { .. })
    ));
    assert_eq!(sent(&a, &txid_2).status, TransferStatus::Initiated);
    assert!(witness_ord(&a, &txid_2).is_none());
    let b = Wallet::new(a.get_wallet_data(), a.get_keys())
        .await
        .unwrap();
    assert!(
        b.bdk_wallet
            .get_tx(Txid::from_str(&txid_2).unwrap())
            .is_some()
    );
    assert_eq!(sent(&b, &txid_2).status, TransferStatus::Initiated);
}

// update_witnesses updates the witness the stock selects and does not fetch an unknown forced one
#[wasm_bindgen_test]
async fn update_witnesses_one_candidate() {
    let _allow = AllowTxLookups;
    let (mut a, a_on) = nia_wallet(3).await;
    let (mut r, r_on) = nia_wallet(1).await;
    let asset_id = issue(&a, vec![AMOUNT]);
    let rid = invoice(&mut r, &r_on, Assignment::Fungible(AMOUNT), &[PROXY_URL]).await;
    let txid = send_to(&mut a, &a_on, &asset_id, &rid, AMOUNT, PROXY_URL, true).await;
    assert_eq!(witness_ord(&a, &txid), Some(WitnessOrd::Tentative));
    mine_blocks(1).await;
    wait_for_esplora_sync().await;

    let res = a.update_witnesses(a_on.clone(), 0, vec![]).await.unwrap();
    assert!(matches!(witness_ord(&a, &txid), Some(WitnessOrd::Mined(_))));
    assert_eq!(res.succeeded, 1);
    assert!(res.failed.is_empty(), "{:?}", res.failed);

    let unknown = RgbTxid::from_str(&"07".repeat(32)).unwrap();
    refuse_tx_lookups(&[&unknown.to_string()]);
    let res = a
        .update_witnesses(a_on.clone(), u32::MAX, vec![unknown])
        .await
        .unwrap();
    assert_eq!(res.succeeded, 0);
    assert!(res.failed.is_empty(), "{:?}", res.failed);
    assert_eq!(refused_tx_lookups(), 0);

    // a forced witness the stock stores is updated
    let witness = RgbTxid::from_str(&txid).unwrap();
    let res = a
        .update_witnesses(a_on.clone(), u32::MAX, vec![witness, unknown])
        .await
        .unwrap();
    assert_eq!(res.succeeded, 1);
    assert!(res.failed.is_empty(), "{:?}", res.failed);
    assert_eq!(refused_tx_lookups(), 0);
}

// a failed lookup of one witness does not stop the update of the others
#[wasm_bindgen_test]
async fn update_witnesses_two_candidates() {
    let _allow = AllowTxLookups;
    let (mut a, a_on) = nia_wallet(4).await;
    let (mut r, r_on) = nia_wallet(2).await;
    let asset_id = issue(&a, vec![AMOUNT, AMOUNT]);
    let rid_1 = invoice(&mut r, &r_on, Assignment::Fungible(AMOUNT), &[PROXY_URL]).await;
    let txid_1 = send_to(&mut a, &a_on, &asset_id, &rid_1, AMOUNT, PROXY_URL, true).await;
    let rid_2 = invoice(&mut r, &r_on, Assignment::Fungible(AMOUNT), &[PROXY_URL]).await;
    let txid_2 = send_to(&mut a, &a_on, &asset_id, &rid_2, AMOUNT, PROXY_URL, true).await;
    assert_eq!(witness_ord(&a, &txid_1), Some(WitnessOrd::Tentative));
    assert_eq!(witness_ord(&a, &txid_2), Some(WitnessOrd::Tentative));
    mine_blocks(1).await;
    wait_for_esplora_sync().await;

    refuse_tx_lookups(&[&txid_2]);
    let res = a.update_witnesses(a_on.clone(), 0, vec![]).await.unwrap();
    let witness_2 = RgbTxid::from_str(&txid_2).unwrap();
    assert!(matches!(
        witness_ord(&a, &txid_1),
        Some(WitnessOrd::Mined(_))
    ));
    assert_eq!(res.succeeded, 1);
    assert_eq!(res.failed.keys().collect::<Vec<_>>(), vec![&witness_2]);
    // rgb-ops renders the stock error as the TXID only, so no error text is asserted
    assert_eq!(res.failed[&witness_2], witness_2.to_string());
    assert_eq!(witness_ord(&a, &txid_2), Some(WitnessOrd::Tentative));
}

// a consignment carries the SPV proof of each mined history witness, and the receiver checks it
// without fetching the witness; the wallet-less fill sets the proofs a consignment misses and keeps
// the ones it has
#[wasm_bindgen_test]
async fn spv_proofs() {
    let _allow = AllowTxLookups;
    let (mut a, a_on) = nia_wallet(2).await;
    let (mut b, b_on) = nia_wallet(2).await;
    let (mut c, c_on) = nia_wallet(2).await;
    let asset_id = issue(&a, vec![AMOUNT]);

    let txid_1 = send(
        &mut a,
        &a_on,
        &mut b,
        &b_on,
        &asset_id,
        Assignment::Fungible(100),
    )
    .await;
    settle_both(&mut a, &a_on, &mut b, &b_on).await;

    // a failed color_psbt_and_consume does not change the stock, live or after a reload.
    // The abort fires after consume_fascia and stops the SPV proof lookup of txid_1.
    assert!(!stored_proof(&a, &txid_1));
    let mut psbt = psbt_to_color(&mut a, false).await;
    let before = state(&a);
    let allocations_before = allocations(&mut a).await;
    let controller = Rc::new(AbortController::new());
    ABORT_AT.with_borrow_mut(|at| *at = Some(("color_psbt_and_consume", controller.clone())));
    let res = crate::abort::scope(
        Some(controller.signal()),
        a.color_psbt_and_consume(&mut psbt, coloring_info(&asset_id, AMOUNT - 100)),
    )
    .await;
    ABORT_AT.with_borrow_mut(|at| *at = None);
    assert_eq!(res.err(), Some(Error::Aborted));
    assert_eq!(state(&a), before);
    a.flush().await.unwrap();
    let mut a2 = Wallet::new(a.get_wallet_data(), a.get_keys())
        .await
        .unwrap();
    assert_eq!(allocations(&mut a2).await, allocations_before);
    assert_eq!(state(&a2)["stock"], before["stock"]);

    // own send: A spends its change from txid_1
    let txid_2 = send(
        &mut a,
        &a_on,
        &mut c,
        &c_on,
        &asset_id,
        Assignment::Fungible(50),
    )
    .await;
    let ac = consignment(&a, &asset_id, &txid_2);
    let proofs = proven(&ac);
    assert!(proofs[&txid_1]);
    assert!(!proofs[&txid_2]);
    assert!(stored_proof(&a, &txid_1));

    let bytes = a.transfer_artifacts[&txid_2].consignment_bytes.borrow()[&asset_id].clone();
    let empty = SpvProofFill {
        without_proof: vec![],
        rewritten: false,
    };

    // the wallet-less fill reports the unmined witness and does not look up the proven one
    refuse_tx_lookups(&[&txid_1]);
    assert_eq!(
        fill_spv_proofs(&bytes, &esplora_config()).await.unwrap(),
        (
            SpvProofFill {
                without_proof: vec![WitnessWithoutProof {
                    txid: txid_2.clone(),
                    details: s("TX is unknown or not mined"),
                }],
                rewritten: false,
            },
            None
        )
    );
    assert_eq!(refused_tx_lookups(), 0);
    refuse_tx_lookups(&[]);

    // C settles the transfer with the lookups of txid_1 refused
    for _ in 0..3 {
        refuse_tx_lookups(&[&txid_1]);
        c.full_sync(c_on.clone()).await.unwrap();
        for (idx, refreshed) in c.refresh(c_on.clone(), None, vec![], false).await.unwrap() {
            assert!(
                refreshed.failure.is_none(),
                "transfer {idx}: {:?}",
                refreshed.failure
            );
        }
        assert_eq!(refused_tx_lookups(), 0);
        refuse_tx_lookups(&[]);
        a.full_sync(a_on.clone()).await.unwrap();
        a.refresh(a_on.clone(), None, vec![], false).await.unwrap();
        mine_blocks(1).await;
        wait_for_esplora_sync().await;
    }
    let received: Vec<Transfer> = c
        .list_transfers(AssetFilter::Id(asset_id.clone()), TransferScope::All)
        .unwrap()
        .into_iter()
        .filter(|t| t.kind == TransferKind::ReceiveBlind)
        .collect();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].status, TransferStatus::Settled);
    assert_eq!(balance(&c, &asset_id).settled, 50);
    assert!(stored_proof(&c, &txid_1));

    // a carried proof replaces the lookup of its witness
    let witness_1 = RgbTxid::from_str(&txid_1).unwrap();

    // update_witnesses resolves a stored witness from the header of its stored proof
    c.rgb_runtime()
        .unwrap()
        .upsert_witness(witness_1, WitnessOrd::Tentative)
        .unwrap();
    refuse_tx_lookups(&[&txid_1]);
    let res = c
        .update_witnesses(c_on.clone(), u32::MAX, vec![])
        .await
        .unwrap();
    assert_eq!(refused_tx_lookups(), 0);
    refuse_tx_lookups(&[]);
    assert_eq!(res.succeeded, 1);
    assert!(res.failed.is_empty(), "{:?}", res.failed);
    assert!(matches!(
        witness_ord(&c, &txid_1),
        Some(WitnessOrd::Mined(_))
    ));

    // store `proof` for txid_1 and make it tentative again with upsert_witness
    let good = c
        .rgb_runtime()
        .unwrap()
        .stock
        .as_store()
        .witness_spv_proof(witness_1)
        .unwrap()
        .unwrap();
    let set_proof = |proof: &SpvProof| {
        c.rgb_runtime()
            .unwrap()
            .stock
            .store_spv_proofs([(witness_1, proof.clone())])
            .unwrap();
    };
    let tentative_with = async |proof: &SpvProof| {
        set_proof(proof);
        c.upsert_witness(witness_1, WitnessOrd::Tentative)
            .await
            .unwrap();
        let stored = Wallet::new(c.get_wallet_data(), c.get_keys())
            .await
            .unwrap();
        assert_eq!(witness_ord(&stored, &txid_1), Some(WitnessOrd::Tentative));
    };

    // a failed header lookup fails the witness, with its TX available, and keeps its ord
    let mut above_tip = good.clone();
    above_tip.block_height = NonZeroU32::MAX;
    tentative_with(&above_tip).await;
    let res = c
        .update_witnesses(c_on.clone(), u32::MAX, vec![])
        .await
        .unwrap();
    assert_eq!(res.succeeded, 0);
    assert_eq!(res.failed.keys().collect::<Vec<_>>(), vec![&witness_1]);
    // rgb-ops renders the stock error as the TXID only, so no error text is asserted
    assert_eq!(res.failed[&witness_1], witness_1.to_string());
    assert_eq!(witness_ord(&c, &txid_1), Some(WitnessOrd::Tentative));

    // a proof the header refutes falls back to the TX lookup
    let mut refuted = good.clone();
    let mut nodes: Vec<TxMerkleNode> = refuted.merkle.iter().copied().collect();
    nodes[0] = TxMerkleNode::from_byte_array([0xab; 32]);
    refuted.merkle = Confined::try_from(nodes).unwrap();
    tentative_with(&refuted).await;
    refuse_tx_lookups(&[&txid_1]);
    let res = c
        .update_witnesses(c_on.clone(), u32::MAX, vec![])
        .await
        .unwrap();
    assert!(refused_tx_lookups() > 0);
    refuse_tx_lookups(&[]);
    assert_eq!(res.failed.keys().collect::<Vec<_>>(), vec![&witness_1]);
    // rgb-ops renders the stock error as the TXID only, so no error text is asserted
    assert_eq!(res.failed[&witness_1], witness_1.to_string());
    let res = c
        .update_witnesses(c_on.clone(), u32::MAX, vec![])
        .await
        .unwrap();
    assert_eq!(res.succeeded, 1);
    assert!(res.failed.is_empty(), "{:?}", res.failed);
    assert!(matches!(
        witness_ord(&c, &txid_1),
        Some(WitnessOrd::Mined(_))
    ));
    set_proof(&good);
    let height = ac
        .bundles
        .iter()
        .find(|bw| bw.witness_id() == witness_1)
        .and_then(|bw| bw.spv_proof.as_ref())
        .unwrap()
        .block_height;
    refuse_tx_lookups(&[&txid_1]);
    let resolver = c.prefetch_consignment_witnesses(&ac, None).await.unwrap();
    assert_eq!(refused_tx_lookups(), 0);
    refuse_tx_lookups(&[]);
    assert!(resolver.resolve_witness(witness_1).is_err());
    assert!(resolver.get_block_header(height).is_ok());

    // a proof that does not verify makes the receiver fetch the witness
    let mut broken = ac.clone();
    for bw in broken.bundles.iter_mut() {
        if bw.witness_id() == witness_1 {
            let proof = bw.spv_proof.as_mut().unwrap();
            let mut nodes: Vec<TxMerkleNode> = proof.merkle.iter().copied().collect();
            assert!(!nodes.is_empty());
            nodes[0] = TxMerkleNode::from_byte_array([0xab; 32]);
            proof.merkle = Confined::try_from(nodes).unwrap();
        }
    }
    let resolver = c
        .prefetch_consignment_witnesses(&broken, None)
        .await
        .unwrap();
    assert!(matches!(
        resolver.resolve_witness(witness_1),
        Ok(WitnessStatus::Resolved(_, WitnessOrd::Mined(_)))
    ));

    // once mined, the missing proof is set
    let proof_1 = proof_of(&bytes, &txid_1).unwrap();
    let (fill, filled) = fill_spv_proofs(&bytes, &esplora_config()).await.unwrap();
    assert_eq!(
        fill,
        SpvProofFill {
            without_proof: vec![],
            rewritten: true,
        }
    );
    let filled = filled.unwrap();
    assert_eq!(proof_of(&filled, &txid_1), Some(proof_1));
    let proof_2 = proof_of(&filled, &txid_2).unwrap();

    // the set proof replaces the lookup of its witness
    refuse_tx_lookups(&[&txid_2]);
    let resolver = c
        .prefetch_consignment_witnesses(&RgbTransfer::load(&filled[..]).unwrap(), None)
        .await
        .unwrap();
    assert_eq!(refused_tx_lookups(), 0);
    refuse_tx_lookups(&[]);
    assert!(
        resolver
            .resolve_witness(RgbTxid::from_str(&txid_2).unwrap())
            .is_err()
    );
    // the proof is verified against the block header, so the validation reports its hash
    let block_hash_2 = resolver
        .get_block_header(proof_2.block_height)
        .unwrap()
        .block_hash()
        .to_string();
    let (status, warnings) = validated_status(&filled, &txid_2).await;
    assert!(matches!(
        status,
        WitnessValidationStatus::Mined { height, block_hash: Some(hash), .. }
            if height == proof_2.block_height.get() && hash == block_hash_2
    ));
    assert!(warnings.is_empty());

    // a second fill looks up nothing and returns no bytes
    refuse_tx_lookups(&[&txid_1, &txid_2]);
    assert_eq!(
        fill_spv_proofs(&filled, &esplora_config()).await.unwrap(),
        (empty.clone(), None)
    );
    assert_eq!(refused_tx_lookups(), 0);
    refuse_tx_lookups(&[]);

    // an existing proof is kept, even a stale one
    let witness_2 = RgbTxid::from_str(&txid_2).unwrap();
    let edited = |f: fn(&mut WitnessBundle)| {
        let mut consignment = RgbTransfer::load(&filled[..]).unwrap();
        assert!(consignment.modify_bundle(witness_2, f));
        let mut bytes = vec![];
        consignment.save(&mut bytes).unwrap();
        bytes
    };
    // a changed sibling makes the proof invalid. A changed position does not always do it
    let stale = edited(|bw| {
        let proof = bw.spv_proof.as_mut().unwrap();
        let mut nodes: Vec<TxMerkleNode> = proof.merkle.iter().copied().collect();
        nodes[0] = TxMerkleNode::from_byte_array(nodes[0].to_byte_array().map(|b| !b));
        proof.merkle = Confined::try_from(nodes).unwrap();
    });
    assert_eq!(
        fill_spv_proofs(&stale, &esplora_config()).await.unwrap(),
        (empty, None)
    );
    let (status, warnings) = validated_status(&stale, &txid_2).await;
    assert!(matches!(
        warnings.as_slice(),
        [ValidationWarning::InvalidSpvProof { txid, .. }] if *txid == txid_2
    ));
    assert!(matches!(
        status,
        WitnessValidationStatus::Mined { height, block_hash: None, .. }
            if height == proof_2.block_height.get()
    ));

    // a dropped proof is set again
    let dropped = edited(|bw| bw.spv_proof = None);
    let (fill, refilled) = fill_spv_proofs(&dropped, &esplora_config()).await.unwrap();
    assert!(fill.rewritten);
    assert_eq!(proof_of(&refilled.unwrap(), &txid_2), Some(proof_2));
}

async fn validated_status(
    bytes: &[u8],
    txid: &str,
) -> (WitnessValidationStatus, Vec<ValidationWarning>) {
    let validation = validate_consignment(
        bytes,
        &esplora_config(),
        &HashMap::new(),
        None,
        &ValidationOptions {
            bitcoin_network: BitcoinNetwork::Regtest,
            offchain_txid: None,
            expected_asset_id: None,
            inspect: None,
        },
    )
    .await
    .unwrap();
    let witness = validation
        .witnesses
        .iter()
        .find(|w| w.txid == txid)
        .unwrap();
    (witness.status.clone(), validation.warnings)
}

fn proof_of(bytes: &[u8], txid: &str) -> Option<SpvProof> {
    let witness_id = RgbTxid::from_str(txid).unwrap();
    RgbTransfer::load(bytes)
        .unwrap()
        .bundles
        .iter()
        .find(|bw| bw.witness_id() == witness_id)
        .unwrap()
        .spv_proof
        .clone()
}

#[wasm_bindgen_test]
async fn send_and_refresh_are_atomic() {
    let _allow = AllowTxLookups;
    let (mut a, a_on) = nia_wallet(3).await;
    let (mut b, b_on) = nia_wallet(1).await;
    assert_no_partial_change(&mut b, "go_online", 0, async |w| {
        w.go_online(go_online_options(false)).await
    })
    .await;
    assert_no_partial_change(&mut a, "issue_asset_nia", 0, async |w| {
        w.issue_asset_nia(s("NIA"), s("Fixed"), 0, vec![1000, 1000])
    })
    .await;
    let asset_id = a
        .issue_asset_nia(s("NIA"), s("Fixed"), 0, vec![1000])
        .unwrap()
        .asset_id;
    let endpoints = vec![transport_endpoint(PROXY_URL)];
    assert_no_partial_change(&mut b, "blind_receive", 0, async |w| {
        let exp = default_rcv_expiration();
        blind_rcv(w, &b_on, None, Assignment::Any, exp, endpoints.clone()).await
    })
    .await;
    assert_no_partial_change(&mut b, "witness_receive", 0, async |w| {
        let exp = default_rcv_expiration();
        witness_rcv(w, &b_on, None, Assignment::Any, exp, endpoints.clone()).await
    })
    .await;
    let exp = default_rcv_expiration();
    let blind = blind_rcv(&mut b, &b_on, None, Assignment::Any, exp, endpoints.clone())
        .await
        .unwrap()
        .recipient_id;
    let witness = witness_rcv(&mut b, &b_on, None, Assignment::Any, exp, endpoints)
        .await
        .unwrap()
        .recipient_id;

    let send_begin = async |w: &mut Wallet, recipient: Recipient| {
        w.send_begin(
            a_on.clone(),
            HashMap::from([(asset_id.clone(), vec![recipient])]),
            false,
            1,
            1,
            default_send_expiration(),
            Some(transport_endpoint(PROXY_URL)),
            None,
            false,
        )
        .await
    };
    assert_no_partial_change(&mut a, "send_begin", 0, async |w| {
        send_begin(w, recipient(&blind, 100, None, PROXY_URL)).await
    })
    .await;
    let (signed, history) = begin(&mut a, &a_on, &asset_id, &blind, 100, PROXY_URL, false).await;
    end(&mut a, &a_on, signed).await;
    b.refresh(b_on.clone(), None, vec![], false).await.unwrap();
    let txids = assert_no_partial_change(&mut a, "refresh", 1, async |w| {
        w.refresh(a_on.clone(), None, vec![], true).await
    })
    .await;
    assert_eq!(txids, vec![history.clone()]);
    a.refresh(a_on.clone(), None, vec![], true).await.unwrap();
    assert_eq!(
        transfer_of(&a, &blind).status,
        TransferStatus::WaitingConfirmations
    );
    // the next send spends the change of this one
    settle_both(&mut a, &a_on, &mut b, &b_on).await;

    let unsigned = assert_abort_restores(&mut a, "send_begin", async |w| {
        send_begin(w, recipient(&witness, 100, Some(1000), PROXY_URL)).await
    })
    .await
    .psbt;
    let signed = a.sign_psbt(unsigned, None).unwrap();
    let psbt = Psbt::from_str(&signed).unwrap();
    let txid = psbt.unsigned_tx.compute_txid().to_string();
    spy_rpc();
    clear_rpc_hooks();
    // the indexer gives no SPV proof of the history witness to the failed call
    refuse_tx_lookups(&[&history]);
    a.backup("pw").unwrap();
    assert!(!a.backup_info().unwrap());
    let mut before = state(&a);
    crate::utils::FAULT.with(|f| f.set(Some("send_end")));
    assert_eq!(
        a.send_end(a_on.clone(), signed.clone()).await.err(),
        Some(Error::Internal {
            details: s("fault injected in send_end")
        })
    );
    // the call keeps only the posted consignment, the signed TX and the used flags, and needs a
    // new backup
    let mut after = state(&a);
    for state in [&mut before, &mut after] {
        state["db"]["backup_info"]["last_operation_timestamp"].take();
        let kept = &mut state["transfer_artifacts"][txid.as_str()];
        kept["consignment_bytes"].take();
        kept["signed_tx"].take();
        for info in kept["asset_infos"].as_object_mut().unwrap().values_mut() {
            for recipient in info["recipients"].as_array_mut().unwrap() {
                for endpoint in recipient["transport_endpoints"].as_array_mut().unwrap() {
                    endpoint["used"].take();
                }
            }
        }
    }
    assert_eq!(after, before);
    assert!(a.backup_info().unwrap());
    let tx = psbt.extract_tx().unwrap();
    assert_eq!(
        a.transfer_artifacts[&txid].signed_tx,
        Some(bdk_wallet::bitcoin::consensus::serialize(&tx))
    );

    // the proxy registered the operation before the failed commit, and the call keeps the
    // consignment it posted
    assert_eq!(rpc_count("ack.prepare"), 1);
    assert_eq!(rpc_count("consignment.post"), 1);
    let hash = js_sys::Reflect::get(&rpc_capture("consignment.post"), &"consignment_hash".into())
        .unwrap()
        .as_string()
        .unwrap();
    clear_rpc_hooks();
    let posted = a.get_send_consignment(&asset_id, &txid).unwrap();
    assert_eq!(hex::encode(sha256_digest(&posted)), hash);
    assert!(!proven(&RgbTransfer::load(&posted[..]).unwrap())[&history]);

    // after a reload the history witness has an SPV proof, and the retry completes with the
    // posted consignment
    refuse_tx_lookups(&[]);
    let mut a = Wallet::new(a.get_wallet_data(), a.get_keys())
        .await
        .unwrap();
    let a_on = a.go_online(go_online_options(false)).await.unwrap();
    assert_eq!(sent(&a, &txid).status, TransferStatus::Initiated);
    let proof = a.indexer().get_spv_proof(&history.parse().unwrap()).await;
    assert!(proof.unwrap().is_some());
    // the proxy takes the prepare again with the posted hash, and the retry posts nothing
    end(&mut a, &a_on, signed).await;
    assert_eq!(rpc_count("ack.prepare"), 1);
    assert_eq!(rpc_count("consignment.post"), 0);
    assert_eq!(a.get_send_consignment(&asset_id, &txid), Some(posted));
    assert_eq!(sent(&a, &txid).status, TransferStatus::WaitingCounterparty);
    settle_both(&mut a, &a_on, &mut b, &b_on).await;
    assert_eq!(transfer_of(&b, &witness).status, TransferStatus::Settled);
}

// a send interrupted after its post is ended again after a reload, with the same consignment
#[wasm_bindgen_test]
async fn send_end_again_same_consignment() {
    let _allow = AllowTxLookups;
    let (mut a, a_on) = nia_wallet(3).await;
    let (mut r, r_on) = nia_wallet(2).await;
    let asset_id = issue(&a, vec![AMOUNT]);
    let rid = invoice(&mut r, &r_on, Assignment::Fungible(100), &[PROXY_URL]).await;
    let history = send_to(&mut a, &a_on, &asset_id, &rid, 100, PROXY_URL, false).await;
    settle_both(&mut a, &a_on, &mut r, &r_on).await;
    assert!(!stored_proof(&a, &history));

    let rid = invoice(&mut r, &r_on, Assignment::Fungible(66), &[PROXY_URL]).await;
    let (signed, txid) = begin(&mut a, &a_on, &asset_id, &rid, 66, PROXY_URL, false).await;
    // the first end gets no SPV proof of the history witness
    refuse_tx_lookups(&[&history]);
    let hash = {
        let mut call = Box::pin(a.send_end(a_on, signed.clone()));
        run_until_posted(call.as_mut()).await
    };
    release_rpc();

    refuse_tx_lookups(&[]);
    let (mut a, a_on) = saved_wallet(&a).await;
    let proof = a.indexer().get_spv_proof(&history.parse().unwrap()).await;
    assert!(proof.unwrap().is_some());
    let begun = sent(&a, &txid);
    assert_eq!(begun.status, TransferStatus::Initiated);
    let posted = a.get_send_consignment(&asset_id, &txid).unwrap();
    assert_eq!(hex::encode(sha256_digest(&posted)), hash);
    assert!(!proven(&consignment(&a, &asset_id, &txid))[&history]);
    a.create_consignments(signed.clone()).await.unwrap();
    assert_eq!(
        a.get_send_consignment(&asset_id, &txid),
        Some(posted.clone())
    );

    clear_rpc_hooks();
    let res = a.send_end(a_on.clone(), signed).await.unwrap();
    assert_eq!(
        (&res.txid, res.batch_transfer_idx),
        (&txid, begun.batch_transfer_idx)
    );
    assert_eq!(rpc_count("consignment.post"), 1);
    let reposted =
        js_sys::Reflect::get(&rpc_capture("consignment.post"), &"consignment_hash".into()).unwrap();
    assert_eq!(reposted.as_string().as_ref(), Some(&hash));
    assert_eq!(a.get_send_consignment(&asset_id, &txid), Some(posted));
    let row = a.database.get_transfer(begun.idx).unwrap().unwrap();
    assert_eq!(row.consignment_hash, Some(hash));
    settle_both(&mut a, &a_on, &mut r, &r_on).await;
    assert_eq!(sent(&a, &txid).status, TransferStatus::Settled);
    assert_eq!(transfer_of(&r, &rid).status, TransferStatus::Settled);
    assert_eq!(balance(&r, &asset_id).settled, 166);
}

// a donation ends with the signed TX in its consignment, also when one was created before
#[wasm_bindgen_test]
async fn send_end_replaces_created_consignments() {
    let (mut a, a_on) = nia_wallet(2).await;
    let (mut r, r_on) = nia_wallet(1).await;
    let asset_id = issue(&a, vec![AMOUNT]);
    let rid = invoice(&mut r, &r_on, Assignment::Fungible(66), &[PROXY_URL]).await;
    let (signed, txid) = begin(&mut a, &a_on, &asset_id, &rid, 66, PROXY_URL, true).await;
    let witness_signed = |a: &Wallet| {
        consignment(a, &asset_id, &txid)
            .bundles
            .iter()
            .find(|b| b.witness_id().to_string() == txid)
            .is_some_and(|b| Wallet::donation_signed_tx(&b.tx).is_some())
    };
    a.create_consignments(signed.clone()).await.unwrap();
    assert!(!witness_signed(&a));
    end(&mut a, &a_on, signed).await;
    assert!(witness_signed(&a));
    settle_both(&mut a, &a_on, &mut r, &r_on).await;
    assert_eq!(sent(&a, &txid).status, TransferStatus::Settled);
    assert_eq!(transfer_of(&r, &rid).status, TransferStatus::Settled);
}

// a one-step send that fails or is dropped leaves no initiated send in IndexedDB
#[wasm_bindgen_test]
async fn failed_send_leaves_no_initiated_send() {
    let (mut a, a_on) = nia_wallet(2).await;
    let (mut r, r_on) = nia_wallet(1).await;
    let asset_id = issue(&a, vec![AMOUNT]);
    let rid = invoice(&mut r, &r_on, Assignment::Fungible(66), &[PROXY_URL]).await;
    let key = a.idb_key();
    let assert_not_stored = async || {
        let stored = load_snapshot(&key).await.unwrap().unwrap();
        assert!(stored.transfer_artifacts.is_empty());
        let batches = stored.db.iter_batch_transfers().unwrap();
        assert!(
            batches
                .iter()
                .all(|b| b.status != TransferStatus::Initiated)
        );
    };
    let send = async |a: &mut Wallet| {
        let map = HashMap::from([(asset_id.clone(), vec![recipient(&rid, 66, None, PROXY_URL)])]);
        let endpoint = Some(transport_endpoint(PROXY_URL));
        let expiration = default_send_expiration();
        a.send(a_on.clone(), map, false, 1, 1, expiration, endpoint)
            .await
    };

    clear_rpc_hooks();
    rpc_fail(PROXY_URL, "ack.prepare");
    assert!(send(&mut a).await.is_err());
    assert_eq!(rpc_count("ack.prepare"), 1);
    assert_not_stored().await;

    {
        let mut call = Box::pin(send(&mut a));
        run_until_posted(call.as_mut()).await;
    }
    release_rpc();
    assert_not_stored().await;
}

// A send fails after its posts and before its commit. The receives of the wallet then share its
// TXID, and the retry updates only the batch that the begin saved.
#[wasm_bindgen_test]
async fn send_to_oneself_crash() {
    let (mut a, a_on) = nia_wallet(5).await;
    let asset_id = issue(&a, vec![AMOUNT]);
    let r1 = invoice(&mut a, &a_on, Assignment::Fungible(66), &[PROXY_URL]).await;
    let r2 = witness_rcv(
        &mut a,
        &a_on,
        None,
        Assignment::Fungible(33),
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap()
    .recipient_id;
    let map = HashMap::from([(
        asset_id,
        vec![
            recipient(&r1, 66, None, PROXY_URL),
            recipient(&r2, 33, Some(1000), PROXY_URL),
        ],
    )]);
    let begin = a
        .send_begin(
            a_on.clone(),
            map,
            false,
            1,
            1,
            default_send_expiration(),
            Some(transport_endpoint(PROXY_URL)),
            None,
            false,
        )
        .await
        .unwrap();
    let begun = begin.batch_transfer_idx.unwrap();
    // the inspection marks the blinded output to this wallet as ours
    let inspection = a
        .inspect_fascia(
            begin.psbt.clone(),
            &begin.details.fascia,
            Some(begin.details.entropy),
            u64::MAX,
            u32::MAX,
        )
        .unwrap();
    let concealed: Vec<_> = inspection.operations[0].transitions[0]
        .outputs
        .iter()
        .filter(|o| o.is_concealed)
        .map(|o| (o.assignment.clone(), o.is_ours))
        .collect();
    assert_eq!(concealed, vec![(Assignment::Fungible(66), Some(true))]);
    let signed = a.sign_psbt(begin.psbt.clone(), None).unwrap();
    let txid = Psbt::from_str(&signed)
        .unwrap()
        .unsigned_tx
        .compute_txid()
        .to_string();

    spy_rpc();
    clear_rpc_hooks();
    crate::utils::FAULT.with(|f| f.set(Some("send_end")));
    assert_eq!(
        a.send_end(a_on.clone(), signed.clone()).await.err(),
        Some(Error::Internal {
            details: s("fault injected in send_end")
        })
    );
    assert_eq!(rpc_count("consignment.post"), 2);
    assert_eq!(sent(&a, &txid).status, TransferStatus::Initiated);
    let of_txid = |w: &Wallet| -> Vec<Transfer> {
        w.list_transfers(AssetFilter::AnyOrNone, TransferScope::All)
            .unwrap()
            .into_iter()
            .filter(|t| t.txid.as_deref() == Some(&txid))
            .collect()
    };
    let batches =
        |w: &Wallet| -> HashSet<i32> { of_txid(w).iter().map(|t| t.batch_transfer_idx).collect() };
    refresh(&mut a, &a_on).await;
    assert_eq!(batches(&a).len(), 3);

    clear_rpc_hooks();
    let res = a.send_end(a_on.clone(), signed).await.unwrap();
    assert_eq!(res.batch_transfer_idx, begun);
    assert_eq!(rpc_count("consignment.post"), 0);
    assert_eq!(batches(&a).len(), 3);
    let transfers = of_txid(&a);
    assert!(
        transfers
            .iter()
            .all(|t| t.status != TransferStatus::Initiated)
    );
    let count = |k: TransferKind| transfers.iter().filter(|t| t.kind == k).count();
    assert_eq!(count(TransferKind::Send), 2);
    assert_eq!(count(TransferKind::ReceiveBlind), 1);
    assert_eq!(count(TransferKind::ReceiveWitness), 1);
    let begin_psbt = Psbt::from_str(&begin.psbt).unwrap().serialize();
    assert!(
        transfers
            .iter()
            .filter(|t| t.kind == TransferKind::Send)
            .all(|t| t.psbt.as_ref() == Some(&begin_psbt))
    );
}

#[wasm_bindgen_test]
async fn failed_receive_saves_revealed_addresses() {
    let (mut b, b_on) = nia_wallet(1).await;
    let revealed = |w: &Wallet| w.bdk_wallet.spk_index().last_revealed_indices();
    let endpoints = vec![transport_endpoint(PROXY_URL)];
    let fail = async |w: &mut Wallet| {
        crate::utils::FAULT.with(|f| f.set(Some("witness_receive")));
        let exp = default_rcv_expiration();
        let res = witness_rcv(w, &b_on, None, Assignment::Any, exp, endpoints.clone()).await;
        crate::utils::FAULT.with(|f| f.set(None));
        res.err()
    };
    let before = revealed(&b);
    assert_eq!(
        fail(&mut b).await,
        Some(Error::Internal {
            details: s("fault injected in witness_receive")
        })
    );
    assert_ne!(revealed(&b), before);
    // a reload at once finds the revealed address
    let copy = Wallet::new(b.get_wallet_data(), b.get_keys())
        .await
        .unwrap();
    assert_eq!(revealed(&copy), revealed(&b));
    // another wallet saves, so IndexedDB refuses the writes of `b`
    copy.flush().await.unwrap();
    let res = fail(&mut b).await;
    assert!(
        matches!(&res, Some(Error::Database { details })
            if details.contains("IndexedDB keeps snapshot")
                && details.contains("fault injected in witness_receive")),
        "{res:?}"
    );
    crate::utils::FAULT.with(|f| f.set(Some("get_address")));
    let res = b.get_address();
    assert!(
        matches!(&res, Err(Error::Database { details })
            if details.contains("IndexedDB keeps snapshot")
                && details.contains("fault injected in get_address")),
        "{res:?}"
    );
}

// a send_end whose save fails does not save the end later in the call
#[wasm_bindgen_test]
async fn send_end_save_failure_is_not_saved_again() {
    let (mut a, a_on) = nia_wallet(2).await;
    let (mut r, r_on) = nia_wallet(1).await;
    let asset_id = issue(&a, vec![AMOUNT]);
    let rid = invoice(&mut r, &r_on, Assignment::Fungible(100), &[PROXY_URL]).await;
    let (signed, txid) = begin(&mut a, &a_on, &asset_id, &rid, 100, PROXY_URL, false).await;
    let key = a.idb_key();
    let mut call = Box::pin(a.send_end(a_on.clone(), signed));
    run_until_posted(call.as_mut()).await;
    // IndexedDB holds the next snapshot of a, so it refuses only the last save of the end
    let mut stored = load_snapshot(&key).await.unwrap().unwrap();
    stored.sequence += 1;
    save_snapshot(&key, &stored, None).await.unwrap();
    release_rpc();
    assert!(matches!(call.await, Err(Error::Database { .. })));
    let saved = Wallet::new(a.get_wallet_data(), a.get_keys())
        .await
        .unwrap();
    assert_eq!(sent(&saved, &txid).status, TransferStatus::Initiated);
}

const WAITING_SAFE_HEIGHT: RefreshFilter = RefreshFilter {
    status: RefreshTransferStatus::WaitingSafeHeight,
    incoming: true,
};

/// Receive a send whose history TX has 1 confirmation, with `min_confirmations` 2.
pub(super) async fn park_on_safe_height(
    donation: bool,
    out_of_band: bool,
) -> (Wallet, Online, Wallet, Online, String, ReceiveData, String) {
    let (mut a, a_on) = nia_wallet(3).await;
    let (mut r, r_on) = nia_wallet(2).await;
    let asset_id = issue(&a, vec![AMOUNT]);

    let rid1 = invoice(&mut r, &r_on, Assignment::Fungible(66), &[PROXY_URL]).await;
    let txid1 = send_to(&mut a, &a_on, &asset_id, &rid1, 66, PROXY_URL, false).await;
    refresh(&mut r, &r_on).await;
    refresh(&mut a, &a_on).await;
    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    refresh(&mut r, &r_on).await;
    refresh(&mut a, &a_on).await;
    assert_eq!(transfer_of(&r, &rid1).status, TransferStatus::Settled);
    assert_eq!(sent(&a, &txid1).status, TransferStatus::Settled);

    let endpoints = if out_of_band {
        vec![]
    } else {
        vec![transport_endpoint(PROXY_URL)]
    };
    let rcv2 = r
        .blind_receive(
            Some(r_on.clone()),
            None,
            Assignment::Any,
            ReceiveAmountPolicy::Whatever,
            default_rcv_expiration(),
            endpoints.clone(),
            2,
            None,
            None,
        )
        .await
        .unwrap();
    register_receive(&rcv2, Encryption::Required);
    let recipient2 = Recipient {
        transport_endpoints: endpoints,
        ..recipient(&rcv2.recipient_id, 33, None, PROXY_URL)
    };
    let map = HashMap::from([(asset_id.clone(), vec![recipient2])]);
    let psbt = begin_map(&mut a, &a_on, map, donation).await.unwrap();
    let signed = a.sign_psbt(psbt, None).unwrap();
    let txid2 = a.send_end(a_on.clone(), signed).await.unwrap().txid;
    let res = if out_of_band {
        let bytes = a.get_send_consignment(&asset_id, &txid2).unwrap();
        r.provide_out_of_band_consignment(r_on.clone(), &bytes, vec![])
            .await
    } else {
        r.refresh(r_on.clone(), None, vec![], false).await
    }
    .unwrap();
    assert_eq!(
        res[&rcv2.batch_transfer_idx].updated_status,
        Some(TransferStatus::WaitingSafeHeight)
    );
    assert_eq!(
        transfer_of(&r, &rcv2.recipient_id).status,
        TransferStatus::WaitingSafeHeight
    );
    (a, a_on, r, r_on, asset_id, rcv2, txid2)
}

// a receive with unsafe history waits for the safe height before the ACK
#[wasm_bindgen_test]
async fn unsafe_history_waits_for_safe_height() {
    let _reset = ResetMocks;
    let (mut a, a_on, mut r, r_on, asset_id, rcv2, txid2) = park_on_safe_height(false, false).await;
    refresh(&mut a, &a_on).await;
    assert_eq!(sent(&a, &txid2).status, TransferStatus::WaitingCounterparty);

    let res = r
        .refresh(r_on.clone(), None, vec![WAITING_SAFE_HEIGHT], false)
        .await
        .unwrap();
    assert!(
        res.values()
            .all(|t| t.updated_status.is_none() && t.failure.is_none())
    );
    assert_eq!(
        transfer_of(&r, &rcv2.recipient_id).status,
        TransferStatus::WaitingSafeHeight
    );

    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    let res = r
        .refresh(r_on.clone(), None, vec![WAITING_SAFE_HEIGHT], false)
        .await
        .unwrap();
    let refreshed = &res[&rcv2.batch_transfer_idx];
    assert!(matches!(
        refreshed.updated_status,
        Some(TransferStatus::WaitingBroadcast | TransferStatus::WaitingConfirmations)
    ));
    assert!(refreshed.failure.is_none());

    settle_both(&mut a, &a_on, &mut r, &r_on).await;
    assert_eq!(
        transfer_of(&r, &rcv2.recipient_id).status,
        TransferStatus::Settled
    );
    assert_eq!(sent(&a, &txid2).status, TransferStatus::Settled);
    assert_eq!(balance(&r, &asset_id).settled, 99);
}

// a donation that waits for the safe height is broadcast when the sender proxy has no operation
#[wasm_bindgen_test]
async fn unsafe_history_donation_resumes() {
    let _reset = ResetMocks;
    let (mut a, a_on, mut r, r_on, asset_id, rcv2, _) = park_on_safe_height(true, false).await;
    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    rpc_hook(
        PROXY_URL,
        "ack.post",
        "res.error = { code: -104, message: 'not found' }; delete res.result; return res;",
    );
    let res = r
        .refresh(r_on.clone(), None, vec![WAITING_SAFE_HEIGHT], false)
        .await;
    clear_rpc_hooks();
    let refreshed = &res.unwrap()[&rcv2.batch_transfer_idx];
    assert_eq!(
        refreshed.updated_status,
        Some(TransferStatus::WaitingConfirmations)
    );
    assert!(refreshed.failure.is_none());

    settle_both(&mut a, &a_on, &mut r, &r_on).await;
    assert_eq!(
        transfer_of(&r, &rcv2.recipient_id).status,
        TransferStatus::Settled
    );
    assert_eq!(balance(&r, &asset_id).settled, 99);
}

// an out-of-band receive with unsafe history waits after a reload, then resumes and settles
#[wasm_bindgen_test]
async fn out_of_band_unsafe_history_resumes() {
    let _reset = ResetMocks;
    let (mut a, a_on, r, _, asset_id, rcv2, txid2) = park_on_safe_height(false, true).await;
    let dir = &rcv2.recipient_id;
    let (mut r, r_on) = reopened_checked(r).await;
    assert!(!r.received_unsafe_txids[dir].is_empty());
    assert!(!r.received_consignment_meta.contains_key(dir));

    // the history is not safe yet
    spy_rpc();
    clear_rpc_hooks();
    let res = r
        .refresh(r_on.clone(), None, vec![WAITING_SAFE_HEIGHT], false)
        .await
        .unwrap();
    assert!(
        res.values()
            .all(|t| t.updated_status.is_none() && t.failure.is_none())
    );
    assert_eq!(
        transfer_of(&r, &rcv2.recipient_id).status,
        TransferStatus::WaitingSafeHeight
    );

    // the history is safe
    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    let res = r
        .refresh(r_on.clone(), None, vec![WAITING_SAFE_HEIGHT], false)
        .await
        .unwrap();
    let refreshed = &res[&rcv2.batch_transfer_idx];
    assert_eq!(
        refreshed.updated_status,
        Some(TransferStatus::WaitingBroadcast)
    );
    assert!(refreshed.failure.is_none());

    let acked = a
        .provide_out_of_band_ack(a_on.clone(), rcv2.recipient_id.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(acked.txid, txid2);
    assert_eq!(
        sent(&a, &txid2).status,
        TransferStatus::WaitingConfirmations
    );

    // the receiver sees the broadcast
    wait_unconfirmed(&txid2).await;
    let res = r.refresh(r_on.clone(), None, vec![], false).await.unwrap();
    assert_eq!(
        res[&rcv2.batch_transfer_idx].updated_status,
        Some(TransferStatus::WaitingConfirmations)
    );

    // one confirmation settles the sender, the receive needs two
    mine_until_confirmed(&txid2).await;
    refresh(&mut a, &a_on).await;
    assert_eq!(sent(&a, &txid2).status, TransferStatus::Settled);
    let res = r.refresh(r_on.clone(), None, vec![], false).await.unwrap();
    let refreshed = &res[&rcv2.batch_transfer_idx];
    assert_eq!(refreshed.updated_status, None);
    assert!(refreshed.failure.is_none());
    assert_eq!(
        transfer_of(&r, &rcv2.recipient_id).status,
        TransferStatus::WaitingConfirmations
    );

    mine_blocks(1).await;
    let res = r.refresh(r_on.clone(), None, vec![], false).await.unwrap();
    assert_eq!(
        res[&rcv2.batch_transfer_idx].updated_status,
        Some(TransferStatus::Settled)
    );
    assert_eq!(balance(&r, &asset_id).settled, 99);
    assert!(!r.received_unsafe_txids.contains_key(dir));
    assert_eq!(rpc_total(), 0);
}

// an out-of-band donation with unsafe history is broadcast by the receiver when the history is safe
#[wasm_bindgen_test]
async fn out_of_band_unsafe_history_donation_resumes() {
    let _reset = ResetMocks;
    let (_, _, r, _, _, rcv2, txid2) = park_on_safe_height(true, true).await;
    let (mut r, r_on) = reopened_checked(r).await;
    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    spy_rpc();
    clear_rpc_hooks();
    BROADCAST_TXIDS.with_borrow_mut(Vec::clear);
    let res = r
        .refresh(r_on.clone(), None, vec![WAITING_SAFE_HEIGHT], false)
        .await
        .unwrap();
    assert_eq!(BROADCAST_TXIDS.with_borrow(Clone::clone), vec![txid2]);
    assert_eq!(rpc_total(), 0);
    let refreshed = &res[&rcv2.batch_transfer_idx];
    assert_eq!(
        refreshed.updated_status,
        Some(TransferStatus::WaitingConfirmations)
    );
    assert!(refreshed.failure.is_none());
}

/// Inspect a fascia with the wallet and without it, given the schema of the asset, and return the
/// transition types. Both inspections check the asset against its schema and report the same ones.
pub(super) fn inspect_schema_rules(
    wallet: &Wallet,
    psbt: &str,
    fascia: &[u8],
    entropy: u64,
    asset_id: &str,
    asset_schema: AssetSchema,
) -> Vec<TypeOfTransition> {
    let wallet_inspection = wallet
        .inspect_fascia(psbt.to_string(), fascia, Some(entropy), u64::MAX, u32::MAX)
        .unwrap();
    let schemas = HashMap::from([(asset_id.to_string(), asset_schema)]);
    let inspection = inspect_fascia(
        psbt.to_string(),
        fascia,
        Some(entropy),
        u64::MAX,
        u32::MAX,
        BitcoinNetwork::Regtest,
        Some(schemas),
    )
    .unwrap();
    let transitions = |inspection: crate::no_wallet::RgbInspection| {
        assert_eq!(inspection.operations.len(), 1);
        let operation = inspection.operations.into_iter().next().unwrap();
        assert_eq!(operation.asset_id, asset_id);
        assert_eq!(operation.checked_schema, Some(asset_schema));
        let mut transitions = operation.transitions;
        transitions.sort_by_key(|t| (t.r#type as u8, t.opid.clone()));
        transitions
    };
    let transitions_wallet = transitions(wallet_inspection);
    let transitions_no_wallet = transitions(inspection);
    let summary = |transitions: &[RgbTransitionInfo]| -> Vec<_> {
        transitions
            .iter()
            .map(|t| {
                let assignments: Vec<_> = t.outputs.iter().map(|o| o.assignment.clone()).collect();
                (t.r#type, t.opid.clone(), assignments)
            })
            .collect()
    };
    assert_eq!(
        summary(&transitions_wallet),
        summary(&transitions_no_wallet)
    );
    transitions_wallet.iter().map(|t| t.r#type).collect()
}

#[wasm_bindgen_test]
async fn inspect_fascia_with_and_without_wallet() {
    let (mut a, a_online) = nia_wallet(3).await;
    let (mut b, b_online) = nia_wallet(2).await;
    let asset_id = issue(&a, vec![1000]);
    let issued: Vec<_> = a
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .into_iter()
        .filter(|u| {
            u.rgb_allocations
                .iter()
                .any(|al| al.asset_id.as_deref() == Some(asset_id.as_str()))
        })
        .collect();
    assert_eq!(issued.len(), 1);
    let issued_outpoint = OutPoint::from(issued[0].utxo.outpoint.clone());

    let blind = blind_rcv(
        &mut b,
        &b_online,
        None,
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap();
    let witness = witness_rcv(
        &mut b,
        &b_online,
        None,
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap();
    let recipients = vec![
        recipient(&blind.recipient_id, 66, None, PROXY_URL),
        recipient(&witness.recipient_id, 77, Some(1000), PROXY_URL),
    ];
    let begin = a
        .send_begin(
            a_online.clone(),
            HashMap::from([(asset_id.clone(), recipients)]),
            false,
            1,
            1,
            default_send_expiration(),
            Some(transport_endpoint(PROXY_URL)),
            None,
            false,
        )
        .await
        .unwrap();
    let fascia = &begin.details.fascia;
    let entropy = begin.details.entropy;

    let wallet_inspection = a
        .inspect_fascia(
            begin.psbt.clone(),
            fascia,
            Some(entropy),
            u64::MAX,
            u32::MAX,
        )
        .unwrap();
    let inspection = inspect_fascia(
        begin.psbt.clone(),
        fascia,
        Some(entropy),
        u64::MAX,
        u32::MAX,
        BitcoinNetwork::Regtest,
        None,
    )
    .unwrap();
    assert_eq!(inspection.txid, wallet_inspection.txid);
    assert_eq!(inspection.close_method, wallet_inspection.close_method);
    assert_eq!(inspection.commitment_hex, wallet_inspection.commitment_hex);
    assert_eq!(inspection.operations.len(), 1);
    let operation = &inspection.operations[0];
    let wallet_operation = &wallet_inspection.operations[0];
    assert_eq!(operation.asset_id, asset_id);
    let types = inspect_schema_rules(
        &a,
        &begin.psbt,
        fascia,
        entropy,
        &asset_id,
        AssetSchema::Nia,
    );
    assert_eq!(types, vec![TypeOfTransition::Transfer]);
    assert_eq!(
        operation.committed_transition_count,
        wallet_operation.committed_transition_count
    );
    assert_eq!(
        operation.committed_input_count,
        wallet_operation.committed_input_count
    );
    assert_eq!(operation.transitions.len(), 1);
    let transition = &operation.transitions[0];
    let wallet_transition = &wallet_operation.transitions[0];
    assert_eq!(transition.r#type, TypeOfTransition::Transfer);
    assert_eq!(transition.opid, wallet_transition.opid);
    assert_eq!(transition.globals, wallet_transition.globals);
    assert_eq!(transition.metadata, wallet_transition.metadata);

    // without a wallet, the inputs report only their opout
    let opouts: Vec<_> = transition.inputs.iter().map(|i| &i.opout).collect();
    let wallet_opouts: Vec<_> = wallet_transition.inputs.iter().map(|i| &i.opout).collect();
    assert_eq!(opouts, wallet_opouts);
    assert!(
        transition
            .inputs
            .iter()
            .all(|i| i.vin.is_none() && i.assignment.is_none())
    );
    let psbt = Psbt::from_str(&begin.psbt).unwrap();
    let vin = psbt
        .unsigned_tx
        .input
        .iter()
        .position(|i| i.previous_output == issued_outpoint)
        .unwrap() as u32;
    assert_eq!(wallet_transition.inputs.len(), 1);
    assert_eq!(wallet_transition.inputs[0].vin, Some(vin));
    assert_eq!(
        wallet_transition.inputs[0].assignment,
        Some(Assignment::Fungible(1000))
    );

    // without a wallet, the outputs do not report ownership
    let outputs = |transition: &RgbTransitionInfo| -> Vec<_> {
        transition
            .outputs
            .iter()
            .map(|o| {
                (
                    o.txid.clone(),
                    o.vout,
                    o.blinding,
                    o.assignment.clone(),
                    o.is_concealed,
                    o.recipient_id.clone(),
                    o.is_terminal,
                )
            })
            .collect()
    };
    assert_eq!(transition.outputs.len(), 3);
    assert!(transition.outputs.iter().all(|o| o.is_ours.is_none()));
    assert_eq!(outputs(transition), outputs(wallet_transition));
    let mut ours: Vec<_> = wallet_transition
        .outputs
        .iter()
        .map(|o| (o.assignment.clone(), o.is_concealed, o.is_ours))
        .collect();
    ours.sort();
    assert_eq!(
        ours,
        vec![
            (Assignment::Fungible(66), true, Some(false)),
            (Assignment::Fungible(77), false, Some(false)),
            (Assignment::Fungible(857), false, Some(true)),
        ]
    );

    // the blinded receive reports its recipient ID
    let concealed: Vec<_> = transition
        .outputs
        .iter()
        .filter(|o| o.is_concealed)
        .collect();
    assert_eq!(concealed.len(), 1);
    assert_eq!(
        concealed[0].recipient_id.as_deref(),
        Some(blind.recipient_id.as_str())
    );
    assert_eq!(concealed[0].assignment, Assignment::Fungible(66));

    let assert_error = |result: Result<_, Error>, text: &str| {
        assert!(
            matches!(&result, Err(Error::RgbInspection { details }) if details.contains(text)),
            "{result:?}"
        );
    };

    // a fascia longer than the max size is refused
    let size = fascia.len() as u64;
    let result = a.inspect_fascia(
        begin.psbt.clone(),
        fascia,
        Some(entropy),
        size - 1,
        u32::MAX,
    );
    assert!(
        matches!(result, Err(Error::FileTooLarge { max_size }) if max_size == size - 1),
        "{result:?}"
    );
    a.inspect_fascia(begin.psbt.clone(), fascia, Some(entropy), size, u32::MAX)
        .unwrap();

    // a fascia with more bundles than the max is refused
    let bundles = wallet_inspection.operations.len() as u32;
    let result = a.inspect_fascia(
        begin.psbt.clone(),
        fascia,
        Some(entropy),
        u64::MAX,
        bundles - 1,
    );
    let text = format!(
        "fascia bundle count {bundles} exceeds the maximum of {}",
        bundles - 1
    );
    assert!(
        matches!(&result, Err(Error::RgbInspection { details }) if *details == text),
        "{result:?}"
    );
    a.inspect_fascia(begin.psbt.clone(), fascia, Some(entropy), u64::MAX, bundles)
        .unwrap();

    // a given entropy must be the one the fascia carries
    let text = format!("built with entropy {entropy}, not the given");
    let wrong = Some(entropy.wrapping_add(1));
    assert_error(
        a.inspect_fascia(begin.psbt.clone(), fascia, wrong, u64::MAX, u32::MAX),
        &text,
    );

    // the PSBT must be the one of the fascia witness
    let mut other_psbt = psbt.clone();
    let lock_time = other_psbt.unsigned_tx.lock_time.to_consensus_u32();
    other_psbt.unsigned_tx.lock_time = LockTime::from_consensus(lock_time.wrapping_add(1));
    let other_psbt = other_psbt.to_string();
    let text = "does not match PSBT TXID";
    assert_error(
        a.inspect_fascia(other_psbt, fascia, Some(entropy), u64::MAX, u32::MAX),
        text,
    );

    // a transition not committed by its bundle
    let tampered = fascia_with_bumped_nonce(fascia);
    assert_error(
        a.inspect_fascia(
            begin.psbt.clone(),
            &tampered,
            Some(entropy),
            u64::MAX,
            u32::MAX,
        ),
        "is not committed",
    );

    // a transfer assigning more than it spends: the scripts of the schema refuse it
    let (psbt, fascia) = unbalanced_transfer(&begin.psbt, fascia);
    assert_error(
        a.inspect_fascia(psbt, &fascia, Some(entropy), u64::MAX, u32::MAX),
        "doesn't follow the NonInflatableAsset schema",
    );
}

/// Inspection without a wallet accepts a fascia that omits a contract of a spent output. The
/// wallet knows that contract and refuses the fascia.
#[wasm_bindgen_test]
async fn fail_omitted_contract() {
    let (mut a, a_online) =
        funded_wallet(wallet_data(vec![AssetSchema::Nia, AssetSchema::Cfa]), 1).await;
    let (mut b, b_online) = nia_wallet(1).await;
    let nia_id = issue(&a, vec![1000]);
    let cfa_id = a
        .issue_asset_cfa(s("Cfa"), None, 0, vec![1000], None)
        .unwrap()
        .asset_id;
    let has = |al: &[RgbAllocation], id: &str| al.iter().any(|x| x.asset_id.as_deref() == Some(id));
    let (cfa_outpoint, _) = allocations(&mut a)
        .await
        .into_iter()
        .find(|(_, al)| has(al, &nia_id) && has(al, &cfa_id))
        .unwrap();
    let cfa_outpoint = OutPoint::from(cfa_outpoint);
    let rid = invoice(&mut b, &b_online, Assignment::Any, &[PROXY_URL]).await;
    let begin = a
        .send_begin(
            a_online.clone(),
            HashMap::from([(nia_id.clone(), vec![recipient(&rid, 66, None, PROXY_URL)])]),
            false,
            1,
            1,
            default_send_expiration(),
            Some(transport_endpoint(PROXY_URL)),
            None,
            false,
        )
        .await
        .unwrap();
    let entropy = begin.details.entropy;
    a.inspect_fascia(
        begin.psbt.clone(),
        &begin.details.fascia,
        Some(entropy),
        u64::MAX,
        u32::MAX,
    )
    .unwrap();
    let fascia = parse_fascia(&begin.details.fascia, u64::MAX).unwrap();
    assert_eq!(fascia.bundles().len(), 2);
    let nia_cid = ContractId::from_str(&nia_id).unwrap();
    let nia_bundle = fascia.bundles().get(&nia_cid).unwrap().clone();

    let (psbt, omitting) = commit_to_bundles(
        &begin.psbt,
        &fascia,
        entropy,
        BTreeMap::from([(nia_cid, nia_bundle)]),
    );

    let inspection = inspect_fascia(
        psbt.clone(),
        &omitting,
        Some(entropy),
        u64::MAX,
        u32::MAX,
        BitcoinNetwork::Regtest,
        None,
    )
    .unwrap();
    assert_eq!(inspection.operations.len(), 1);
    assert_eq!(inspection.operations[0].asset_id, nia_id);

    let expected = format!(
        "stock contains allocations of 1 contract(s) the fascia has no bundle for, \
         which would be lost: {cfa_id} on {{\"{cfa_outpoint}\"}}"
    );
    let result = a.inspect_fascia(psbt, &omitting, Some(entropy), u64::MAX, u32::MAX);
    assert!(
        matches!(&result, Err(Error::RgbInspection { details }) if details == &expected),
        "{result:?}"
    );
}

fn seal_on(outpoint: &Outpoint) -> GraphSeal {
    GraphSeal::new_random(RgbTxid::from_str(&outpoint.txid).unwrap(), outpoint.vout)
}

/// Save the seal as a blind receive does.
fn store_secret_seal(wallet: &Wallet, seal: GraphSeal) {
    let mut runtime = wallet.rgb_runtime().unwrap();
    runtime.store_secret_seal(seal).unwrap();
}

/// A started send and one outpoint of the sender in each state.
struct IsOursSend {
    begin: SendBeginResult,
    /// Not spent, and the send does not spend it
    unspent_outpoint: Outpoint,
    input_outpoint: Outpoint,
    /// Spent by an earlier send
    spent_outpoint: Outpoint,
}

/// Send part of a NIA asset twice. The first send settles and spends the issuance UTXO.
/// The second send only starts.
async fn is_ours_send() -> (Wallet, IsOursSend) {
    let (mut a, a_online) = nia_wallet(3).await;
    let (mut b, b_online) = nia_wallet(2).await;
    let asset_id = issue(&a, vec![AMOUNT]);
    let spent_outpoint = a
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .into_iter()
        .find(|u| {
            u.rgb_allocations
                .iter()
                .any(|al| al.asset_id.as_deref() == Some(asset_id.as_str()))
        })
        .unwrap()
        .utxo
        .outpoint;
    send_and_settle(&mut a, &a_online, &mut b, &b_online, &asset_id, 100).await;
    let unspents = a.list_unspents(None, false, true).await.unwrap();
    assert!(!unspents.iter().any(|u| u.utxo.outpoint == spent_outpoint));
    assert!(a.database.get_txo(&spent_outpoint).unwrap().unwrap().spent);

    let recipient_id = invoice(&mut b, &b_online, Assignment::Any, &[PROXY_URL]).await;
    let begin = a
        .send_begin(
            a_online.clone(),
            HashMap::from([(
                asset_id.clone(),
                vec![recipient(&recipient_id, 100, None, PROXY_URL)],
            )]),
            false,
            1,
            1,
            default_send_expiration(),
            Some(transport_endpoint(PROXY_URL)),
            None,
            false,
        )
        .await
        .unwrap();
    let psbt_inputs: Vec<Outpoint> = Psbt::from_str(&begin.psbt)
        .unwrap()
        .unsigned_tx
        .input
        .iter()
        .map(|i| Outpoint::from(i.previous_output))
        .collect();
    let unspent_outpoint = unspents
        .iter()
        .map(|u| &u.utxo)
        .find(|u| u.colorable && u.exists && !psbt_inputs.contains(&u.outpoint))
        .unwrap()
        .outpoint
        .clone();

    let send = IsOursSend {
        begin,
        unspent_outpoint,
        input_outpoint: psbt_inputs[0].clone(),
        spent_outpoint,
    };
    (a, send)
}

/// Move the change of the send to `seal`, inspect, and return `is_ours` of that output.
fn is_ours_with_change_seal(
    wallet: &Wallet,
    send: &IsOursSend,
    seal: BuilderSeal<GraphSeal>,
) -> Option<bool> {
    let fascia = parse_fascia(&send.begin.details.fascia, u64::MAX).unwrap();
    let bundle = fascia.bundles().values().next().unwrap().clone();
    assert_eq!(bundle.known_transitions.len(), 1);

    let mut transition = bundle.known_transitions[0].transition.clone();
    let Some(TypedAssigns::Fungible(assigns)) = transition.assignments.get(&OS_ASSET) else {
        panic!("a NIA transfer assigns fungible state");
    };
    let mut assigns: Vec<_> = assigns.iter().cloned().collect();
    let change = assigns
        .iter_mut()
        .find(|a| matches!(a.seal, BuilderSeal::Revealed(_)))
        .unwrap();
    let change_amount = change.state.as_u64();
    change.seal = seal;
    let assigns = TypedAssigns::Fungible(AssignVec::with(
        NonEmptyVec::try_from_iter(assigns).unwrap(),
    ));
    transition.assignments.insert(OS_ASSET, assigns).unwrap();

    // the PSBT must commit to the changed transition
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
    let (psbt, fascia) = recommitted(&send.begin.psbt, &send.begin.details.fascia, bundle);

    let inspection = wallet
        .inspect_fascia(
            psbt,
            &fascia,
            Some(send.begin.details.entropy),
            u64::MAX,
            u32::MAX,
        )
        .unwrap();
    let mut outputs = inspection.operations[0].transitions[0]
        .outputs
        .iter()
        .filter(|o| o.assignment == Assignment::Fungible(change_amount));
    let output = outputs.next().unwrap();
    assert!(outputs.next().is_none());
    output.is_ours
}

/// State allocated to a spent outpoint is lost, so that output is not the wallet's.
#[wasm_bindgen_test]
async fn is_ours_spent_outpoints() {
    let _reset = ResetMocks;
    let (a, send) = is_ours_send().await;
    let is_ours_on = |outpoint: &Outpoint| {
        is_ours_with_change_seal(&a, &send, BuilderSeal::Revealed(seal_on(outpoint)))
    };

    assert_eq!(is_ours_on(&send.unspent_outpoint), Some(true));

    assert_eq!(is_ours_on(&send.input_outpoint), Some(false));

    assert_eq!(is_ours_on(&send.spent_outpoint), Some(false));

    // a TXO that does not exist yet is still the wallet's
    let txo = a.database.get_txo(&send.unspent_outpoint).unwrap().unwrap();
    a.database
        .update_txo(DbTxoActMod {
            idx: ActiveValue::Set(txo.idx),
            exists: ActiveValue::Set(false),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(is_ours_on(&send.unspent_outpoint), Some(true));
}

/// As [`is_ours_spent_outpoints`]. A concealed seal is the wallet's only if the wallet saved it.
#[wasm_bindgen_test]
async fn is_ours_spent_outpoints_concealed() {
    let _reset = ResetMocks;
    let (a, send) = is_ours_send().await;
    let is_ours_on = |outpoint: &Outpoint, store: bool| {
        let seal = seal_on(outpoint);
        if store {
            store_secret_seal(&a, seal);
        }
        is_ours_with_change_seal(&a, &send, BuilderSeal::Concealed(seal.conceal()))
    };

    assert_eq!(is_ours_on(&send.unspent_outpoint, false), Some(false));

    assert_eq!(is_ours_on(&send.unspent_outpoint, true), Some(true));

    assert_eq!(is_ours_on(&send.input_outpoint, true), Some(false));

    assert_eq!(is_ours_on(&send.spent_outpoint, true), Some(false));
}

/// The outpoints that a PSBT spends.
fn psbt_inputs(psbt: &str) -> HashSet<OutPoint> {
    Psbt::from_str(psbt)
        .unwrap()
        .unsigned_tx
        .input
        .iter()
        .map(|i| i.previous_output)
        .collect()
}

// the sender spends the UTXO of its first allocation only, after two receives to different UTXOs
#[wasm_bindgen_test]
async fn spend_double_receive() {
    let (mut s, s_on) = nia_wallet(5).await;
    let (mut t, t_on) = nia_wallet(5).await;
    let (mut r, r_on) = noutxo_wallet(wallet_data(vec![AssetSchema::Nia])).await;
    create_utxos(&mut r, &r_on, 5, Some(5000)).await;
    let asset_id = issue(&s, vec![AMOUNT]);

    // a blind donation of 100, then a witness donation of 200, which cannot share the UTXO
    let rid = invoice(&mut r, &r_on, Assignment::Fungible(100), &[PROXY_URL]).await;
    send_to(&mut s, &s_on, &asset_id, &rid, 100, PROXY_URL, true).await;
    let statuses = settle_both(&mut s, &s_on, &mut r, &r_on).await;
    assert_eq!(statuses.last(), Some(&TransferStatus::Settled));
    let data = witness_rcv(
        &mut r,
        &r_on,
        None,
        Assignment::Fungible(200),
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap();
    let map = HashMap::from([(asset_id.clone(), vec![recipient_for(&data, 200, 1000)])]);
    let psbt = begin_map(&mut s, &s_on, map, true).await.unwrap();
    let signed = s.sign_psbt(psbt, None).unwrap();
    end(&mut s, &s_on, signed).await;
    let statuses = settle_both(&mut s, &s_on, &mut r, &r_on).await;
    assert_eq!(statuses.last(), Some(&TransferStatus::Settled));
    let held: Vec<(Outpoint, u64)> = r
        .list_unspents(None, true, true)
        .await
        .unwrap()
        .into_iter()
        .flat_map(|u| {
            u.rgb_allocations
                .into_iter()
                .filter(|a| a.asset_id.as_deref() == Some(asset_id.as_str()))
                .map(move |a| (u.utxo.outpoint.clone(), a.assignment.main_amount()))
        })
        .collect();
    assert_eq!(held.len(), 2);
    assert_ne!(held[0].0, held[1].0);
    let first = held.iter().find(|(_, amount)| *amount == 100).unwrap();
    assert!(held.iter().any(|(_, amount)| *amount == 200));

    // r sends 100: the only input that holds RGB is the UTXO of the first allocation
    let data = witness_rcv(
        &mut t,
        &t_on,
        None,
        Assignment::Fungible(100),
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap();
    let map = HashMap::from([(asset_id.clone(), vec![recipient_for(&data, 100, 1000)])]);
    let psbt = begin_map(&mut r, &r_on, map, false).await.unwrap();
    assert_eq!(
        psbt_inputs(&psbt),
        HashSet::from([OutPoint::from(first.0.clone())])
    );
    let signed = r.sign_psbt(psbt, None).unwrap();
    end(&mut r, &r_on, signed).await;
    let statuses = settle_both(&mut r, &r_on, &mut t, &t_on).await;
    assert_eq!(statuses.last(), Some(&TransferStatus::Settled));
    for (wallet, amount) in [(&s, 700), (&r, 200), (&t, 100)] {
        let expected = Balance {
            settled: amount,
            future: amount,
            spendable: amount,
        };
        assert_eq!(balance(wallet, &asset_id), expected);
    }
}

// two pending sends of different assets spend disjoint inputs
// the first send releases its inputs when it fails
// the second send keeps its inputs reserved after send_end and releases them when refresh broadcasts its TX
#[wasm_bindgen_test]
async fn pending_sends_no_shared_inputs() {
    let (mut s, s_on) = noutxo_wallet(wallet_data(vec![AssetSchema::Nia])).await;
    let (mut r, r_on) = noutxo_wallet(wallet_data(vec![AssetSchema::Nia])).await;
    create_utxos(&mut s, &s_on, 2, Some(330)).await;
    let assets = [issue(&s, vec![AMOUNT]), issue(&s, vec![AMOUNT + 1])];
    let asset_outpoints: HashSet<OutPoint> = s
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .into_iter()
        .filter(|u| !u.rgb_allocations.is_empty())
        .map(|u| OutPoint::from(u.utxo.outpoint))
        .collect();
    assert_eq!(asset_outpoints.len(), 2);
    create_utxos(&mut s, &s_on, 2, Some(5000)).await;

    let mut sends = vec![];
    for asset_id in &assets {
        let data = witness_rcv(
            &mut r,
            &r_on,
            None,
            Assignment::Any,
            default_rcv_expiration(),
            vec![transport_endpoint(PROXY_URL)],
        )
        .await
        .unwrap();
        let res = s
            .send_begin(
                s_on.clone(),
                HashMap::from([(asset_id.clone(), vec![recipient_for(&data, 1, 1000)])]),
                false,
                1,
                1,
                default_send_expiration(),
                Some(transport_endpoint(PROXY_URL)),
                None,
                false,
            )
            .await
            .unwrap();
        let inputs = psbt_inputs(&res.psbt);
        // each send needs a bitcoin input that holds no allocation
        assert!(inputs.iter().any(|o| !asset_outpoints.contains(o)));
        sends.push((res, inputs));
    }
    assert!(sends[0].1.is_disjoint(&sends[1].1));

    let reserved_for = |s: &Wallet, idx: i32| -> HashSet<OutPoint> {
        s.database
            .iter_reserved_txos()
            .unwrap()
            .into_iter()
            .filter(|r| r.reserved_for_colored == Some(idx))
            .map(|r| OutPoint::new(Txid::from_str(&r.txid).unwrap(), r.vout))
            .collect()
    };
    let (idx_1, idx_2) = (
        sends[0].0.batch_transfer_idx.unwrap(),
        sends[1].0.batch_transfer_idx.unwrap(),
    );
    assert_eq!(reserved_for(&s, idx_1), sends[0].1);
    assert_eq!(reserved_for(&s, idx_2), sends[1].1);
    let result = blind_rcv(
        &mut s,
        &s_on,
        None,
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await;
    assert!(matches!(result, Err(Error::InsufficientAllocationSlots)));

    // failing the first send releases its inputs only
    assert!(
        s.fail_transfers(s_on.clone(), Some(idx_1), false, false)
            .await
            .unwrap()
    );
    assert!(reserved_for(&s, idx_1).is_empty());
    assert_eq!(reserved_for(&s, idx_2), sends[1].1);

    // ending the second send keeps its inputs reserved until the refresh
    let signed = s.sign_psbt(sends[1].0.psbt.clone(), None).unwrap();
    end(&mut s, &s_on, signed).await;
    assert_eq!(reserved_for(&s, idx_2), sends[1].1);
    refresh(&mut r, &r_on).await;
    refresh(&mut s, &s_on).await;
    assert_eq!(
        transfer_at(&s, idx_2).status,
        TransferStatus::WaitingConfirmations
    );
    assert!(s.database.iter_reserved_txos().unwrap().is_empty());
}

// a UTXO with a pending blind receive is not a send input until the receive ends
#[wasm_bindgen_test]
async fn pending_incoming_transfer_fail() {
    let (mut s, s_on) = nia_wallet(5).await;
    let (mut r, r_on) = noutxo_wallet(wallet_data(vec![AssetSchema::Nia])).await;
    create_utxos(&mut r, &r_on, 1, None).await;
    let asset_id = issue(&s, vec![AMOUNT]);

    let rid = invoice(&mut r, &r_on, Assignment::Fungible(66), &[PROXY_URL]).await;
    send_to(&mut s, &s_on, &asset_id, &rid, 66, PROXY_URL, false).await;
    let statuses = settle_both(&mut s, &s_on, &mut r, &r_on).await;
    assert_eq!(statuses.last(), Some(&TransferStatus::Settled));

    // a new blind receive on the only UTXO makes its 66 unspendable
    invoice(&mut r, &r_on, Assignment::Any, &[PROXY_URL]).await;
    let colored: Vec<_> = r
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .into_iter()
        .filter(|u| !u.rgb_allocations.is_empty())
        .collect();
    assert_eq!(colored.len(), 1);
    assert_eq!(colored[0].pending_blinded, 1);
    let rid_back = invoice(&mut s, &s_on, Assignment::Fungible(33), &[PROXY_URL]).await;
    let refused = |result: Result<(), Error>| {
        assert!(matches!(
            result,
            Err(Error::InsufficientAssignments { asset_id: ref id, ref available })
                if id == &asset_id && *available == AssignmentsCollection::default()
        ));
    };
    refused(begin_result(&mut r, &r_on, &asset_id, &rid_back, 33).await);

    // a refresh changes nothing
    let refreshed = r.refresh(r_on.clone(), None, vec![], false).await.unwrap();
    assert!(refreshed.values().all(|t| t.updated_status.is_none()));
    let refreshed = s
        .refresh(s_on.clone(), Some(asset_id.clone()), vec![], false)
        .await
        .unwrap();
    assert!(refreshed.values().all(|t| t.updated_status.is_none()));
    refused(begin_result(&mut r, &r_on, &asset_id, &rid_back, 33).await);
}

async fn colorable_unspents(wallet: &mut Wallet) -> Vec<Unspent> {
    wallet
        .list_unspents(None, false, true)
        .await
        .unwrap()
        .into_iter()
        .filter(|u| u.utxo.colorable)
        .collect()
}

// the UTXOs a witness send creates are not available before they exist, until new UTXOs are created
#[wasm_bindgen_test]
async fn no_inexistent_utxos() {
    let (mut s, s_on) = noutxo_wallet(wallet_data(vec![AssetSchema::Nia])).await;
    let (mut r, r_on) = noutxo_wallet(wallet_data(vec![AssetSchema::Nia])).await;
    create_utxos(&mut s, &s_on, 1, Some(UTXO_SIZE * 2)).await;
    let asset_id = issue(&s, vec![AMOUNT]);

    // the send creates a change UTXO that does not exist until its TX is broadcast
    let data = witness_rcv(
        &mut r,
        &r_on,
        None,
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap();
    let map = HashMap::from([(
        asset_id.clone(),
        vec![recipient_for(&data, 66, UTXO_SIZE as u64)],
    )]);
    let psbt = begin_map(&mut s, &s_on, map, false).await.unwrap();
    let signed = s.sign_psbt(psbt, None).unwrap();
    end(&mut s, &s_on, signed).await;
    let unspents = colorable_unspents(&mut s).await;
    assert_eq!(unspents.iter().filter(|u| !u.utxo.exists).count(), 1);
    assert_eq!(unspents.iter().filter(|u| u.utxo.exists).count(), 1);

    // the receive, the issuance and a new send find no slot
    let result = blind_rcv(
        &mut s,
        &s_on,
        None,
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await;
    assert!(matches!(result, Err(Error::InsufficientAllocationSlots)));
    let result = s.issue_asset_nia("TST".to_string(), "Test".to_string(), 0, vec![AMOUNT]);
    assert!(matches!(result, Err(Error::InsufficientAllocationSlots)));

    // creating UTXOs up to the allocations needed makes them available
    super::test_bfa::utils::create_utxos(&mut s, &s_on, 1).await;
    let unspents = colorable_unspents(&mut s).await;
    assert_eq!(unspents.iter().filter(|u| u.utxo.exists).count(), 2);
    let asset_2 = issue(&s, vec![AMOUNT * 2]);
    let data = witness_rcv(
        &mut r,
        &r_on,
        None,
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap();
    let map = HashMap::from([(asset_2, vec![recipient_for(&data, 66, UTXO_SIZE as u64)])]);
    let result = begin_map(&mut s, &s_on, map, false).await;
    assert!(matches!(result, Err(Error::InsufficientAllocationSlots)));
}

/// A send of `amount` to `rid` that asks `min_confirmations`. Return the TXID.
async fn send_min_conf(
    wallet: &mut Wallet,
    online: &Online,
    asset_id: &str,
    rid: &str,
    amount: u64,
    min_confirmations: u8,
) -> (String, i32) {
    let map = HashMap::from([(
        asset_id.to_string(),
        vec![recipient(rid, amount, None, PROXY_URL)],
    )]);
    let res = wallet
        .send_begin(
            online.clone(),
            map,
            false,
            1,
            min_confirmations,
            default_send_expiration(),
            Some(transport_endpoint(PROXY_URL)),
            None,
            false,
        )
        .await
        .unwrap();
    let signed = wallet.sign_psbt(res.psbt, None).unwrap();
    let res = wallet.send_end(online.clone(), signed).await.unwrap();
    (res.txid, res.batch_transfer_idx)
}

fn batch_min_confirmations(wallet: &Wallet, idx: i32) -> u8 {
    wallet
        .database
        .iter_batch_transfers()
        .unwrap()
        .into_iter()
        .find(|bt| bt.idx == idx)
        .unwrap()
        .min_confirmations
}

// a transfer settles after the confirmations its receiver asks for: two, and none
#[wasm_bindgen_test]
async fn min_confirmations() {
    let (mut s, s_on) = nia_wallet(5).await;
    let (mut r, r_on) = nia_wallet(5).await;
    let asset_id = issue(&s, vec![AMOUNT]);
    for (min_conf, amount) in [(2u8, 66u64), (0, 77)] {
        let rcv = r
            .blind_receive(
                Some(r_on.clone()),
                None,
                Assignment::Any,
                ReceiveAmountPolicy::Whatever,
                default_rcv_expiration(),
                vec![transport_endpoint(PROXY_URL)],
                min_conf,
                None,
                None,
            )
            .await
            .unwrap();
        register_receive(&rcv, Encryption::Required);
        let rid = rcv.recipient_id.clone();
        let (txid, idx) = send_min_conf(&mut s, &s_on, &asset_id, &rid, amount, min_conf).await;
        assert_eq!(
            batch_min_confirmations(&r, rcv.batch_transfer_idx),
            min_conf
        );
        assert_eq!(batch_min_confirmations(&s, idx), min_conf);
        assert_eq!(
            transfer_of(&r, &rid).status,
            TransferStatus::WaitingCounterparty
        );
        assert_eq!(sent(&s, &txid).status, TransferStatus::WaitingCounterparty);

        refresh(&mut r, &r_on).await;
        refresh(&mut s, &s_on).await;
        assert_eq!(
            transfer_of(&r, &rid).status,
            TransferStatus::WaitingConfirmations
        );
        assert_eq!(sent(&s, &txid).status, TransferStatus::WaitingConfirmations);

        if min_conf == 2 {
            // one block is not enough
            mine_until_confirmed(&txid).await;
            for (w, o) in [(&mut r, &r_on), (&mut s, &s_on)] {
                let res = w.refresh(o.clone(), None, vec![], false).await.unwrap();
                assert!(res.values().all(|t| t.updated_status.is_none()));
            }
            assert_eq!(
                transfer_of(&r, &rid).status,
                TransferStatus::WaitingConfirmations
            );
            assert_eq!(sent(&s, &txid).status, TransferStatus::WaitingConfirmations);
            mine_blocks(1).await;
            wait_for_esplora_sync().await;
        } else {
            // esplora lists the TX in its mempool, and nothing mines it
            let mut in_mempool = false;
            for _ in 0..60 {
                let txids: Vec<String> = reqwest::Client::new()
                    .get(format!("{ESPLORA_URL}/mempool/txids"))
                    .fetch_cache_no_store()
                    .send()
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                in_mempool = txids.contains(&txid);
                if in_mempool {
                    break;
                }
                sleep_ms(500).await;
            }
            assert!(in_mempool);
            assert_eq!(tx_confirmed(&txid).await, Some(false));
        }
        refresh(&mut r, &r_on).await;
        refresh(&mut s, &s_on).await;
        assert_eq!(transfer_of(&r, &rid).status, TransferStatus::Settled);
        assert_eq!(sent(&s, &txid).status, TransferStatus::Settled);
    }

    // the receiver spends what it received with no confirmations at once
    let rid = invoice(&mut s, &s_on, Assignment::Fungible(143), &[PROXY_URL]).await;
    let txid = send_to(&mut r, &r_on, &asset_id, &rid, 143, PROXY_URL, false).await;
    mine_blocks(1).await;
    wait_for_esplora_sync().await;
    settle_both(&mut r, &r_on, &mut s, &s_on).await;
    assert_eq!(transfer_of(&s, &rid).status, TransferStatus::Settled);
    assert_eq!(sent(&r, &txid).status, TransferStatus::Settled);
}

/// Send 10 of `asset_id` to `count` out-of-band blind receives of `r`. Return their recipient IDs
/// and the send result.
pub(super) async fn send_out_of_band(
    a: &mut Wallet,
    a_on: &Online,
    r: &mut Wallet,
    r_on: &Online,
    asset_id: &str,
    count: usize,
) -> (Vec<String>, OperationResult) {
    let mut rids = vec![];
    for _ in 0..count {
        let exp = default_rcv_expiration();
        let data = blind_rcv(r, r_on, None, Assignment::Fungible(10), exp, vec![]);
        rids.push(data.await.unwrap().recipient_id);
    }
    let recipients = rids
        .iter()
        .map(|rid| Recipient {
            transport_endpoints: vec![],
            ..recipient(rid, 10, None, PROXY_URL)
        })
        .collect();
    let map = HashMap::from([(asset_id.to_string(), recipients)]);
    let exp = default_send_expiration();
    let begin = a.send_begin(a_on.clone(), map, false, 1, 1, exp, None, None, false);
    let psbt = begin.await.unwrap().psbt;
    let signed = a.sign_psbt(psbt, None).unwrap();
    (rids, a.send_end(a_on.clone(), signed).await.unwrap())
}

fn ack_flags(wallet: &Wallet, rids: &[String]) -> Vec<Option<bool>> {
    let transfers = wallet.database.iter_transfers().unwrap();
    rids.iter()
        .map(|rid| {
            let t = transfers
                .iter()
                .find(|t| t.recipient_id.as_ref() == Some(rid));
            t.unwrap().ack
        })
        .collect()
}

// The final out-of-band ACK broadcasts once, and a signal fired during the broadcast undoes nothing.
#[wasm_bindgen_test]
async fn out_of_band_ack_broadcasts_once() {
    let _reset = ResetMocks;
    let (mut a, a_on) = nia_wallet(3).await;
    let (mut r, r_on) = nia_wallet(3).await;
    let asset_id = issue(&a, vec![AMOUNT]);
    let (rids, sent_res) = send_out_of_band(&mut a, &a_on, &mut r, &r_on, &asset_id, 2).await;

    // an out-of-band recipient has no key and no invoice expiration
    for t in a.database.iter_transfers().unwrap() {
        if !t.incoming && t.recipient_id.as_ref().is_some_and(|id| rids.contains(id)) {
            assert_eq!(t.recipient_pubkey, None);
            assert_eq!(t.invoice_expiration, None);
        }
    }

    // a failed save restores the ACK flag
    let rid = rids[0].clone();
    let on = a_on.clone();
    assert_no_partial_change(&mut a, "provide_out_of_band_ack", 0, async |w| {
        w.provide_out_of_band_ack(on, rid).await
    })
    .await;
    assert_eq!(ack_flags(&a, &rids), vec![None, None]);
    let ack = a.provide_out_of_band_ack(a_on.clone(), rids[0].clone());
    assert!(ack.await.unwrap().is_none());
    assert_eq!(
        sent(&a, &sent_res.txid).status,
        TransferStatus::WaitingCounterparty
    );

    let controller = Rc::new(AbortController::new());
    ABORT_AT.with_borrow_mut(|at| *at = Some(("broadcast", controller.clone())));
    let res = a
        .with_abort(Some(controller.signal()), async |w| {
            w.provide_out_of_band_ack(a_on.clone(), rids[1].clone())
                .await
        })
        .await;
    ABORT_AT.with_borrow_mut(|at| *at = None);
    assert!(controller.signal().aborted());
    let res = res.unwrap().unwrap();
    assert_eq!(res.txid, sent_res.txid);
    assert_eq!(res.batch_transfer_idx, sent_res.batch_transfer_idx);
    assert_eq!(res.entropy, sent_res.entropy);
    assert_eq!(a.broadcast_txs.len(), 1);
    let status = TransferStatus::WaitingConfirmations;
    assert_eq!(sent(&a, &sent_res.txid).status, status);
    let copy = Wallet::new(a.get_wallet_data(), a.get_keys())
        .await
        .unwrap();
    assert_eq!(sent(&copy, &sent_res.txid).status, status);
}

// On an expired batch a first out-of-band ACK is kept and the final one is refused.
#[wasm_bindgen_test]
async fn out_of_band_ack_on_expired_batch() {
    let _reset = ResetMocks;
    let (mut a, a_on) = nia_wallet(3).await;
    let (mut r, r_on) = nia_wallet(3).await;
    let asset_id = issue(&a, vec![AMOUNT]);
    let (rids, sent_res) = send_out_of_band(&mut a, &a_on, &mut r, &r_on, &asset_id, 2).await;
    let batch = a.database.iter_batch_transfers().unwrap();
    let batch = batch
        .into_iter()
        .find(|b| b.idx == sent_res.batch_transfer_idx);
    let mut expired: DbBatchTransferActMod = batch.unwrap().into();
    expired.expiration = ActiveValue::Set(Some(crate::utils::now().unix_timestamp() - 1));
    a.database.update_batch_transfer(&mut expired).unwrap();

    let ack = a.provide_out_of_band_ack(a_on.clone(), rids[0].clone());
    assert!(ack.await.unwrap().is_none());
    let res = a
        .provide_out_of_band_ack(a_on.clone(), rids[1].clone())
        .await;
    assert!(
        matches!(&res, Err(Error::CannotProvideOutOfBandAck { details })
            if details == "transfer could not be completed"),
        "{res:?}"
    );
    let status = TransferStatus::WaitingCounterparty;
    for wallet in [
        &a,
        &Wallet::new(a.get_wallet_data(), a.get_keys())
            .await
            .unwrap(),
    ] {
        assert_eq!(sent(wallet, &sent_res.txid).status, status);
        assert_eq!(ack_flags(wallet, &rids), vec![Some(true), None]);
    }
    assert!(a.broadcast_txs.is_empty());
}

/// Send 66 of `asset_id` to the out-of-band witness receive `rid`. Return the send result.
async fn send_out_of_band_witness(
    wallet: &mut Wallet,
    online: &Online,
    asset_id: &str,
    rid: &str,
) -> OperationResult {
    let r = Recipient {
        recipient_id: rid.to_string(),
        witness_data: Some(WitnessData {
            amount_sat: 1000,
            blinding: None,
        }),
        assignment: Assignment::Fungible(66),
        transport_endpoints: vec![],
        public_key: None,
        encryption: Encryption::Optional,
        expiration_timestamp: None,
    };
    let map = HashMap::from([(asset_id.to_string(), vec![r])]);
    let exp = default_send_expiration();
    wallet
        .send(online.clone(), map, false, 1, 1, exp, None)
        .await
        .unwrap()
}

fn assert_ack_err(res: Result<Option<OperationResult>, Error>, details: &str) {
    assert_eq!(
        res.map(|_| ()),
        Err(Error::CannotProvideOutOfBandAck {
            details: details.to_string()
        })
    );
}

// A send to self: the receive and the send share the recipient ID.
#[wasm_bindgen_test]
async fn out_of_band_ack_self_send() {
    let _reset = ResetMocks;
    let (mut a, a_on) = nia_wallet(5).await;
    let asset_id = issue(&a, vec![AMOUNT]);
    let exp = default_rcv_expiration();
    let rcv = witness_rcv(&mut a, &a_on, None, Assignment::Any, exp, vec![]);
    let rcv = rcv.await.unwrap();
    let res = a.provide_out_of_band_ack(a_on.clone(), s("unknown_recipient_id"));
    assert_ack_err(res.await, "no transfer found for the provided recipient ID");
    let res = a.provide_out_of_band_ack(a_on.clone(), rcv.recipient_id.clone());
    assert_ack_err(res.await, "only outgoing transfers can be ACKed");

    let sent = send_out_of_band_witness(&mut a, &a_on, &asset_id, &rcv.recipient_id).await;
    let bytes = a.get_send_consignment(&asset_id, &sent.txid).unwrap();
    let received = a.provide_out_of_band_consignment(a_on.clone(), &bytes, vec![]);
    let received = received.await.unwrap();
    assert_eq!(received.len(), 1);
    let receive_idx = *received.keys().next().unwrap();
    assert_eq!(receive_idx, rcv.batch_transfer_idx);
    assert_ne!(receive_idx, sent.batch_transfer_idx);
    assert_eq!(
        received[&receive_idx].updated_status,
        Some(TransferStatus::WaitingBroadcast)
    );

    let acked = a.provide_out_of_band_ack(a_on.clone(), rcv.recipient_id.clone());
    let acked = acked.await.unwrap().unwrap();
    assert_eq!(acked.batch_transfer_idx, sent.batch_transfer_idx);
    assert_eq!(acked.txid, sent.txid);
    assert_eq!(acked.entropy, sent.entropy);
    assert_eq!(
        transfer_at(&a, receive_idx).status,
        TransferStatus::WaitingBroadcast
    );
    assert_eq!(
        transfer_at(&a, sent.batch_transfer_idx).status,
        TransferStatus::WaitingConfirmations
    );
    // With no pending send left, the error is about the send.
    let res = a.provide_out_of_band_ack(a_on.clone(), rcv.recipient_id);
    assert_ack_err(res.await, "only WaitingCounterparty transfers can be ACKed");
}

#[wasm_bindgen_test]
async fn out_of_band_ack_reused_recipient() {
    let _reset = ResetMocks;
    let (mut a, a_on) = nia_wallet(10).await;
    let asset_id = issue(&a, vec![100, 100, 100, 100]);
    let (wd, keys) = wallet_data(vec![AssetSchema::Nia]);
    let mut r = Wallet::new(wd, keys).await.unwrap();
    let rid = r
        .witness_receive(
            None,
            None,
            Assignment::Any,
            ReceiveAmountPolicy::Whatever,
            default_rcv_expiration(),
            vec![],
            1,
            None,
            None,
            None,
        )
        .await
        .unwrap()
        .recipient_id;

    // A failed send does not hide a retry.
    let failed = send_out_of_band_witness(&mut a, &a_on, &asset_id, &rid).await;
    let res = a.fail_transfers(a_on.clone(), Some(failed.batch_transfer_idx), false, false);
    assert_eq!(res.await, Ok(true));
    let res = a.provide_out_of_band_ack(a_on.clone(), rid.clone());
    assert_ack_err(res.await, "only WaitingCounterparty transfers can be ACKed");
    let retry = send_out_of_band_witness(&mut a, &a_on, &asset_id, &rid).await;
    let acked = a.provide_out_of_band_ack(a_on.clone(), rid.clone());
    let acked = acked.await.unwrap().unwrap();
    assert_eq!(acked.batch_transfer_idx, retry.batch_transfer_idx);
    assert_eq!(acked.txid, retry.txid);
    assert_eq!(acked.entropy, retry.entropy);
    mine_until_confirmed(&retry.txid).await;
    let res = a.refresh(a_on.clone(), None, vec![], false).await.unwrap();
    assert_eq!(
        res[&retry.batch_transfer_idx].updated_status,
        Some(TransferStatus::Settled)
    );

    // A settled send does not hide a new one.
    let reused = send_out_of_band_witness(&mut a, &a_on, &asset_id, &rid).await;
    let acked = a.provide_out_of_band_ack(a_on.clone(), rid.clone());
    let acked = acked.await.unwrap().unwrap();
    assert_eq!(acked.batch_transfer_idx, reused.batch_transfer_idx);
    assert_eq!(acked.txid, reused.txid);

    // Two pending sends: the ACK cannot tell them apart, so it is refused.
    let send_1 = send_out_of_band_witness(&mut a, &a_on, &asset_id, &rid).await;
    let send_2 = send_out_of_band_witness(&mut a, &a_on, &asset_id, &rid).await;
    let res = a.provide_out_of_band_ack(a_on.clone(), rid.clone());
    assert_ack_err(res.await, "recipient ID matches several pending sends");
    for idx in [send_1.batch_transfer_idx, send_2.batch_transfer_idx] {
        let scope = TransferScope::BatchTransfer(idx);
        let transfers = a.list_transfers(AssetFilter::AnyOrNone, scope).unwrap();
        assert_eq!(transfers.len(), 1);
        assert_eq!(transfers[0].status, TransferStatus::WaitingCounterparty);
        let row = a.database.get_transfer(transfers[0].idx).unwrap().unwrap();
        assert_eq!(row.ack, None);
    }
}

const FEE_TEXT: &str = "Fee exceeds maximum configured by user (maxfeerate)";

/// Begin and sign a send of `AMOUNT` of a new NIA to `data` (witness data unless `blind`).
/// Return the asset ID, the signed PSBT and its txid.
async fn begin_to_receive(
    wallet: &mut Wallet,
    online: &Online,
    data: &ReceiveData,
    blind: bool,
    donation: bool,
) -> (String, String, String) {
    let asset_id = issue(wallet, vec![AMOUNT]);
    let map = HashMap::from([(
        asset_id.clone(),
        vec![recipient(
            &data.recipient_id,
            AMOUNT,
            (!blind).then_some(1000),
            PROXY_URL,
        )],
    )]);
    let unsigned = begin_map(wallet, online, map, donation).await.unwrap();
    let signed = wallet.sign_psbt(unsigned, None).unwrap();
    let txid = Psbt::from_str(&signed)
        .unwrap()
        .unsigned_tx
        .compute_txid()
        .to_string();
    (asset_id, signed, txid)
}

async fn witness_receive(wallet: &mut Wallet, online: &Online) -> ReceiveData {
    witness_rcv(
        wallet,
        online,
        None,
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap()
}

// a fee error of the recipient's broadcast after the ACK keeps the receive, which settles when the
// TX is broadcast elsewhere
#[wasm_bindgen_test]
async fn fee_error_after_ack_settles_when_broadcast_elsewhere() {
    let _reset = ResetMocks;
    clear_rpc_hooks();
    let (mut wallet, online) = nia_wallet(5).await;
    for blind in [false, true] {
        let (mut rcv, rcv_online) = nia_wallet(5).await;
        let data = if blind {
            blind_rcv(
                &mut rcv,
                &rcv_online,
                None,
                Assignment::Any,
                default_rcv_expiration(),
                vec![transport_endpoint(PROXY_URL)],
            )
            .await
            .unwrap()
        } else {
            witness_receive(&mut rcv, &rcv_online).await
        };
        let rid = data.recipient_id.clone();
        let (asset_id, signed, txid) =
            begin_to_receive(&mut wallet, &online, &data, blind, false).await;
        wallet.send_end(online.clone(), signed).await.unwrap();

        // the fail ACKs the receive, which releases the TX with a broadcast deadline
        reject_broadcasts(FEE_TEXT);
        let res = rcv
            .fail_transfers(
                rcv_online.clone(),
                Some(data.batch_transfer_idx),
                false,
                false,
            )
            .await;
        assert_eq!(res, Err(Error::CannotFailBatchTransfer));
        assert_eq!(
            transfer_of(&rcv, &rid).status,
            TransferStatus::WaitingConfirmations
        );

        // the sender broadcasts the TX
        clear_rpc_hooks();
        refresh(&mut wallet, &online).await;
        wait_unconfirmed(&txid).await;
        reject_broadcasts(FEE_TEXT);
        settle(&mut rcv, &rcv_online, &[rid]).await;
        clear_rpc_hooks();
        assert_eq!(balance(&rcv, &asset_id).settled, AMOUNT);
    }
}

// a broadcast error after an ACK with a broadcast deadline keeps the receive, and the next refresh
// broadcasts the TX again
#[wasm_bindgen_test]
async fn broadcast_error_after_ack_with_deadline_is_retried() {
    let _reset = ResetMocks;
    clear_rpc_hooks();
    let (mut wallet, online) = nia_wallet(5).await;
    let (mut rcv, rcv_online) = new_wallet().await;
    let data = witness_receive(&mut rcv, &rcv_online).await;
    let idx = data.batch_transfer_idx;
    let (asset_id, signed, txid) =
        begin_to_receive(&mut wallet, &online, &data, false, false).await;
    wallet.send_end(online.clone(), signed).await.unwrap();

    MOCK_BROADCAST_FAIL.replace(true);
    let res = rcv
        .refresh(rcv_online.clone(), None, vec![], false)
        .await
        .unwrap();
    assert!(!MOCK_BROADCAST_FAIL.take());
    assert_eq!(
        res[&idx],
        RefreshedTransfer {
            updated_status: Some(TransferStatus::WaitingConfirmations),
            failure: None,
        }
    );
    let batch = rcv.database.iter_batch_transfers().unwrap();
    let batch = batch.into_iter().find(|b| b.idx == idx).unwrap();
    assert!(batch.broadcast_deadline.is_some());

    // the sender does not refresh, so only the recipient can broadcast the TX
    let res = rcv
        .refresh(rcv_online.clone(), None, vec![], false)
        .await
        .unwrap();
    assert_eq!(
        res[&idx],
        RefreshedTransfer {
            updated_status: None,
            failure: None,
        }
    );
    wait_unconfirmed(&txid).await;
    settle(&mut rcv, &rcv_online, &[data.recipient_id]).await;
    assert_eq!(balance(&rcv, &asset_id).settled, AMOUNT);
}

// a broadcast error without a broadcast deadline fails the refresh and keeps the receive as it was
#[wasm_bindgen_test]
async fn broadcast_error_after_ack_without_deadline_fails_refresh() {
    let _reset = ResetMocks;
    clear_rpc_hooks();
    let (mut wallet, online) = nia_wallet(5).await;
    let (mut rcv, rcv_online) = new_wallet().await;
    let data = witness_receive(&mut rcv, &rcv_online).await;
    let idx = data.batch_transfer_idx;
    let rid = data.recipient_id.clone();
    let (asset_id, signed, _) = begin_to_receive(&mut wallet, &online, &data, false, true).await;
    wallet.send_end(online.clone(), signed).await.unwrap();

    MOCK_BROADCAST_FAIL.replace(true);
    let res = rcv
        .refresh(rcv_online.clone(), None, vec![], false)
        .await
        .unwrap();
    assert!(!MOCK_BROADCAST_FAIL.take());
    assert_eq!(res[&idx].updated_status, None);
    assert!(
        matches!(res[&idx].failure, Some(Error::FailedBroadcast { .. })),
        "{res:?}"
    );
    assert_eq!(
        transfer_of(&rcv, &rid).status,
        TransferStatus::WaitingCounterparty
    );
    let transfers = rcv.database.iter_transfers().unwrap();
    let transfer = transfers
        .into_iter()
        .find(|t| t.recipient_id.as_deref() == Some(rid.as_str()))
        .unwrap();
    assert_eq!(transfer.ack, None);

    let res = rcv
        .refresh(rcv_online.clone(), None, vec![], false)
        .await
        .unwrap();
    assert_eq!(
        res[&idx],
        RefreshedTransfer {
            updated_status: Some(TransferStatus::WaitingConfirmations),
            failure: None,
        }
    );
    settle(&mut rcv, &rcv_online, &[rid]).await;
    assert_eq!(balance(&rcv, &asset_id).settled, AMOUNT);
}

// a fee error without a broadcast deadline stops a fail of the receive before its expiration, as
// the TX may still be broadcast elsewhere
#[wasm_bindgen_test]
async fn fee_error_without_deadline_cannot_fail_before_expiration() {
    let _reset = ResetMocks;
    clear_rpc_hooks();
    let (mut wallet, online) = nia_wallet(5).await;
    let (mut rcv, rcv_online) = new_wallet().await;
    let data = witness_receive(&mut rcv, &rcv_online).await;
    let rid = data.recipient_id.clone();
    let (asset_id, signed, txid) = begin_to_receive(&mut wallet, &online, &data, false, true).await;
    // the consignment, with the signed TX, is posted before the sender broadcasts the TX
    reject_broadcasts(FEE_TEXT);
    let res = wallet.send_end(online.clone(), signed.clone()).await;
    assert!(matches!(res, Err(Error::MaxFeeExceeded { .. })), "{res:?}");

    let res = rcv
        .fail_transfers(
            rcv_online.clone(),
            Some(data.batch_transfer_idx),
            false,
            false,
        )
        .await;
    assert!(matches!(res, Err(Error::MaxFeeExceeded { .. })), "{res:?}");
    assert_eq!(
        transfer_of(&rcv, &rid).status,
        TransferStatus::WaitingCounterparty
    );

    // another party broadcasts the TX
    clear_rpc_hooks();
    let tx = Psbt::from_str(&signed).unwrap().extract_tx().unwrap();
    wallet.indexer().broadcast(&tx).await.unwrap();
    wait_unconfirmed(&txid).await;
    settle(&mut rcv, &rcv_online, &[rid]).await;
    assert_eq!(balance(&rcv, &asset_id).settled, AMOUNT);
}
