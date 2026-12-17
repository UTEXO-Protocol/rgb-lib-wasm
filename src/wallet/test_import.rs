use std::collections::{HashMap, HashSet};
use wasm_bindgen_test::*;

use super::offline::MAX_CONTRACT_SIZE;
use super::test_bfa::utils::*;
use super::test_bfa::{
    funded_wallet, s, send, send_and_settle, send_recipients, settle_both, wallet_data,
};
use super::test_burn::{inflate_and_settle, known_transitions};
use super::test_send::{coloring_info, esplora_config, psbt_to_color};
use crate::encryption::sha256_digest;
use crate::no_wallet::inspection::tests::bump_nonce;
use crate::no_wallet::{
    EvmRejectList, ResolveRejectList, RgbRejectListInfo, ValidationOptions, validate_consignment,
    validate_consignment_with_resolver,
};
use crate::wallet::idb_store::{load_snapshot, save_snapshot};
use crate::wallet::offline::test_wallet::{
    add_fake_txos, assert_no_partial_change, set_media, state,
};
use crate::wallet::{
    AssetFilter, Balance, Invoice, Online, SinglesigKeys, TransferScope, Wallet, WalletData,
};
use crate::{
    AssetSchema, Assignment, BitcoinNetwork, ConsignmentExt, DumbResolver, Error, EvmContract,
    FileContent, OS_ASSET, Operation, RgbTransfer, TransferStatus, WitnessVersion, generate_keys,
};
use bdk_wallet::KeychainKind;
use bdk_wallet::bitcoin::OutPoint;
use rgbstd::containers::Contract;
use rgbstd::contract::AllocatedState;
use rgbstd::persistence::RgbStore;
use rgbstd::rgbcore::commit_verify::Conceal;
use rgbstd::{ContractId, GraphSeal, OpId, Opout, Txid as RgbTxid};
use std::str::FromStr;

fn zero() -> Balance {
    Balance {
        settled: 0,
        future: 0,
        spendable: 0,
    }
}

/// A wallet with no UTXOs, online.
pub(super) async fn online_wallet(schemas: Vec<AssetSchema>) -> (Wallet, Online) {
    let (wd, keys) = wallet_data(schemas);
    let mut wallet = Wallet::new(wd, keys).await.unwrap();
    let online = wallet.go_online(go_online_options(false)).await.unwrap();
    (wallet, online)
}

/// Send 100 of `asset_id` from `a` to `c` and settle. Return the consignment and its TXID.
async fn sent_consignment(
    a: &mut Wallet,
    a_on: &Online,
    asset_id: &str,
    c: &mut Wallet,
    c_on: &Online,
) -> (RgbTransfer, String) {
    let txid = send(a, a_on, c, c_on, asset_id, Assignment::Fungible(100)).await;
    let bytes = a.get_send_consignment(asset_id, &txid).unwrap();
    settle_both(a, a_on, c, c_on).await;
    (RgbTransfer::load(&bytes[..]).unwrap(), txid)
}

async fn nia_consignment() -> (Wallet, Online, String, RgbTransfer, String) {
    let (mut a, a_on) = funded_wallet(wallet_data(vec![AssetSchema::Nia]), 2).await;
    let (mut c, c_on) = funded_wallet(wallet_data(vec![AssetSchema::Nia]), 1).await;
    let asset_id = a
        .issue_asset_nia(s("NIA"), s("Fixed"), 0, vec![1000])
        .unwrap()
        .asset_id;
    let (consignment, txid) = sent_consignment(&mut a, &a_on, &asset_id, &mut c, &c_on).await;
    (a, a_on, asset_id, consignment, txid)
}

fn nia_listed(wallet: &Wallet) -> Vec<(String, Balance)> {
    wallet
        .list_assets(vec![AssetSchema::Nia])
        .unwrap()
        .nia
        .unwrap()
        .into_iter()
        .map(|a| (a.asset_id, a.balance))
        .collect()
}

#[wasm_bindgen_test]
async fn import_contract_then_receive() {
    let (mut a, a_on, asset_id, consignment, txid) = nia_consignment().await;
    let (mut b, b_on) = online_wallet(vec![AssetSchema::Nia]).await;
    let endpoints = vec![transport_endpoint(PROXY_URL)];

    let unknown = witness_rcv(
        &mut b,
        &b_on,
        Some(asset_id.clone()),
        Assignment::Fungible(300),
        default_rcv_expiration(),
        endpoints.clone(),
    )
    .await;
    assert!(matches!(unknown, Err(Error::AssetNotFound { .. })));

    assert_no_partial_change(&mut b, "save_new_asset", 0, async |w| {
        w.save_new_asset(b_on.clone(), consignment.clone(), txid.clone())
            .await
    })
    .await;
    b.save_new_asset(b_on.clone(), consignment.clone(), txid.clone())
        .await
        .unwrap();
    assert_eq!(nia_listed(&b), vec![(asset_id.clone(), zero())]);
    // a second import validates, then fails on the known asset
    assert!(matches!(
        b.save_new_asset(b_on.clone(), consignment.clone(), txid.clone())
            .await,
        Err(Error::Database { .. })
    ));
    assert_eq!(nia_listed(&b).len(), 1);
    assert_eq!(b.rgb_contract_ids().unwrap().len(), 1);
    // an invalid consignment of the known asset fails validation
    let mut invalid = consignment.clone();
    assert!(invalid.modify_bundle(RgbTxid::from_str(&txid).unwrap(), bump_nonce));
    assert!(matches!(
        b.save_new_asset(b_on.clone(), invalid, txid.clone()).await,
        Err(Error::ConsignmentValidationFailed { .. })
    ));

    // the import is saved: reload with no flush
    let (wd_b, keys_b) = (b.get_wallet_data(), b.get_keys());
    drop(b);
    let mut b = Wallet::new(wd_b.clone(), keys_b.clone()).await.unwrap();
    let b_on = b.go_online(go_online_options(true)).await.unwrap();
    assert_eq!(nia_listed(&b), vec![(asset_id.clone(), zero())]);

    let backup = b.backup("import").unwrap();
    let restored = restore_and_load(
        &backup,
        "import",
        &format!("/tmp/import-{}", js_sys::Math::random()),
        &keys_b,
    )
    .await;
    assert_eq!(nia_listed(&restored), vec![(asset_id.clone(), zero())]);
    assert!(
        restored
            .rgb_contract_ids()
            .unwrap()
            .iter()
            .any(|c| c.to_string() == asset_id)
    );

    // a witness invoice for the asset needs no BTC
    assert!(b.list_unspents(None, false, true).await.unwrap().is_empty());
    let receive = witness_rcv(
        &mut b,
        &b_on,
        Some(asset_id.clone()),
        Assignment::Fungible(300),
        default_rcv_expiration(),
        endpoints,
    )
    .await
    .unwrap();
    let invoice = Invoice::new(receive.invoice.clone()).unwrap();
    assert_eq!(invoice.invoice_data().asset_id, Some(asset_id.clone()));

    let rid = receive.recipient_id;
    let recipient_map = HashMap::from([(
        asset_id.clone(),
        vec![recipient(&rid, 300, Some(1000), PROXY_URL)],
    )]);
    let begin = a
        .send_begin(
            a_on.clone(),
            recipient_map,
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
    let signed = a.sign_psbt(begin.psbt, None).unwrap();
    a.send_end(a_on.clone(), signed).await.unwrap();
    settle_both(&mut a, &a_on, &mut b, &b_on).await;

    assert_eq!(transfer_of(&b, &rid).status, TransferStatus::Settled);
    assert_eq!(
        b.get_asset_balance(asset_id.clone()).unwrap(),
        Balance {
            settled: 300,
            future: 300,
            spendable: 300,
        }
    );
    assert_eq!(a.get_asset_balance(asset_id).unwrap().settled, 600);
}

#[wasm_bindgen_test]
async fn import_contract_checks_and_blind_invoice() {
    let (_a, _a_on, asset_id, consignment, txid) = nia_consignment().await;

    let (d, d_on) = online_wallet(vec![AssetSchema::Ifa]).await;
    let mut invalid = consignment.clone();
    assert!(invalid.modify_bundle(RgbTxid::from_str(&txid).unwrap(), bump_nonce));
    assert!(matches!(
        d.save_new_asset(d_on, invalid, txid.clone()).await,
        Err(Error::ConsignmentValidationFailed { .. })
    ));
    assert!(matches!(
        d.save_new_asset(d_on, consignment.clone(), txid.clone())
            .await,
        Err(Error::Internal { ref details }) if details.starts_with("Stock err: ")
    ));
    assert!(d.rgb_contract_ids().unwrap().is_empty());

    let mut tampered = consignment.clone();
    tampered.genesis.timestamp += 1;
    let (mut e, e_on) = funded_wallet(wallet_data(vec![AssetSchema::Nia]), 1).await;
    assert!(matches!(
        e.save_new_asset(e_on.clone(), tampered.clone(), txid.clone())
            .await,
        Err(Error::ConsignmentValidationFailed { .. })
    ));
    assert!(nia_listed(&e).is_empty());
    assert!(e.rgb_contract_ids().unwrap().is_empty());

    e.save_new_asset(e_on.clone(), consignment.clone(), txid.clone())
        .await
        .unwrap();
    let receive = blind_rcv(
        &mut e,
        &e_on,
        Some(asset_id.clone()),
        Assignment::Fungible(50),
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap();
    let invoice = Invoice::new(receive.invoice).unwrap();
    assert_eq!(invoice.invoice_data().asset_id, Some(asset_id));
}

#[wasm_bindgen_test]
async fn import_contract_reject_list() {
    let url = format!("{REGTEST_HELPER_URL}/reject-list/test/import");
    serve_reject_list(&url, "");
    let schemas = vec![AssetSchema::Nia, AssetSchema::Ifa];
    let (mut a, a_on) = funded_wallet(wallet_data(schemas.clone()), 2).await;
    let (mut c, c_on) = funded_wallet(wallet_data(schemas.clone()), 1).await;
    let issued = a
        .issue_asset_ifa(
            Some(s("IFA")),
            s("Inflatable"),
            0,
            vec![1000],
            vec![100],
            Some(url.clone()),
            false,
            None,
            false,
        )
        .unwrap();
    let asset_id = issued.asset_id.clone();
    let expected = Some(RgbRejectListInfo::Url(url.clone()));
    assert_eq!(issued.reject_list, expected);
    let ifa = |w: &Wallet| w.list_assets(vec![AssetSchema::Ifa]).unwrap().ifa.unwrap();
    let reported = |w: &Wallet| {
        let metadata = w.get_asset_metadata(asset_id.clone()).unwrap();
        (
            ifa(w)[0].reject_list.clone(),
            metadata.reject_list,
            metadata.bridge_location,
        )
    };
    let (consignment, txid) = sent_consignment(&mut a, &a_on, &asset_id, &mut c, &c_on).await;
    assert_eq!(reported(&a), (expected.clone(), expected.clone(), None));

    let terminal = consignment.terminal_ops();
    assert_eq!(terminal.len(), 1);
    let opid = *terminal.iter().next().unwrap();
    let rejected = Opout::new(opid, OS_ASSET, 0).to_string();
    serve_reject_list(&url, &rejected);
    let (d, d_on) = online_wallet(schemas).await;
    match d
        .save_new_asset(d_on.clone(), consignment.clone(), txid.clone())
        .await
    {
        Err(Error::ConsignmentRejected { opouts }) => assert_eq!(opouts, vec![rejected.clone()]),
        res => panic!("unexpected result: {res:?}"),
    }
    assert!(ifa(&d).is_empty());
    assert!(d.rgb_contract_ids().unwrap().is_empty());

    serve_reject_list(&url, "");
    d.save_new_asset(d_on, consignment.clone(), txid.clone())
        .await
        .unwrap();
    let listed = ifa(&d);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].asset_id, asset_id);
    assert_eq!(listed[0].balance, zero());
    assert_eq!(reported(&d), (expected.clone(), expected, None));

    // validation checks the inputs and outputs of the terminal transfer
    let bytes = a.get_send_consignment(&asset_id, &txid).unwrap();
    let transfer = consignment
        .bundles
        .iter()
        .flat_map(|wb| wb.bundle.known_transitions.iter())
        .find(|kt| kt.opid == opid)
        .unwrap();
    let inputs: Vec<_> = transfer.transition.inputs.iter().collect();
    assert_eq!(inputs.len(), 1);
    let input = inputs[0].to_string();
    let mut all = vec![input.clone()];
    for (ty, typed) in transfer.transition.assignments.iter() {
        all.extend((0..typed.len_u16()).map(|no| Opout::new(opid, *ty, no).to_string()));
    }
    all.sort();
    let shielded: Vec<String> = all.iter().filter(|o| **o != rejected).cloned().collect();
    let validate = |list: &[String]| {
        serve_reject_list(&url, &list.join("\n"));
        let options = ValidationOptions {
            bitcoin_network: BitcoinNetwork::Regtest,
            offchain_txid: None,
            expected_asset_id: None,
            inspect: None,
        };
        let bytes = &bytes;
        async move {
            validate_consignment(bytes, &esplora_config(), &HashMap::new(), None, &options).await
        }
    };
    let refused = |opouts: Vec<String>| Err(Error::ConsignmentRejected { opouts });
    let allow = format!("!{rejected}");
    assert!(validate(&[]).await.is_ok());
    assert_eq!(
        validate(std::slice::from_ref(&rejected)).await,
        refused(vec![rejected.clone()])
    );
    assert!(validate(&[rejected.clone(), allow.clone()]).await.is_ok());
    // a rejected input taints every checked opout
    assert_eq!(validate(std::slice::from_ref(&input)).await, refused(all));
    // an allowed terminal shields itself only
    assert_eq!(validate(&[input, allow]).await, refused(shielded));

    // caller-supplied resolvers
    struct List(String);
    impl ResolveRejectList for List {
        fn get_url_reject_list(&self, _: &str) -> Result<String, Error> {
            Ok(self.0.clone())
        }
        fn get_evm_reject_list(&self, _: &EvmContract) -> Result<EvmRejectList, Error> {
            unreachable!()
        }
    }
    let options = ValidationOptions {
        bitcoin_network: BitcoinNetwork::Regtest,
        offchain_txid: Some(txid),
        expected_asset_id: None,
        inspect: None,
    };
    assert_eq!(
        validate_consignment_with_resolver(
            &bytes,
            &DumbResolver,
            None,
            Some(&List(rejected.clone())),
            None,
            &options
        ),
        refused(vec![rejected])
    );
}

/// A wallet that issues with no indexer.
pub(super) async fn offline_issuer(schemas: Vec<AssetSchema>) -> Wallet {
    let (wd, keys) = wallet_data(schemas);
    let wallet = Wallet::new(wd, keys).await.unwrap();
    add_fake_txos(&wallet);
    wallet
}

pub(super) fn media_digests(wallet: &Wallet, asset_id: &str) -> HashSet<String> {
    wallet
        .list_asset_media(asset_id.to_string())
        .unwrap()
        .into_iter()
        .map(|m| m.digest)
        .collect()
}

pub(super) fn last_operation(wallet: &Wallet) -> i128 {
    wallet
        .database
        .get_backup_info()
        .unwrap()
        .map_or(0, |i| i.last_operation_timestamp.parse().unwrap())
}

fn assert_same_metadata(a: &Wallet, b: &Wallet, asset_id: &str) {
    assert_eq!(
        b.get_asset_metadata(asset_id.to_string()).unwrap(),
        a.get_asset_metadata(asset_id.to_string()).unwrap()
    );
}

fn assert_unknown(wallet: &Wallet, asset_id: &str) {
    assert!(matches!(
        wallet.get_asset_metadata(asset_id.to_string()),
        Err(Error::AssetNotFound { .. })
    ));
}

#[wasm_bindgen_test]
async fn import_contract_success() {
    let (mut a, a_on) = funded_wallet(wallet_data(vec![AssetSchema::Nia]), 2).await;
    let (mut b, b_on) = funded_wallet(wallet_data(vec![AssetSchema::Nia]), 1).await;
    let asset_id = a
        .issue_asset_nia(s("NIA"), s("Fixed"), 0, vec![1000])
        .unwrap()
        .asset_id;
    let exported = a.export_contract(asset_id.clone()).unwrap();

    assert_unknown(&b, &asset_id);
    let before = last_operation(&b);
    b.import_contract(&exported.contract, exported.media)
        .unwrap();
    assert!(last_operation(&b) > before);
    assert_same_metadata(&a, &b, &asset_id);
    assert_eq!(nia_listed(&b), vec![(asset_id.clone(), zero())]);
    assert!(
        b.list_transfers(AssetFilter::Id(asset_id.clone()), TransferScope::All)
            .unwrap()
            .is_empty()
    );

    let rid = blind_rcv(
        &mut b,
        &b_on,
        Some(asset_id.clone()),
        Assignment::Fungible(100),
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap()
    .recipient_id;
    send_recipients(
        &mut a,
        &a_on,
        &asset_id,
        vec![recipient(&rid, 100, None, PROXY_URL)],
    )
    .await;
    settle_both(&mut a, &a_on, &mut b, &b_on).await;
    assert_eq!(transfer_of(&b, &rid).status, TransferStatus::Settled);
    assert_eq!(
        b.get_asset_balance(asset_id).unwrap(),
        Balance {
            settled: 100,
            future: 100,
            spendable: 100,
        }
    );
}

#[wasm_bindgen_test]
async fn import_contract_all_schemas() {
    let schemas = AssetSchema::VALUES.to_vec();
    let (wd, keys) = wallet_data(schemas.clone());
    let b = Wallet::new(wd, keys).await.unwrap();
    for schema in AssetSchema::VALUES {
        let a = offline_issuer(schemas.clone()).await;
        // an exhaustive match: a new schema does not compile until it is added here
        let asset_id = match schema {
            AssetSchema::Uda => {
                a.issue_asset_uda(s("UDA"), s("Uda"), None, 0, None, vec![])
                    .unwrap()
                    .asset_id
            }
            AssetSchema::Cfa => {
                a.issue_asset_cfa(s("Cfa"), None, 0, vec![100], None)
                    .unwrap()
                    .asset_id
            }
            AssetSchema::Nia => {
                a.issue_asset_nia(s("NIA"), s("Nia"), 0, vec![100])
                    .unwrap()
                    .asset_id
            }
            AssetSchema::Ifa => {
                a.issue_asset_ifa(
                    Some(s("IFA")),
                    s("Ifa"),
                    0,
                    vec![100],
                    vec![],
                    None,
                    false,
                    None,
                    false,
                )
                .unwrap()
                .asset_id
            }
            AssetSchema::Bfa => {
                a.issue_asset_bfa(
                    Some(s("BFA")),
                    s("Bfa"),
                    0,
                    1,
                    31337,
                    s("0x5FbDB2315678afecb367f032d93F642f64180aa3"),
                    None,
                    false,
                    None,
                    false,
                )
                .unwrap()
                .asset_id
            }
        };
        let exported = a.export_contract(asset_id.clone()).unwrap();
        b.import_contract(&exported.contract, exported.media)
            .unwrap();
        assert_same_metadata(&a, &b, &asset_id);
    }
}

#[wasm_bindgen_test]
async fn import_contract_media_success() {
    let mut a = offline_issuer(vec![AssetSchema::Nia]).await;
    let digest = set_media(&mut a, b"nia media");
    let x = a
        .issue_asset_nia(s("X"), s("X"), 0, vec![100])
        .unwrap()
        .asset_id;
    set_media(&mut a, b"nia media");
    let y = a
        .issue_asset_nia(s("Y"), s("Y"), 0, vec![100])
        .unwrap()
        .asset_id;
    let x_contract = a.export_contract(x.clone()).unwrap().contract;
    let y_contract = a.export_contract(y.clone()).unwrap().contract;
    let (wd, keys) = wallet_data(vec![AssetSchema::Nia]);
    let mut b = Wallet::new(wd, keys).await.unwrap();

    // without its media, the import is refused and no media stays
    for media in [vec![], vec![b"other".to_vec()]] {
        let before = state(&b);
        assert!(matches!(
            b.import_contract(&x_contract, media),
            Err(Error::InvalidAttachments { .. })
        ));
        assert_eq!(state(&b), before);
        assert_unknown(&b, &x);
    }
    assert_no_partial_change(&mut b, "import_contract", 0, async |w| {
        w.import_contract(&x_contract, vec![b"nia media".to_vec()])
    })
    .await;

    // the wallet ignores the extra blob
    b.import_contract(&x_contract, vec![b"extra".to_vec(), b"nia media".to_vec()])
        .unwrap();
    assert_eq!(b.media.borrow()[&digest], b"nia media");
    assert!(
        !b.media
            .borrow()
            .contains_key(&hex::encode(sha256_digest(b"extra")))
    );
    assert_eq!(media_digests(&b, &x), HashSet::from([digest.clone()]));
    assert_same_metadata(&a, &b, &x);

    // media already present is not needed
    b.import_contract(&y_contract, vec![]).unwrap();
    assert_eq!(media_digests(&b, &y), HashSet::from([digest]));
}

#[wasm_bindgen_test]
async fn import_contract_fail() {
    let mut a = offline_issuer(vec![AssetSchema::Nia]).await;
    let asset_id = a
        .issue_asset_nia(s("NIA"), s("Nia"), 0, vec![100])
        .unwrap()
        .asset_id;
    let nia = a.export_contract(asset_id.clone()).unwrap().contract;
    let transfer_bytes = include_bytes!("../../tests/fixtures/inspection/send.rgbc");
    let (wd, keys) = wallet_data(vec![AssetSchema::Nia]);
    let mut b = Wallet::new(wd.clone(), keys).await.unwrap();
    // a refused import changes nothing
    let refused = |w: &mut Wallet, bytes: &[u8]| {
        let before = state(w);
        let res = w.import_contract(bytes, vec![]);
        assert_eq!(state(w), before);
        res.unwrap_err()
    };

    let too_large = vec![0u8; MAX_CONTRACT_SIZE as usize + 1];
    assert!(matches!(
        refused(&mut b, &too_large),
        Error::FileTooLarge { max_size } if max_size == MAX_CONTRACT_SIZE
    ));
    assert_unknown(&b, &asset_id);
    assert_eq!(refused(&mut b, b"not a contract"), Error::InvalidContract);
    assert_eq!(refused(&mut b, transfer_bytes), Error::InvalidContract);
    assert_unknown(&b, &asset_id);

    let mut tampered = Contract::load(&nia[..]).unwrap();
    tampered.genesis.globals = Default::default();
    let tampered_id = tampered.genesis.contract_id().to_string();
    let mut tampered_bytes = vec![];
    tampered.save(&mut tampered_bytes).unwrap();
    assert!(matches!(
        refused(&mut b, &tampered_bytes),
        Error::ConsignmentValidationFailed { .. }
    ));
    assert_unknown(&b, &tampered_id);

    assert_eq!(
        refused(&mut a, &nia),
        Error::AssetAlreadyKnown {
            asset_id: asset_id.clone()
        }
    );
    b.import_contract(&nia, vec![]).unwrap();
    assert_eq!(
        refused(&mut b, &nia),
        Error::AssetAlreadyKnown {
            asset_id: asset_id.clone()
        }
    );

    let (wd_ifa, keys_ifa) = wallet_data(vec![AssetSchema::Ifa]);
    let mut c = Wallet::new(wd_ifa, keys_ifa).await.unwrap();
    assert_eq!(
        refused(&mut c, &nia),
        Error::UnsupportedSchema {
            asset_schema: AssetSchema::Nia
        }
    );
    assert_unknown(&c, &asset_id);

    let testnet_keys = generate_keys(BitcoinNetwork::Testnet, WitnessVersion::Taproot);
    let mut d = Wallet::new(
        WalletData {
            bitcoin_network: BitcoinNetwork::Testnet,
            ..wd
        },
        SinglesigKeys::from_keys(&testnet_keys, None),
    )
    .await
    .unwrap();
    assert!(matches!(
        refused(&mut d, &nia),
        Error::ConsignmentValidationFailed { .. }
    ));
    assert_unknown(&d, &asset_id);
}

#[wasm_bindgen_test]
async fn import_contract_ifa_inflated() {
    let (mut a, a_on) = funded_wallet(wallet_data(vec![AssetSchema::Ifa]), 3).await;
    let asset_id = a
        .issue_asset_ifa(
            Some(s("IFA")),
            s("Inflatable"),
            0,
            vec![1000],
            vec![100],
            None,
            false,
            None,
            false,
        )
        .unwrap()
        .asset_id;
    inflate_and_settle(&mut a, &a_on, &asset_id, 100).await;
    let supply = |w: &Wallet| {
        let metadata = w.get_asset_metadata(asset_id.clone()).unwrap();
        (metadata.initial_supply, metadata.known_circulating_supply)
    };
    assert_eq!(supply(&a), (1000, 1100));

    let (mut b, b_on) = funded_wallet(wallet_data(vec![AssetSchema::Ifa]), 1).await;
    let exported = a.export_contract(asset_id.clone()).unwrap();
    b.import_contract(&exported.contract, exported.media)
        .unwrap();
    assert_eq!(supply(&b), (1000, 1000));

    send_and_settle(&mut a, &a_on, &mut b, &b_on, &asset_id, 1001).await;
    assert_eq!(supply(&b), (1000, 1100));
}

#[wasm_bindgen_test]
async fn import_contract_persisted() {
    let mut a = offline_issuer(vec![AssetSchema::Nia]).await;
    let digest = set_media(&mut a, b"nia media");
    let asset_id = a
        .issue_asset_nia(s("NIA"), s("Nia"), 0, vec![100])
        .unwrap()
        .asset_id;
    let exported = a.export_contract(asset_id.clone()).unwrap();
    let (wd, keys) = wallet_data(vec![AssetSchema::Nia]);
    let b = Wallet::new(wd.clone(), keys.clone()).await.unwrap();
    b.import_contract(&exported.contract, exported.media)
        .unwrap();
    b.flush().await.unwrap();
    drop(b);

    let b = Wallet::new(wd, keys).await.unwrap();
    assert_same_metadata(&a, &b, &asset_id);
    assert_eq!(media_digests(&b, &asset_id), HashSet::from([digest]));
    assert_eq!(
        b.export_contract(asset_id).unwrap().media,
        vec![b"nia media".to_vec()]
    );
}

#[wasm_bindgen_test]
async fn import_contract_after_failed_save() {
    let a = offline_issuer(vec![AssetSchema::Nia]).await;
    let asset_id = a
        .issue_asset_nia(s("NIA"), s("Nia"), 0, vec![100])
        .unwrap()
        .asset_id;
    let exported = a.export_contract(asset_id.clone()).unwrap();
    let (wd, keys) = wallet_data(vec![AssetSchema::Nia]);
    let b = Wallet::new(wd.clone(), keys.clone()).await.unwrap();
    b.flush().await.unwrap();
    let key = b.idb_key();
    let mut own = load_snapshot(&key).await.unwrap().unwrap();
    // another wallet saves, so IndexedDB refuses the writes of b
    Wallet::new(wd.clone(), keys.clone())
        .await
        .unwrap()
        .flush()
        .await
        .unwrap();
    assert!(matches!(b.flush().await, Err(Error::Database { .. })));

    assert!(matches!(
        b.import_contract(&exported.contract, exported.media),
        Err(Error::Database { .. })
    ));
    assert_same_metadata(&a, &b, &asset_id);

    // put back a snapshot of b, so its next save commits
    let stored = load_snapshot(&key).await.unwrap().unwrap();
    own.sequence = stored.sequence + 1;
    save_snapshot(&key, &own, Some((stored.writer, stored.sequence)))
        .await
        .unwrap();
    b.flush().await.unwrap();
    assert_eq!(b.last_save_error(), None);
    drop(b);

    let b = Wallet::new(wd, keys).await.unwrap();
    assert_same_metadata(&a, &b, &asset_id);
}

/// Pay the whole `amount` of the asset to the first address of `a`, with `color_psbt_and_consume`
/// and the blinding 777. Return the consignment, the TXID and the vout.
async fn color_and_consign(a: &mut Wallet, asset_id: &str, amount: u64) -> (Vec<u8>, String, u32) {
    let mut psbt = psbt_to_color(a, false).await;
    let transfers = a
        .color_psbt_and_consume(&mut psbt, coloring_info(asset_id, amount))
        .await
        .unwrap();
    assert_eq!(transfers.len(), 1);
    let script = a
        .bdk_wallet
        .peek_address(KeychainKind::External, 0)
        .script_pubkey();
    // coloring can add the OP_RETURN before the output
    let vout = psbt
        .unsigned_tx
        .output
        .iter()
        .position(|o| o.script_pubkey == script)
        .unwrap() as u32;
    let mut bytes = vec![];
    transfers[0].save(&mut bytes).unwrap();
    (bytes, psbt.unsigned_tx.compute_txid().to_string(), vout)
}

/// Check that the stock has the seal with blinding 777 and the `assignment` that `opid` pays to
/// it. An issued UDA token has index 0 and fraction 1.
fn assert_received(
    w: &Wallet,
    asset_id: &str,
    txid: &str,
    vout: u32,
    opid: OpId,
    assignment: Assignment,
) {
    let runtime = w.rgb_runtime().unwrap();
    let seal = GraphSeal::with_blinded_vout(vout, 777);
    assert_eq!(
        runtime
            .stock
            .as_store()
            .seal_of_secret(seal.conceal())
            .unwrap(),
        Some(seal)
    );
    let outpoint = OutPoint::from_str(&format!("{txid}:{vout}")).unwrap();
    let assigned: Vec<(Opout, AllocatedState)> = runtime
        .contract_assignments_for(ContractId::from_str(asset_id).unwrap(), [outpoint])
        .unwrap()
        .into_values()
        .flatten()
        .collect();
    assert_eq!(assigned.len(), 1);
    assert_eq!(assigned[0].0.op, opid);
    let stored = match &assigned[0].1 {
        AllocatedState::Amount(a) => Assignment::Fungible(a.as_u64()),
        AllocatedState::Data(d) => {
            let allocation = rgbstd::Allocation::from(d.clone());
            assert_eq!(u32::from(allocation.token_index()), 0);
            assert_eq!(amplify::Wrapper::to_inner(&allocation.fraction()), 1);
            Assignment::NonFungible
        }
        AllocatedState::Void => Assignment::Any,
    };
    assert_eq!(stored, assignment);
}

#[wasm_bindgen_test]
async fn accept_transfer_consignment_success() {
    let (mut a, _a_on) = funded_wallet(wallet_data(vec![AssetSchema::Nia]), 1).await;
    let digest = set_media(&mut a, b"accept media");
    let asset_id = a
        .issue_asset_nia(s("NIA"), s("Fixed"), 0, vec![1000])
        .unwrap()
        .asset_id;
    let (mut c, c_on) =
        online_wallet(vec![AssetSchema::Nia, AssetSchema::Uda, AssetSchema::Cfa]).await;
    let (bytes, txid, vout) = color_and_consign(&mut a, &asset_id, 1000).await;
    let opid = known_transitions(&RgbTransfer::load(&bytes[..]).unwrap(), &txid)[0].opid;

    // an error after the stock changes, and a failed save, change nothing
    for fault in ["accept_transfer_consignment", "flush"] {
        assert_no_partial_change(&mut c, fault, 0, async |w| {
            w.accept_transfer_consignment(c_on.clone(), &bytes, txid.clone(), vout, 777)
                .await
        })
        .await;
    }

    let before = state(&c);
    let (consignment, assignments, media) = c
        .accept_transfer_consignment(c_on.clone(), &bytes, txid.clone(), vout, 777)
        .await
        .unwrap();
    let contract_id = consignment.contract_id();
    assert_eq!(contract_id.to_string(), asset_id);
    assert_eq!(assignments, vec![Assignment::Fungible(1000)]);
    assert_eq!(media, HashSet::from([digest.clone()]));
    // the stock only, as in rgb-lib
    let after = state(&c);
    assert_eq!(after["db"], before["db"]);
    assert_eq!(after["media"], before["media"]);
    assert_received(&c, &asset_id, &txid, vout, opid, Assignment::Fungible(1000));

    // UDA and CFA
    let (mut u, _u_on) = funded_wallet(wallet_data(vec![AssetSchema::Uda]), 1).await;
    let uda = u
        .issue_asset_uda(
            s("UDA"),
            s("Uda"),
            None,
            0,
            Some(b"uda media".to_vec()),
            vec![b"uda att".to_vec()],
        )
        .unwrap()
        .asset_id;
    let (mut f, _f_on) = funded_wallet(wallet_data(vec![AssetSchema::Cfa]), 1).await;
    let cfa = f
        .issue_asset_cfa(s("Cfa"), None, 0, vec![1000], Some(b"cfa media".to_vec()))
        .unwrap()
        .asset_id;
    let before = state(&c);
    for (w, asset_id, amount, assignment, n_media) in [
        (&mut u, &uda, 1, Assignment::NonFungible, 2),
        (&mut f, &cfa, 1000, Assignment::Fungible(1000), 1),
    ] {
        let (bytes, txid, vout) = color_and_consign(w, asset_id, amount).await;
        let opid = known_transitions(&RgbTransfer::load(&bytes[..]).unwrap(), &txid)[0].opid;
        let (_, assignments, media) = c
            .accept_transfer_consignment(c_on.clone(), &bytes, txid.clone(), vout, 777)
            .await
            .unwrap();
        assert_eq!(assignments, vec![assignment.clone()]);
        assert_eq!(media, media_digests(w, asset_id));
        assert_eq!(media.len(), n_media);
        assert_received(&c, asset_id, &txid, vout, opid, assignment);
    }
    let after = state(&c);
    assert_eq!(after["db"], before["db"]);
    assert_eq!(after["media"], before["media"]);

    let mut c2 = Wallet::new(c.get_wallet_data(), c.get_keys())
        .await
        .unwrap();
    assert_eq!(state(&c2)["stock"], state(&c)["stock"]);
    let c2_on = c2.go_online(go_online_options(false)).await.unwrap();
    let (consignment, assignments, media) = c2
        .accept_transfer_consignment(c2_on, &bytes, txid, vout, 777)
        .await
        .unwrap();
    assert_eq!(consignment.contract_id(), contract_id);
    assert_eq!(assignments, vec![Assignment::Fungible(1000)]);
    assert_eq!(media, HashSet::from([digest]));
}

#[wasm_bindgen_test]
async fn accept_transfer_consignment_reject_list() {
    let url = format!("{REGTEST_HELPER_URL}/reject-list/test/accept");
    serve_reject_list(&url, "");
    let schemas = vec![AssetSchema::Nia, AssetSchema::Ifa];
    let (mut a, _a_on) = funded_wallet(wallet_data(schemas.clone()), 1).await;
    // no inflation right, so the input holds the asset only
    let asset_id = a
        .issue_asset_ifa(
            Some(s("IFA")),
            s("Inflatable"),
            0,
            vec![1000],
            vec![],
            Some(url.clone()),
            false,
            None,
            false,
        )
        .unwrap()
        .asset_id;
    let (mut c, c_on) = online_wallet(schemas).await;
    let (bytes, txid, vout) = color_and_consign(&mut a, &asset_id, 1000).await;
    let consignment = RgbTransfer::load(&bytes[..]).unwrap();
    let kt = known_transitions(&consignment, &txid)[0];
    let opid = kt.opid;
    let issuance = *kt.transition.inputs.iter().next().unwrap();
    let received = Opout::new(opid, OS_ASSET, 0);
    let before = state(&c);

    let accept = async |c: &mut Wallet, bytes: &[u8], txid: &str| {
        c.accept_transfer_consignment(c_on.clone(), bytes, txid.to_string(), vout, 777)
            .await
    };
    let rejected = Err(Error::ConsignmentRejected {
        opouts: vec![received.to_string()],
    });
    assert_eq!(
        accept(&mut c, &bytes, "invalidTxid").await,
        Err(Error::InvalidTxid)
    );
    assert_eq!(state(&c), before);
    assert_eq!(
        accept(&mut c, b"not a consignment", &txid).await,
        Err(Error::InvalidConsignment)
    );
    assert_eq!(state(&c), before);
    let mut tampered = consignment.clone();
    assert!(tampered.modify_bundle(RgbTxid::from_str(&txid).unwrap(), bump_nonce));
    let mut tampered_bytes = vec![];
    tampered.save(&mut tampered_bytes).unwrap();
    assert_eq!(
        accept(&mut c, &tampered_bytes, &txid).await,
        Err(Error::InvalidConsignment)
    );
    assert_eq!(state(&c), before);
    serve_reject_list(&url, &received.to_string());
    assert_eq!(accept(&mut c, &bytes, &txid).await, rejected);
    assert_eq!(state(&c), before);
    // a rejected ancestor taints the received assignment
    serve_reject_list(&url, &issuance.to_string());
    assert_eq!(accept(&mut c, &bytes, &txid).await, rejected);
    assert_eq!(state(&c), before);

    // an allowed received assignment shields its rejected ancestor
    serve_reject_list(&url, &format!("{issuance}\n!{received}"));
    let (_, assignments, _) = accept(&mut c, &bytes, &txid).await.unwrap();
    assert_eq!(assignments, vec![Assignment::Fungible(1000)]);
    assert_received(&c, &asset_id, &txid, vout, opid, Assignment::Fungible(1000));
}
