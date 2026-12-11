use amplify::Wrapper;
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use wasm_bindgen_test::*;

use super::offline::LocalAssetData;
use super::offline::test_wallet::state;
use super::test_bfa::utils::{
    PROXY_URL, blind_rcv, default_rcv_expiration, default_send_expiration, go_online_options,
    poll_until, recipient, refresh, transport_endpoint,
};
use super::test_bfa::{funded_wallet, s, send, settle_both, wallet_data};
use super::test_import::{last_operation, media_digests, offline_issuer, online_wallet};
use super::test_send::{begin_map, invoice, issue};
use crate::ColoringType;
use crate::ConsignmentExt;
use crate::encryption::sha256_digest;
use crate::keys::restore_keys;
use crate::wallet::{
    AssetFilter, EmbeddedMedia, Media, Outpoint, ProofOfReserves, SinglesigKeys, Token, TokenLight,
    TransferScope, Wallet,
};
use crate::{
    AssetSchema, Assignment, BitcoinNetwork, Error, SchemaId, TransferKind, TransferStatus,
    TypeOfTransition, WitnessVersion, generate_keys,
};
use rgbstd::containers::FileContent;

const ASSET_ID: &str = "rgb:uda-token-test";

#[wasm_bindgen_test]
async fn token_rows_survive_snapshot() {
    let (wd, keys) = wallet_data(vec![AssetSchema::Nia, AssetSchema::Uda]);
    let wallet = Wallet::new(wd.clone(), keys.clone()).await.unwrap();
    let (_, terms) = wallet.file_details(b"terms", "media").unwrap();
    let (_, primary) = wallet.file_details(b"primary", "media").unwrap();
    let (_, att_a) = wallet.file_details(b"att-a", "attachments[0]").unwrap();
    let token = Token {
        index: 7,
        ticker: Some("TKN".to_string()),
        name: Some("Token".to_string()),
        details: Some("token details".to_string()),
        embedded_media: Some(EmbeddedMedia {
            mime: "image/png".to_string(),
            data: vec![1, 2, 3],
        }),
        media: Some(primary.clone()),
        // sparse ids, and attachment 4 repeats the primary media
        attachments: HashMap::from([(1, att_a.clone()), (4, primary.clone())]),
        reserves: Some(ProofOfReserves {
            utxo: Outpoint {
                txid: "11".repeat(32),
                vout: 0,
            },
            proof: vec![4, 5, 6],
        }),
    };
    // a second token reuses attachment id 1 and sets only the reserves flag
    let (_, att_b) = wallet.file_details(b"att-b", "attachments[0]").unwrap();
    let token_b = Token {
        index: 0,
        embedded_media: None,
        media: None,
        attachments: HashMap::from([(1, att_b)]),
        ..token.clone()
    };
    let terms_idx = wallet
        .get_or_insert_media(terms.digest.clone(), terms.mime.clone())
        .unwrap();
    let save = |asset_id: &str, token: &Token| {
        wallet
            .add_asset_to_db(
                asset_id.to_string(),
                &AssetSchema::Uda,
                None,
                1,
                LocalAssetData {
                    name: "UDA".to_string(),
                    precision: 0,
                    ticker: Some("UDA".to_string()),
                    details: None,
                    media_idx: Some(terms_idx),
                    initial_supply: 1,
                    max_supply: None,
                    known_circulating_supply: None,
                    bridge_location: None,
                    reject_list: None,
                    linked_from_contract: None,
                    token: Some(token.clone()),
                },
            )
            .unwrap()
            .idx
    };
    let asset_idx = save(ASSET_ID, &token);
    let asset_b_idx = save("rgb:uda-token-test-b", &token_b);

    wallet.flush().await.unwrap();
    drop(wallet);
    let wallet = Wallet::new(wd, keys).await.unwrap();

    let db = &wallet.database;
    let (medias, tokens, token_medias) = (
        db.iter_media().unwrap(),
        db.iter_tokens().unwrap(),
        db.iter_token_medias().unwrap(),
    );
    let get = |idx| wallet.get_asset_token(idx, &medias, &tokens, &token_medias);
    assert_eq!(get(asset_idx), Some(TokenLight::from(token)));
    assert_eq!(get(asset_b_idx), Some(TokenLight::from(token_b)));
    assert_eq!(medias.len(), 4);
    assert_eq!(token_medias.len(), 4);
    assert_eq!(
        wallet.list_asset_media(ASSET_ID.to_string()).unwrap(),
        HashSet::from([terms, primary, att_a])
    );
}

#[wasm_bindgen_test]
async fn media_from_bytes() {
    let (wd, keys) = wallet_data(vec![AssetSchema::Nia]);
    let wallet = Wallet::new(wd, keys).await.unwrap();
    let png: &[u8] = include_bytes!("../../tests/fixtures/media/qrcode.png");
    let cases: [(&[u8], &str); 3] = [
        (png, "image/png"),
        (b"rgb-lib-wasm media\n", "text/plain"),
        (&[0u8; 1000], "application/octet-stream"),
    ];
    for (bytes, mime) in cases {
        let (attachment, media) = wallet.file_details(bytes, "media").unwrap();
        let digest = hex::encode(sha256_digest(bytes));
        assert_eq!(
            media,
            Media {
                file_path: wallet
                    .get_media_dir()
                    .join(&digest)
                    .to_string_lossy()
                    .to_string(),
                digest: digest.clone(),
                mime: mime.to_string(),
            }
        );
        assert_eq!(hex::encode(attachment.digest), digest);
        assert_eq!(attachment.ty.to_string(), mime);
        assert_eq!(wallet.media.borrow()[&digest], bytes);
    }
    for input in ["media", "attachments[2]"] {
        assert!(matches!(
            wallet.file_details(&[], input),
            Err(Error::EmptyFile { file_path }) if file_path == input
        ));
    }
    for (details, msg) in [
        (String::new(), "ident must contain at least one character"),
        ("a".repeat(256), "string has invalid length."),
    ] {
        assert!(matches!(
            wallet.check_details(details),
            Err(Error::InvalidDetails { details: m }) if m == msg
        ));
    }
    assert!(wallet.check_details("d".to_string()).is_ok());
}

fn stock_schema_ids(wallet: &Wallet) -> HashSet<SchemaId> {
    wallet
        .rgb_runtime()
        .unwrap()
        .schemata()
        .unwrap()
        .into_iter()
        .map(|s| s.id)
        .collect()
}

fn ids(schemas: &[AssetSchema]) -> HashSet<SchemaId> {
    schemas.iter().map(|s| SchemaId::from(*s)).collect()
}

#[wasm_bindgen_test]
async fn uda_cfa_schemas_open() {
    use AssetSchema::*;
    let (mut wd, _) = wallet_data(vec![Nia, Uda, Cfa]);
    wd.bitcoin_network = BitcoinNetwork::Mainnet;
    let keys = generate_keys(BitcoinNetwork::Mainnet, WitnessVersion::Taproot);
    Wallet::new(wd, SinglesigKeys::from_keys(&keys, None))
        .await
        .unwrap();

    let (wd, keys) = wallet_data(AssetSchema::VALUES.to_vec());
    let wallet = Wallet::new(wd, keys).await.unwrap();
    assert_eq!(stock_schema_ids(&wallet), ids(&AssetSchema::VALUES));
    let assets = wallet.list_assets(vec![]).unwrap();
    assert_eq!(assets.uda, Some(vec![]));
    assert_eq!(assets.cfa, Some(vec![]));
    let assets = wallet.list_assets(vec![Nia]).unwrap();
    assert_eq!(assets.uda, None);
    assert_eq!(assets.cfa, None);

    let (mut wd, keys) = wallet_data(vec![Nia]);
    let wallet = Wallet::new(wd.clone(), keys.clone()).await.unwrap();
    assert_eq!(stock_schema_ids(&wallet), ids(&[Nia]));
    wallet.flush().await.unwrap();
    drop(wallet);
    wd.supported_schemas = vec![Nia, Uda];
    let wallet = Wallet::new(wd, keys).await.unwrap();
    assert_eq!(stock_schema_ids(&wallet), ids(&[Nia, Uda]));
}

// a NIA sent to a wallet that supports only UDA fails on refresh, and a wallet reopened with only
// CFA refuses to send that NIA
#[wasm_bindgen_test]
async fn nia_with_other_schema_wallets() {
    let (wd, keys) = wallet_data(vec![AssetSchema::Nia]);
    let (mut sender, sender_on) = funded_wallet((wd.clone(), keys.clone()), 3).await;
    let asset_id = issue(&sender, vec![1000]);
    let (mut rcv, rcv_on) = funded_wallet(wallet_data(vec![AssetSchema::Uda]), 1).await;

    send(
        &mut sender,
        &sender_on,
        &mut rcv,
        &rcv_on,
        &asset_id,
        Assignment::Fungible(66),
    )
    .await;
    let received = |w: &Wallet| {
        w.list_transfers(AssetFilter::AnyOrNone, TransferScope::All)
            .unwrap()
            .into_iter()
            .find(|t| t.kind == TransferKind::ReceiveBlind)
            .unwrap()
    };
    assert_eq!(received(&rcv).status, TransferStatus::WaitingCounterparty);
    refresh(&mut rcv, &rcv_on).await;
    assert_eq!(received(&rcv).status, TransferStatus::Failed);

    sender.flush().await.unwrap();
    drop(sender);
    let mut cfa_wd = wd;
    cfa_wd.supported_schemas = vec![AssetSchema::Cfa];
    let mut cfa = Wallet::new(cfa_wd, keys).await.unwrap();
    let cfa_on = cfa.go_online(go_online_options(false)).await.unwrap();
    let rid = invoice(&mut rcv, &rcv_on, Assignment::Any, &[PROXY_URL]).await;
    let map = HashMap::from([(asset_id, vec![recipient(&rid, 66, None, PROXY_URL)])]);
    assert!(matches!(
        begin_map(&mut cfa, &cfa_on, map, false).await,
        Err(Error::UnsupportedSchema {
            asset_schema: AssetSchema::Nia
        })
    ));
}

const AMOUNT: u64 = 666;
const PNG: &[u8] = include_bytes!("../../tests/fixtures/media/qrcode.png");
const TEXT: &[u8] = b"rgb-lib-wasm media\n";

fn digest(bytes: &[u8]) -> String {
    hex::encode(sha256_digest(bytes))
}

fn stock_ids(w: &Wallet) -> Vec<rgbstd::ContractId> {
    w.rgb_contract_ids().unwrap()
}

fn db_json(w: &Wallet) -> String {
    serde_json::to_string(&*w.database).unwrap()
}

async fn stored_media(w: &Wallet, digest: &str) -> bool {
    let key = w.idb_key();
    poll_until(2000, || {
        let key = key.clone();
        async move {
            crate::wallet::idb_store::load_snapshot(&key)
                .await
                .unwrap()
                .is_some_and(|s| s.media.contains_key(digest))
        }
    })
    .await
}

// the call fails with the expected error and changes neither the DB nor the stock
fn assert_unchanged<T: std::fmt::Debug>(
    w: &Wallet,
    call: impl FnOnce(&Wallet) -> Result<T, Error>,
    check: impl FnOnce(&Error) -> bool,
) {
    let db = db_json(w);
    let stock = stock_ids(w);
    let err = call(w).unwrap_err();
    assert!(check(&err), "{err:?}");
    assert_eq!(db_json(w), db);
    assert_eq!(stock_ids(w), stock);
}

async fn outpoints_of(w: &mut Wallet, asset_id: &str) -> Vec<Outpoint> {
    w.list_unspents(None, false, true)
        .await
        .unwrap()
        .into_iter()
        .filter(|u| {
            u.rgb_allocations
                .iter()
                .any(|a| a.asset_id.as_deref() == Some(asset_id))
        })
        .map(|u| u.utxo.outpoint)
        .collect()
}

#[wasm_bindgen_test]
async fn issue_cfa_success() {
    let mut w = offline_issuer(vec![AssetSchema::Nia, AssetSchema::Cfa, AssetSchema::Uda]).await;
    let nia_id = issue(&w, vec![AMOUNT]);
    let before = stock_ids(&w);

    let t0 = last_operation(&w);
    let asset = w
        .issue_asset_cfa(
            "NAME".to_string(),
            Some("DETAILS".to_string()),
            2,
            vec![AMOUNT],
            Some(PNG.to_vec()),
        )
        .unwrap();
    assert!(last_operation(&w) > t0);
    assert_eq!(asset.name, "NAME");
    assert_eq!(asset.details.as_deref(), Some("DETAILS"));
    assert_eq!(asset.precision, 2);
    assert_eq!(asset.issued_supply, AMOUNT);
    assert_eq!(
        (
            asset.balance.settled,
            asset.balance.future,
            asset.balance.spendable
        ),
        (AMOUNT, AMOUNT, AMOUNT)
    );
    let media = asset.media.unwrap();
    assert_eq!(media.digest, digest(PNG));
    assert_eq!(media.mime, "image/png");
    assert_eq!(w.media.borrow().get(&media.digest).unwrap(), PNG);
    let cid = rgbstd::ContractId::from_str(&asset.asset_id).unwrap();
    let terms = w
        .rgb_runtime()
        .unwrap()
        .contract_wrapper::<schemata::CollectibleFungibleAsset>(cid)
        .unwrap()
        .contract_terms();
    let terms_media = Media::from_attachment(&terms.media.unwrap(), w.get_media_dir());
    assert_eq!(terms_media.digest, digest(PNG));
    assert_eq!(terms_media.mime, "image/png");
    let metadata = w.get_asset_metadata(asset.asset_id.clone()).unwrap();
    assert_eq!(metadata.asset_schema, AssetSchema::Cfa);
    assert_eq!(metadata.initial_supply, AMOUNT);
    assert_eq!(metadata.name, "NAME");
    assert_eq!(metadata.precision, 2);
    assert_eq!(metadata.ticker, None);
    assert_eq!(metadata.details.as_deref(), Some("DETAILS"));
    assert!(metadata.token.is_none());

    let transfers = w
        .list_transfers(AssetFilter::Id(asset.asset_id.clone()), TransferScope::All)
        .unwrap();
    assert_eq!(transfers.len(), 1);
    assert_eq!(transfers[0].kind, TransferKind::Issuance);
    assert_eq!(transfers[0].status, TransferStatus::Settled);
    assert_eq!(transfers[0].requested_assignment, None);
    assert_eq!(transfers[0].assignments, vec![Assignment::Fungible(AMOUNT)]);
    let unspents = w.list_unspents(None, false, true).await.unwrap();
    let allocs: Vec<_> = unspents
        .iter()
        .flat_map(|u| u.rgb_allocations.iter())
        .filter(|a| a.asset_id.as_deref() == Some(asset.asset_id.as_str()))
        .collect();
    assert_eq!(allocs.len(), 1);
    assert_eq!(allocs[0].assignment, Assignment::Fungible(AMOUNT));

    let amounts = vec![AMOUNT, AMOUNT * 2, AMOUNT * 3];
    let multi = w
        .issue_asset_cfa("MULTI".to_string(), None, 0, amounts, None)
        .unwrap();
    assert_eq!(multi.issued_supply, AMOUNT * 6);
    assert!(multi.media.is_none());
    let outpoints: HashSet<_> = outpoints_of(&mut w, &multi.asset_id)
        .await
        .into_iter()
        .collect();
    assert_eq!(outpoints.len(), 3);

    let uda = w
        .issue_asset_uda("UDA".to_string(), "U".to_string(), None, 0, None, vec![])
        .unwrap();
    let ids: HashSet<String> = stock_ids(&w).iter().map(|c| c.to_string()).collect();
    for id in before.iter().map(|c| c.to_string()).chain([
        nia_id,
        asset.asset_id,
        multi.asset_id,
        uda.asset_id,
    ]) {
        assert!(ids.contains(&id), "{id} missing from stock");
    }
}

// a pending NIA send lowers the spendable CFA on the same outpoint
#[wasm_bindgen_test]
async fn cfa_balance_on_shared_outpoint() {
    let schemas = vec![AssetSchema::Nia, AssetSchema::Cfa];
    let (mut w, on) = funded_wallet(wallet_data(schemas), 3).await;
    let (mut rcv, rcv_on) = funded_wallet(wallet_data(vec![AssetSchema::Nia]), 1).await;
    let nia_id = issue(&w, vec![AMOUNT; 3]);
    let cfa = w
        .issue_asset_cfa("NAME".to_string(), None, 0, vec![AMOUNT; 3], None)
        .unwrap();
    send(
        &mut w,
        &on,
        &mut rcv,
        &rcv_on,
        &nia_id,
        Assignment::Fungible(66),
    )
    .await;
    let bal = |w: &Wallet, id: &str| {
        let b = w.get_asset_balance(id.to_string()).unwrap();
        (b.settled, b.future, b.spendable)
    };
    assert_eq!(bal(&w, &nia_id), (AMOUNT * 3, AMOUNT * 3 - 66, AMOUNT * 2));
    assert_eq!(bal(&w, &cfa.asset_id), (AMOUNT * 3, AMOUNT * 3, AMOUNT * 2));
}

#[wasm_bindgen_test]
async fn issue_cfa_fail() {
    let schemas = vec![AssetSchema::Nia, AssetSchema::Cfa];
    let (w, _on) = funded_wallet(wallet_data(schemas), 1).await;
    let cfa = |name: &str, details: Option<&str>, amounts: Vec<u64>, media: Option<Vec<u8>>| {
        let name = name.to_string();
        let details = details.map(str::to_string);
        move |w: &Wallet| w.issue_asset_cfa(name, details, 0, amounts, media)
    };
    let (nia_wd, nia_keys) = wallet_data(vec![AssetSchema::Nia]);
    let nia_only = Wallet::new(nia_wd, nia_keys).await.unwrap();
    assert_unchanged(&nia_only, cfa("N", None, vec![AMOUNT], None), |e| {
        matches!(
            e,
            Error::UnsupportedSchema {
                asset_schema: AssetSchema::Cfa
            }
        )
    });
    assert_unchanged(&w, cfa("N", None, vec![], None), |e| {
        matches!(e, Error::NoIssuanceAmounts)
    });
    assert_unchanged(&w, cfa("N", None, vec![1, 0, 2], None), |e| {
        matches!(e, Error::InvalidAmountZero)
    });
    assert_unchanged(&w, cfa("N", None, vec![u64::MAX, 1], None), |e| {
        matches!(e, Error::TooHighIssuanceAmounts)
    });
    assert_unchanged(&w, cfa("", None, vec![AMOUNT], None), |e| {
        matches!(e, Error::InvalidName { .. })
    });
    let long = "a".repeat(257);
    assert_unchanged(&w, cfa(&long, None, vec![AMOUNT], None), |e| {
        matches!(e, Error::InvalidName { .. })
    });
    assert_unchanged(&w, cfa("N", Some(""), vec![AMOUNT], None), |e| {
        matches!(e, Error::InvalidDetails { .. })
    });
    assert_unchanged(
        &w,
        cfa("N", None, vec![AMOUNT], Some(vec![])),
        |e| matches!(e, Error::EmptyFile { file_path } if file_path == "media"),
    );
    assert_unchanged(&w, cfa("N", None, vec![AMOUNT, AMOUNT], None), |e| {
        matches!(e, Error::InsufficientAllocationSlots)
    });
}

// a failed issuance keeps the media it read, in the stored snapshot too
#[wasm_bindgen_test]
async fn cfa_failure_keeps_blob_after_reopen() {
    let (wd, keys) = wallet_data(vec![AssetSchema::Nia, AssetSchema::Cfa]);
    let w = Wallet::new(wd.clone(), keys.clone()).await.unwrap();
    w.flush().await.unwrap();
    let png = digest(PNG);
    assert_unchanged(
        &w,
        |w| w.issue_asset_cfa("N".to_string(), None, 19, vec![AMOUNT], Some(PNG.to_vec())),
        |e| matches!(e, Error::InvalidPrecision { .. }),
    );
    assert!(w.media.borrow().contains_key(&png));
    assert!(stored_media(&w, &png).await);
    drop(w);
    let w = Wallet::new(wd, keys).await.unwrap();
    assert!(w.media.borrow().contains_key(&png));
    // the kept blob satisfies an import with no media
    w.import_contract(ISSUANCE_CFA, vec![]).unwrap();
    let id = rgbstd::containers::Contract::load(ISSUANCE_CFA)
        .unwrap()
        .contract_id()
        .to_string();
    assert_eq!(media_digests(&w, &id), HashSet::from([png]));
}

#[wasm_bindgen_test]
async fn issue_uda_success() {
    let schemas = vec![AssetSchema::Nia, AssetSchema::Uda, AssetSchema::Cfa];
    let (mut w, on) = funded_wallet(wallet_data(schemas), 1).await;

    let t0 = last_operation(&w);
    let bare = w
        .issue_asset_uda(
            "TICKER".to_string(),
            "NAME".to_string(),
            Some("DETAILS".to_string()),
            0,
            None,
            vec![],
        )
        .unwrap();
    assert!(last_operation(&w) > t0);
    assert_eq!(bare.ticker, "TICKER");
    assert_eq!(bare.details.as_deref(), Some("DETAILS"));
    assert!(bare.media.is_none());
    let listed = w.list_assets(vec![AssetSchema::Uda]).unwrap().uda.unwrap();
    assert_eq!(listed, vec![bare.clone()]);
    assert_eq!(
        bare.token,
        Some(TokenLight {
            index: 0,
            ..Default::default()
        })
    );

    let metadata = w.get_asset_metadata(bare.asset_id.clone()).unwrap();
    assert_eq!(metadata.asset_schema, AssetSchema::Uda);
    assert_eq!(metadata.initial_supply, 1);
    assert_eq!(metadata.name, "NAME");
    assert_eq!(metadata.precision, 0);
    assert_eq!(metadata.ticker.as_deref(), Some("TICKER"));
    assert_eq!(metadata.details.as_deref(), Some("DETAILS"));
    let meta_token = metadata.token.unwrap();
    assert_eq!(meta_token.index, 0);
    assert!(meta_token.media.is_none() && meta_token.attachments.is_empty());
    assert!(meta_token.embedded_media.is_none() && meta_token.reserves.is_none());

    blind_rcv(
        &mut w,
        &on,
        None,
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap();
    let b = w.get_asset_balance(bare.asset_id.clone()).unwrap();
    assert_eq!((b.settled, b.future, b.spendable), (1, 1, 0));

    let with_media = w
        .issue_asset_uda(
            "TICKER".to_string(),
            "NAME".to_string(),
            None,
            0,
            Some(PNG.to_vec()),
            vec![],
        )
        .unwrap();
    let token = with_media.token.unwrap();
    let media = token.media.unwrap();
    assert_eq!(media.digest, digest(PNG));
    assert_eq!(media.mime, "image/png");
    assert!(token.attachments.is_empty());
    let meta_token = w
        .get_asset_metadata(with_media.asset_id.clone())
        .unwrap()
        .token
        .unwrap();
    assert_eq!(meta_token.media, Some(media));
    assert!(meta_token.attachments.is_empty());

    let mut files: Vec<Vec<u8>> = (0..20u8).map(|i| vec![b'a', i]).collect();
    files[3] = files[0].clone();
    let full = w
        .issue_asset_uda(
            "TICKER".to_string(),
            "NAME".to_string(),
            None,
            0,
            None,
            files.clone(),
        )
        .unwrap();
    let attachments = full.token.unwrap().attachments;
    let meta_token = w
        .get_asset_metadata(full.asset_id.clone())
        .unwrap()
        .token
        .unwrap();
    assert_eq!(meta_token.attachments, attachments);
    assert_eq!(attachments.len(), files.len());
    for (id, file) in files.iter().enumerate() {
        assert_eq!(attachments[&(id as u8)].digest, digest(file));
    }

    let cid = rgbstd::ContractId::from_str(&bare.asset_id).unwrap();
    let allocations: Vec<rgbstd::Allocation> = w
        .rgb_runtime()
        .unwrap()
        .contract_wrapper::<schemata::UniqueDigitalAsset>(cid)
        .unwrap()
        .allocations(rgbstd::contract::FilterIncludeAll)
        .map(|a| rgbstd::Allocation::from(a.unwrap().state))
        .collect();
    assert_eq!(allocations.len(), 1);
    assert_eq!(u32::from(allocations[0].token_index()), 0);
    assert_eq!(allocations[0].fraction().to_inner(), 1);
}

#[wasm_bindgen_test]
async fn issue_uda_fail() {
    let (w, _on) = funded_wallet(wallet_data(vec![AssetSchema::Nia, AssetSchema::Uda]), 1).await;
    let max = w.max_allocations_per_utxo();
    let uda = |ticker: &str,
               name: &str,
               details: Option<&str>,
               precision: u8,
               media: Option<Vec<u8>>,
               attachments: Vec<Vec<u8>>| {
        let (ticker, name) = (ticker.to_string(), name.to_string());
        let details = details.map(str::to_string);
        move |w: &Wallet| w.issue_asset_uda(ticker, name, details, precision, media, attachments)
    };
    let (nia_wd, nia_keys) = wallet_data(vec![AssetSchema::Nia]);
    let nia_only = Wallet::new(nia_wd, nia_keys).await.unwrap();
    let too_many = vec![vec![1u8]; 21];
    assert_unchanged(
        &nia_only,
        uda("T", "N", None, 0, None, too_many.clone()),
        |e| {
            matches!(
                e,
                Error::UnsupportedSchema {
                    asset_schema: AssetSchema::Uda
                }
            )
        },
    );
    assert_unchanged(&w, uda("bad", "", Some(""), 19, None, too_many), |e| {
        matches!(e, Error::InvalidAttachments { .. })
    });
    assert_unchanged(&w, uda("bad", "N", Some(""), 0, None, vec![]), |e| {
        matches!(e, Error::InvalidDetails { .. })
    });
    for ticker in ["", "TICKERTOOLONG", "bad"] {
        assert_unchanged(&w, uda(ticker, "N", None, 0, None, vec![]), |e| {
            matches!(e, Error::InvalidTicker { .. })
        });
    }
    assert_unchanged(&w, uda("T", "", None, 0, None, vec![]), |e| {
        matches!(e, Error::InvalidName { .. })
    });
    assert_unchanged(&w, uda("T", "N", None, 19, None, vec![]), |e| {
        matches!(e, Error::InvalidPrecision { .. })
    });
    assert_unchanged(
        &w,
        uda("T", "N", None, 0, Some(vec![]), vec![]),
        |e| matches!(e, Error::EmptyFile { file_path } if file_path == "media"),
    );
    let txt = b"attachment one".to_vec();
    let files = vec![PNG.to_vec(), txt.clone(), vec![]];
    assert_unchanged(
        &w,
        uda("T", "N", None, 0, None, files),
        |e| matches!(e, Error::EmptyFile { file_path } if file_path == "attachments[2]"),
    );
    for bytes in [PNG, &txt[..]] {
        assert!(w.media.borrow().contains_key(&digest(bytes)));
        assert!(stored_media(&w, &digest(bytes)).await);
    }

    for _ in 0..max {
        w.issue_asset_uda("T".to_string(), "N".to_string(), None, 0, None, vec![])
            .unwrap();
    }
    assert_unchanged(&w, uda("T", "N", None, 0, Some(vec![]), vec![]), |e| {
        matches!(e, Error::InsufficientAllocationSlots)
    });
}

// Fixtures come from rgb-lib issue_asset_uda and issue_asset_cfa at 5006b038.
const UDA_CONTRACT: &[u8] = include_bytes!("../../tests/fixtures/uda_cfa/uda_index7.rgbc");
const CFA_CONTRACT: &[u8] = include_bytes!("../../tests/fixtures/uda_cfa/cfa_media.rgbc");
const ATT_TXT: &[u8] = include_bytes!("../../tests/fixtures/uda_cfa/att.txt");

#[wasm_bindgen_test]
async fn queries_on_rgb_lib_contracts() {
    let (wd, keys) = wallet_data(vec![AssetSchema::Nia, AssetSchema::Uda, AssetSchema::Cfa]);
    let w = Wallet::new(wd, keys).await.unwrap();
    w.import_contract(UDA_CONTRACT, vec![PNG.to_vec(), ATT_TXT.to_vec()])
        .unwrap();
    w.import_contract(CFA_CONTRACT, vec![PNG.to_vec()]).unwrap();
    let contract_id = |bytes| {
        rgbstd::containers::Contract::load(bytes)
            .unwrap()
            .contract_id()
            .to_string()
    };
    let (uda_id, cfa_id) = (contract_id(UDA_CONTRACT), contract_id(CFA_CONTRACT));
    let (png, txt) = (digest(PNG), digest(ATT_TXT));

    let assets = w.list_assets(vec![AssetSchema::Uda]).unwrap();
    assert!(assets.nia.is_none() && assets.cfa.is_none());
    assert!(assets.ifa.is_none() && assets.bfa.is_none());
    let udas = assets.uda.unwrap();
    assert_eq!(udas.len(), 1);
    assert_eq!(udas[0].asset_id, uda_id);
    let light = udas[0].token.clone().unwrap();
    assert_eq!(light.index, 7);
    assert!(light.embedded_media && light.reserves);
    assert_eq!(light.media.unwrap().digest, png);
    assert_eq!(light.attachments.len(), 2);
    assert_eq!(light.attachments[&0].digest, png);
    assert_eq!(light.attachments[&1].digest, txt);
    assert_eq!(light.attachments[&1].mime, "text/plain");

    let assets = w.list_assets(vec![AssetSchema::Cfa]).unwrap();
    assert!(assets.uda.is_none() && assets.nia.is_none());
    let cfas = assets.cfa.unwrap();
    assert_eq!(cfas.len(), 1);
    assert_eq!(cfas[0].asset_id, cfa_id);
    assert_eq!(cfas[0].issued_supply, AMOUNT * 2);
    assert_eq!(cfas[0].media.as_ref().unwrap().digest, png);
    let all = w.list_assets(vec![]).unwrap();
    assert!(all.nia.is_some() && all.ifa.is_some() && all.bfa.is_some());
    assert_eq!(all.uda.unwrap().len(), 1);
    assert_eq!(all.cfa.unwrap().len(), 1);

    let token = w.get_asset_metadata(uda_id.clone()).unwrap().token.unwrap();
    assert_eq!(token.index, 7);
    assert_eq!(
        token.embedded_media,
        Some(EmbeddedMedia {
            mime: "text/plain".to_string(),
            data: vec![1, 3, 9],
        })
    );
    let reserves = token.reserves.unwrap();
    assert_eq!(reserves.proof, vec![2, 4, 6, 10]);
    assert_eq!(
        reserves.utxo,
        Outpoint {
            txid: "e5a3e577309df31bd606f48049049d2e1e02b048206ba232944fcc053a176ccb".to_string(),
            vout: 0,
        }
    );
    assert!(
        w.get_asset_metadata(cfa_id.clone())
            .unwrap()
            .token
            .is_none()
    );

    assert_eq!(
        media_digests(&w, &uda_id),
        HashSet::from([png.clone(), txt])
    );
    assert_eq!(media_digests(&w, &cfa_id), HashSet::from([png]));
}

// a token with no flag does not read the stock
#[wasm_bindgen_test]
async fn metadata_reads_stock_only_with_flag() {
    let (wd, keys) = wallet_data(vec![AssetSchema::Nia, AssetSchema::Uda]);
    let w = Wallet::new(wd, keys).await.unwrap();
    let data = LocalAssetData {
        name: "NAME".to_string(),
        precision: 0,
        ticker: Some("TICKER".to_string()),
        details: None,
        media_idx: None,
        initial_supply: 1,
        max_supply: None,
        known_circulating_supply: None,
        bridge_location: None,
        reject_list: None,
        linked_from_contract: None,
        token: Some(Token {
            index: 3,
            ..Default::default()
        }),
    };
    w.add_asset_to_db(ASSET_ID.to_string(), &AssetSchema::Uda, None, 0, data)
        .unwrap();
    let token = w
        .get_asset_metadata(ASSET_ID.to_string())
        .unwrap()
        .token
        .unwrap();
    assert_eq!(token.index, 3);
    assert!(token.embedded_media.is_none() && token.reserves.is_none());
}

// Fixtures come from rgb-lib at 5006b038.
const ISSUANCE_UDA: &[u8] = include_bytes!("../../tests/fixtures/inspection/issuance_uda.rgbc");
const ISSUANCE_CFA: &[u8] = include_bytes!("../../tests/fixtures/inspection/issuance_cfa.rgbc");
const TRANSFER_UDA: &[u8] = include_bytes!("../../tests/fixtures/inspection/transfer_uda.rgbc");
const TRANSFER_CFA: &[u8] = include_bytes!("../../tests/fixtures/inspection/transfer_cfa.rgbc");
const FASCIA_UDA_CONTRACT: &[u8] =
    include_bytes!("../../tests/fixtures/inspection/fascia_uda_contract.rgbc");
const FASCIA_CFA_CONTRACT: &[u8] =
    include_bytes!("../../tests/fixtures/inspection/fascia_cfa_contract.rgbc");
const FASCIA_UDA_PSBT: &str = include_str!("../../tests/fixtures/inspection/fascia_uda.psbt");
const FASCIA_UDA: &[u8] = include_bytes!("../../tests/fixtures/inspection/fascia_uda.fascia");
const FASCIA_CFA_PSBT: &str = include_str!("../../tests/fixtures/inspection/fascia_cfa.psbt");
const FASCIA_CFA: &[u8] = include_bytes!("../../tests/fixtures/inspection/fascia_cfa.fascia");
// the rgb-lib wallet that made the fascia fixtures
const FASCIA_MNEMONIC: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

#[wasm_bindgen_test]
async fn export_import_uda_cfa() {
    let a = offline_issuer(AssetSchema::VALUES.to_vec()).await;
    let uda = a
        .issue_asset_uda(
            "TICKER".to_string(),
            "NAME".to_string(),
            None,
            0,
            Some(ATT_TXT.to_vec()),
            vec![PNG.to_vec(), ATT_TXT.to_vec()],
        )
        .unwrap()
        .asset_id;
    let cfa = a
        .issue_asset_cfa(
            "NAME".to_string(),
            None,
            0,
            vec![AMOUNT],
            Some(PNG.to_vec()),
        )
        .unwrap()
        .asset_id;
    let exported = a.export_contract(uda.clone()).unwrap();
    assert_eq!(exported.media.len(), 2);
    assert_eq!(
        exported
            .media
            .iter()
            .map(|m| digest(m))
            .collect::<HashSet<_>>(),
        HashSet::from([digest(PNG), digest(ATT_TXT)])
    );

    // a missing token media fails and changes nothing
    let (wd, keys) = wallet_data(AssetSchema::VALUES.to_vec());
    let c = Wallet::new(wd, keys).await.unwrap();
    for media in [vec![], vec![ATT_TXT.to_vec()]] {
        let before = state(&c);
        let res = c.import_contract(&exported.contract, media);
        assert!(
            matches!(res, Err(Error::InvalidAttachments { .. })),
            "{res:?}"
        );
        assert_eq!(state(&c), before);
    }

    // surplus media is ignored
    let b = c;
    for id in [&cfa, &uda] {
        let exported = a.export_contract(id.clone()).unwrap();
        let mut media = exported.media.clone();
        media.push(b"surplus".to_vec());
        b.import_contract(&exported.contract, media).unwrap();
        if id == &cfa {
            assert_eq!(exported.media, vec![PNG.to_vec()]);
            assert_eq!(
                *b.media.borrow(),
                HashMap::from([(digest(PNG), PNG.to_vec())])
            );
        }
        // the media paths differ: each wallet has its own media dir
        let without_token = |w: &Wallet| {
            let mut m = w.get_asset_metadata(id.to_string()).unwrap();
            m.token = None;
            m
        };
        assert_eq!(without_token(&b), without_token(&a));
    }
    let token = |w: &Wallet| w.get_asset_metadata(uda.clone()).unwrap().token.unwrap();
    let (ta, tb) = (token(&a), token(&b));
    let (ma, mb) = (ta.media.unwrap(), tb.media.unwrap());
    assert_eq!((&mb.digest, &mb.mime), (&ma.digest, &ma.mime));
    assert_eq!(mb.mime, "text/plain");
    assert_eq!(tb.attachments.len(), 2);
    for id in [0, 1] {
        assert_eq!(tb.attachments[&id].digest, ta.attachments[&id].digest);
        assert_eq!(tb.attachments[&id].mime, ta.attachments[&id].mime);
    }
    assert_eq!(tb.attachments[&0].mime, "image/png");
    let stored = b.media.borrow();
    assert_eq!(stored.get(&digest(PNG)).unwrap(), PNG);
    assert_eq!(stored.get(&digest(ATT_TXT)).unwrap(), ATT_TXT);
    assert!(!stored.contains_key(&digest(b"surplus")));
    drop(stored);

    // an issuance consignment does not need the media
    a.media.borrow_mut().remove(&digest(ATT_TXT));
    assert!(matches!(
        a.export_contract(uda.clone()),
        Err(Error::IO { .. })
    ));
    let idx = a
        .list_transfers(AssetFilter::Id(uda.clone()), TransferScope::All)
        .unwrap()
        .into_iter()
        .find(|t| t.kind == TransferKind::Issuance)
        .unwrap()
        .idx;
    assert_eq!(
        a.get_consignment(idx).unwrap(),
        Some(a.export_contract_bytes(uda).unwrap())
    );
}

#[wasm_bindgen_test]
async fn inspect_fascia_uda_cfa_with_wallet() {
    let keys = restore_keys(
        BitcoinNetwork::Regtest,
        FASCIA_MNEMONIC.to_string(),
        WitnessVersion::Taproot,
    )
    .unwrap();
    let (wd, _) = wallet_data(AssetSchema::VALUES.to_vec());
    let w = Wallet::new(wd, SinglesigKeys::from_keys(&keys, None))
        .await
        .unwrap();
    for (contract, psbt, fascia, schema, assignment) in [
        (
            FASCIA_UDA_CONTRACT,
            FASCIA_UDA_PSBT,
            FASCIA_UDA,
            AssetSchema::Uda,
            Assignment::NonFungible,
        ),
        (
            FASCIA_CFA_CONTRACT,
            FASCIA_CFA_PSBT,
            FASCIA_CFA,
            AssetSchema::Cfa,
            Assignment::Fungible(66),
        ),
    ] {
        w.import_contract(contract, vec![]).unwrap();
        let id = rgbstd::containers::Contract::load(contract)
            .unwrap()
            .contract_id()
            .to_string();
        let psbt = psbt.trim().to_string();
        let mine = w
            .inspect_fascia(psbt.clone(), fascia, None, u64::MAX, u32::MAX)
            .unwrap();
        let bare = crate::no_wallet::inspect_fascia(
            psbt,
            fascia,
            None,
            u64::MAX,
            u32::MAX,
            BitcoinNetwork::Regtest,
            Some(HashMap::from([(id.clone(), schema)])),
        )
        .unwrap();
        assert_eq!(mine.txid, bare.txid);
        let summary = |inspection: &crate::no_wallet::RgbInspection| {
            assert_eq!(inspection.operations.len(), 1);
            let op = &inspection.operations[0];
            assert_eq!(op.asset_id, id);
            assert_eq!(op.checked_schema, Some(schema));
            assert_eq!(op.transitions.len(), 1);
            let t = &op.transitions[0];
            assert_eq!(t.r#type, TypeOfTransition::Transfer);
            let outputs: Vec<_> = t.outputs.iter().map(|o| o.assignment.clone()).collect();
            assert!(outputs.contains(&assignment));
            (t.opid.clone(), outputs)
        };
        assert_eq!(summary(&mine), summary(&bare));
    }
}

// a receiver learns the asset from a transfer, without the media bytes
#[wasm_bindgen_test]
async fn save_new_asset_uda_cfa() {
    let (r, online) = online_wallet(AssetSchema::VALUES.to_vec()).await;
    for (transfer, issuance, schema) in [
        (TRANSFER_UDA, ISSUANCE_UDA, AssetSchema::Uda),
        (TRANSFER_CFA, ISSUANCE_CFA, AssetSchema::Cfa),
    ] {
        let consignment = crate::RgbTransfer::load(transfer).unwrap();
        let id = consignment.contract_id().to_string();
        let txid = consignment
            .bundled_witnesses()
            .next()
            .unwrap()
            .witness_id()
            .to_string();
        r.save_new_asset(online, consignment, txid).await.unwrap();
        let meta = r.get_asset_metadata(id.clone()).unwrap();
        assert_eq!(meta.asset_schema, schema);
        assert_eq!(meta.name, "asset name");
        assert_eq!(meta.precision, 7);
        assert_eq!(
            meta.details.as_deref(),
            Some("details with ℧nicode characters")
        );
        assert_eq!(r.export_contract_bytes(id.clone()).unwrap(), issuance);
        if schema == AssetSchema::Uda {
            assert_eq!(meta.ticker.as_deref(), Some("TICKER"));
            assert_eq!(meta.initial_supply, 1);
            let token = meta.token.unwrap();
            assert_eq!(token.index, 0);
            assert_eq!(token.media.as_ref().unwrap().digest, digest(ATT_TXT));
            assert_eq!(token.media.unwrap().mime, "text/plain");
            assert_eq!(token.attachments[&0].digest, digest(PNG));
            assert_eq!(token.attachments[&1].digest, digest(ATT_TXT));
        } else {
            assert_eq!(meta.ticker, None);
            assert_eq!(meta.initial_supply, AMOUNT);
            assert!(meta.token.is_none());
            let media: Vec<_> = r
                .list_asset_media(id.clone())
                .unwrap()
                .into_iter()
                .map(|m| (m.digest, m.mime))
                .collect();
            assert_eq!(media, vec![(digest(PNG), "image/png".to_string())]);
        }
        let res = r.export_contract(id.clone());
        assert!(matches!(res, Err(Error::IO { .. })), "{res:?}");
        assert!(!r.media.borrow().contains_key(&digest(ATT_TXT)));
        assert!(!r.media.borrow().contains_key(&digest(PNG)));
    }
}

const TICKER: &str = "TICKER";
const NAME: &str = "asset name";
const DETAILS: &str = "details with ℧nicode characters";
const FAKE_OUTPOINT: &str = "e5a3e577309df31bd606f48049049d2e1e02b048206ba232944fcc053a176ccb:0";

fn uda_cfa_data() -> (crate::wallet::WalletData, SinglesigKeys) {
    wallet_data(vec![AssetSchema::Nia, AssetSchema::Uda, AssetSchema::Cfa])
}

/// The transfer of the wallet that `txid` pays.
fn transfer_by(w: &Wallet, txid: &str) -> crate::wallet::Transfer {
    w.list_transfers(AssetFilter::AnyOrNone, TransferScope::All)
        .unwrap()
        .into_iter()
        .find(|t| t.txid.as_deref() == Some(txid))
        .unwrap()
}

fn balance(settled: u64, future: u64, spendable: u64) -> crate::wallet::Balance {
    crate::wallet::Balance {
        settled,
        future,
        spendable,
    }
}

#[wasm_bindgen_test]
async fn invoice_uda_cfa() {
    use crate::ReceiveAmountPolicy::{self, *};
    let mut w = offline_issuer(vec![AssetSchema::Nia, AssetSchema::Uda, AssetSchema::Cfa]).await;
    let uda = w
        .issue_asset_uda(s("UDA"), s("Uda"), None, 0, None, vec![])
        .unwrap()
        .asset_id;
    let cfa = w
        .issue_asset_cfa(s("Cfa"), None, 0, vec![100], None)
        .unwrap()
        .asset_id;
    let exp = default_rcv_expiration();
    // out of band, so no wallet goes online
    let rcv = async |w: &mut Wallet,
                     asset_id: &str,
                     assignment: Assignment,
                     policy: ReceiveAmountPolicy,
                     quota: Option<u32>| {
        w.blind_receive(
            None,
            Some(asset_id.to_string()),
            assignment,
            policy,
            exp,
            vec![],
            1,
            None,
            quota,
        )
        .await
    };

    let mut uda_recipient_id = None;
    for (asset_id, expected) in [
        (&uda, Assignment::NonFungible),
        (&cfa, Assignment::Fungible(0)),
    ] {
        let data = rcv(&mut w, asset_id, Assignment::Any, Whatever, None)
            .await
            .unwrap();
        let invoice = crate::wallet::Invoice::new(data.invoice.clone())
            .unwrap()
            .invoice_data();
        assert_eq!(invoice.assignment, expected);
        assert_eq!(invoice.assignment_name.as_deref(), Some("assetOwner"));
        let decoded = crate::RgbInvoice::from_str(&data.invoice).unwrap();
        assert!(decoded.assignment_state.is_none());
        uda_recipient_id.get_or_insert(data.recipient_id);
    }
    let res = rcv(&mut w, &cfa, Assignment::NonFungible, Whatever, None).await;
    assert!(matches!(res, Err(Error::InvalidAssignment)), "{res:?}");
    for policy in [Exact, AtLeast] {
        let res = rcv(&mut w, &uda, Assignment::NonFungible, policy, None).await;
        assert!(matches!(res, Err(Error::NoReceiveAmount)), "{res:?}");
    }

    // an invoice with a data state
    let sid = SchemaId::from(AssetSchema::Uda);
    let invoice =
        crate::wallet::Invoice::new(format!("rgb:~/{sid:-#}/1@0/{}", uda_recipient_id.unwrap()))
            .unwrap();
    assert_eq!(invoice.invoice_data().assignment, Assignment::NonFungible);

    for asset_id in [&uda, &cfa] {
        let res = rcv(&mut w, asset_id, Assignment::Any, Whatever, Some(2)).await;
        assert!(matches!(res, Err(Error::InvalidQuota { .. })), "{res:?}");
        let address = w.get_address().unwrap();
        let res = w
            .witness_receive(
                None,
                Some(asset_id.clone()),
                Assignment::Any,
                Whatever,
                exp,
                vec![],
                1,
                None,
                Some(1),
                Some(address),
            )
            .await;
        assert!(
            matches!(res, Err(Error::UnsupportedAddressReuse { .. })),
            "{res:?}"
        );
    }
}

// rgb-lib send_received_uda_success and receive_uda_with_preview_and_reserves
#[wasm_bindgen_test]
async fn send_received_uda_success() {
    use crate::{
        Details, MediaType, Name, RgbEmbeddedMedia, RgbProofOfReserves, Ticker, TokenData,
        TokenIndex,
    };
    use amplify::confinement::Confined;
    let _reset = super::test_send::ResetMocks;
    let (mut a, a_on) = funded_wallet(uda_cfa_data(), 3).await;
    let (mut b, b_on) = funded_wallet(uda_cfa_data(), 3).await;
    let (mut c, c_on) = funded_wallet(uda_cfa_data(), 3).await;
    // the primary media and the attachments go through the issuer's media store
    let (media_att, _) = a.file_details(TEXT, "media").unwrap();
    let (png_att, _) = a.file_details(PNG, "attachments[0]").unwrap();
    let (text_att, _) = a.file_details(TEXT, "attachments[1]").unwrap();
    super::offline::MOCK_TOKEN_DATA.set(Some(TokenData {
        index: TokenIndex::from_inner(7),
        ticker: Some(Ticker::from(TICKER)),
        name: Some(Name::from(NAME)),
        details: Some(Details::from(DETAILS)),
        preview: Some(RgbEmbeddedMedia {
            ty: MediaType::with("text/plain"),
            data: Confined::try_from(vec![1, 3, 9]).unwrap(),
        }),
        media: Some(media_att),
        attachments: Confined::try_from(std::collections::BTreeMap::from([
            (0, png_att),
            (1, text_att),
        ]))
        .unwrap(),
        reserves: Some(RgbProofOfReserves {
            utxo: rgbstd::Outpoint::from_str(FAKE_OUTPOINT).unwrap(),
            proof: Confined::try_from(vec![2, 4, 6, 10]).unwrap(),
        }),
    }));
    let uda = a
        .issue_asset_uda(s(TICKER), s(NAME), Some(s(DETAILS)), 0, None, vec![])
        .unwrap()
        .asset_id;
    assert!(
        a.database
            .get_asset(uda.clone())
            .unwrap()
            .unwrap()
            .media_idx
            .is_none()
    );

    let txid = send(&mut a, &a_on, &mut b, &b_on, &uda, Assignment::NonFungible).await;
    settle_both(&mut a, &a_on, &mut b, &b_on).await;
    let (sent, received) = (transfer_by(&a, &txid), transfer_by(&b, &txid));
    assert_eq!(sent.assignments, vec![]);
    assert_eq!(received.assignments, vec![Assignment::NonFungible]);
    assert_eq!(sent.status, TransferStatus::Settled);
    assert_eq!(received.status, TransferStatus::Settled);

    // a witness receive with no asset
    let rcv = super::test_bfa::utils::witness_rcv(
        &mut c,
        &c_on,
        None,
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
    )
    .await
    .unwrap();
    let r = crate::wallet::Recipient {
        assignment: Assignment::NonFungible,
        ..recipient(&rcv.recipient_id, 1, Some(1000), PROXY_URL)
    };
    let txid = super::test_bfa::send_recipients(&mut b, &b_on, &uda, vec![r]).await;
    settle_both(&mut b, &b_on, &mut c, &c_on).await;
    let (sent, received) = (transfer_by(&b, &txid), transfer_by(&c, &txid));
    assert_eq!(sent.assignments, vec![]);
    assert_eq!(received.assignments, vec![Assignment::NonFungible]);
    assert_eq!(sent.status, TransferStatus::Settled);
    assert_eq!(received.status, TransferStatus::Settled);

    let assets = c.list_assets(vec![AssetSchema::Uda]).unwrap().uda.unwrap();
    assert_eq!(assets.len(), 1);
    let asset = &assets[0];
    assert_eq!(asset.asset_id, uda);
    assert_eq!(asset.name, NAME);
    assert_eq!(asset.details.as_deref(), Some(DETAILS));
    assert_eq!(asset.precision, 0);
    assert_eq!(asset.balance, balance(1, 1, 1));
    let token = asset.token.as_ref().unwrap();
    assert_eq!(token.index, 7);
    assert_eq!(token.ticker.as_deref(), Some(TICKER));
    assert_eq!(token.name.as_deref(), Some(NAME));
    assert_eq!(token.details.as_deref(), Some(DETAILS));
    assert!(token.embedded_media);
    assert!(token.reserves);
    assert!(
        c.database
            .get_asset(uda.clone())
            .unwrap()
            .unwrap()
            .media_idx
            .is_none()
    );
    let received = |media: &Media, mime: &str, bytes: &[u8]| {
        assert_eq!(media.mime, mime);
        assert_eq!(media.digest, digest(bytes));
        assert_eq!(c.media.borrow().get(&media.digest).unwrap(), bytes);
    };
    received(token.media.as_ref().unwrap(), "text/plain", TEXT);
    assert_eq!(token.attachments.len(), 2);
    received(&token.attachments[&0], "image/png", PNG);
    received(&token.attachments[&1], "text/plain", TEXT);

    let meta = c.get_asset_metadata(uda.clone()).unwrap();
    assert_eq!(meta.asset_schema, AssetSchema::Uda);
    assert_eq!(meta.initial_supply, 1);
    assert_eq!(meta.ticker.as_deref(), Some(TICKER));
    let token = meta.token.unwrap();
    let preview = token.embedded_media.unwrap();
    assert_eq!(preview.mime, "text/plain");
    assert_eq!(preview.data, vec![1, 3, 9]);
    let reserves = token.reserves.unwrap();
    assert_eq!(reserves.utxo.to_string(), FAKE_OUTPOINT);
    assert_eq!(reserves.proof, vec![2, 4, 6, 10]);
    let cid = rgbstd::ContractId::from_str(&uda).unwrap();
    let allocations: Vec<rgbstd::Allocation> = c
        .rgb_runtime()
        .unwrap()
        .contract_wrapper::<schemata::UniqueDigitalAsset>(cid)
        .unwrap()
        .allocations(rgbstd::contract::FilterIncludeAll)
        .map(|a| rgbstd::Allocation::from(a.unwrap().state))
        .collect();
    assert!(!allocations.is_empty());
    for allocation in allocations {
        assert_eq!(u32::from(allocation.token_index()), 7);
        assert_eq!(allocation.fraction().to_inner(), 1);
    }

    // the send back
    send(&mut c, &c_on, &mut a, &a_on, &uda, Assignment::NonFungible).await;
    settle_both(&mut c, &c_on, &mut a, &a_on).await;
    assert_eq!(a.get_asset_balance(uda.clone()).unwrap(), balance(1, 1, 1));
    assert_eq!(c.get_asset_balance(uda).unwrap(), balance(0, 0, 0));
}

/// The only CFA allocation on the change UTXOs of a send.
async fn cfa_change(w: &mut Wallet, asset_id: &str, change_utxos: &[Outpoint]) -> Assignment {
    let allocations: Vec<_> = w
        .list_unspents(None, true, true)
        .await
        .unwrap()
        .into_iter()
        .filter(|u| change_utxos.contains(&u.utxo.outpoint))
        .flat_map(|u| u.rgb_allocations)
        .filter(|a| a.asset_id.as_deref() == Some(asset_id))
        .collect();
    assert_eq!(allocations.len(), 1);
    allocations[0].assignment.clone()
}

// rgb-lib send_received_cfa_success
#[wasm_bindgen_test]
async fn send_received_cfa_success() {
    let (mut a, a_on) = funded_wallet(uda_cfa_data(), 3).await;
    let (mut b, b_on) = funded_wallet(uda_cfa_data(), 3).await;
    let (mut c, c_on) = funded_wallet(uda_cfa_data(), 3).await;
    let cfa = a
        .issue_asset_cfa(s(NAME), Some(s(DETAILS)), 0, vec![600], Some(TEXT.to_vec()))
        .unwrap()
        .asset_id;

    let txid = send(&mut a, &a_on, &mut b, &b_on, &cfa, Assignment::Fungible(66)).await;
    settle_both(&mut a, &a_on, &mut b, &b_on).await;
    let (sent, received) = (transfer_by(&a, &txid), transfer_by(&b, &txid));
    assert_eq!(sent.assignments, vec![Assignment::Fungible(534)]);
    assert_eq!(received.assignments, vec![Assignment::Fungible(66)]);
    assert_eq!(sent.status, TransferStatus::Settled);
    assert_eq!(received.status, TransferStatus::Settled);
    assert!(!sent.change_utxos.is_empty());
    assert_eq!(
        cfa_change(&mut a, &cfa, &sent.change_utxos).await,
        Assignment::Fungible(534)
    );

    let txid = send(&mut b, &b_on, &mut c, &c_on, &cfa, Assignment::Fungible(7)).await;
    settle_both(&mut b, &b_on, &mut c, &c_on).await;
    let sent = transfer_by(&b, &txid);
    assert_eq!(sent.assignments, vec![Assignment::Fungible(59)]);
    assert_eq!(
        transfer_by(&c, &txid).assignments,
        vec![Assignment::Fungible(7)]
    );
    assert!(!sent.change_utxos.is_empty());
    assert_eq!(
        cfa_change(&mut b, &cfa, &sent.change_utxos).await,
        Assignment::Fungible(59)
    );
    let assets = c.list_assets(vec![AssetSchema::Cfa]).unwrap().cfa.unwrap();
    assert_eq!(assets.len(), 1);
    assert_eq!(assets[0].asset_id, cfa);
    assert_eq!(assets[0].name, NAME);
    assert_eq!(assets[0].details.as_deref(), Some(DETAILS));
    assert_eq!(assets[0].precision, 0);
    assert_eq!(assets[0].balance, balance(7, 7, 7));
    let media = assets[0].media.as_ref().unwrap();
    assert_eq!(media.mime, "text/plain");
    assert_eq!(media.digest, digest(TEXT));
    assert_eq!(c.media.borrow().get(&media.digest).unwrap(), TEXT);
}

// rgb-lib receive_multiple_different_assets_success
#[wasm_bindgen_test]
async fn send_nia_cfa_one_batch() {
    let (mut a, a_on) = funded_wallet(uda_cfa_data(), 3).await;
    let (mut b, b_on) = funded_wallet(uda_cfa_data(), 3).await;
    let nia = a
        .issue_asset_nia(s(TICKER), s(NAME), 0, vec![AMOUNT])
        .unwrap()
        .asset_id;
    let cfa = a
        .issue_asset_cfa(s("NAME2"), Some(s(DETAILS)), 0, vec![AMOUNT * 2], None)
        .unwrap()
        .asset_id;
    let mut rcv = vec![];
    for _ in 0..2 {
        rcv.push(invoice(&mut b, &b_on, Assignment::Any, &[PROXY_URL]).await);
    }
    let sent = [(&nia, &rcv[0], 66), (&cfa, &rcv[1], 33)];
    let recipient_map = sent
        .iter()
        .map(|(asset_id, id, amount)| {
            (
                asset_id.to_string(),
                vec![recipient(id, *amount, None, PROXY_URL)],
            )
        })
        .collect();
    let psbt = begin_map(&mut a, &a_on, recipient_map, false)
        .await
        .unwrap();
    let signed = a.sign_psbt(psbt, None).unwrap();
    let txid = a.send_end(a_on.clone(), signed).await.unwrap().txid;

    let sender_transfers = |a: &Wallet| -> Vec<crate::wallet::Transfer> {
        a.list_transfers(AssetFilter::AnyOrNone, TransferScope::All)
            .unwrap()
            .into_iter()
            .filter(|t| t.txid.as_deref() == Some(&txid) && t.kind == TransferKind::Send)
            .collect()
    };
    let sends = sender_transfers(&a);
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[0].change_utxos, sends[1].change_utxos);
    assert!(!sends[0].change_utxos.is_empty());
    // the sender's batch and the receiver's two receives are user-driven
    let batch = sends[0].batch_transfer_idx;
    let sent_ats: Vec<_> = a
        .database
        .iter_asset_transfers()
        .unwrap()
        .into_iter()
        .filter(|at| at.batch_transfer_idx == batch)
        .collect();
    let rcv_ats = b.database.iter_asset_transfers().unwrap();
    assert_eq!((sent_ats.len(), rcv_ats.len()), (2, 2));
    assert!(sent_ats.iter().chain(&rcv_ats).all(|at| at.user_driven));
    assert!(rcv_ats.iter().all(|at| at.asset_id.is_none()));

    // no ACK before refresh
    let ack = |w: &Wallet, id: &str, incoming: bool| {
        w.database
            .iter_transfers()
            .unwrap()
            .into_iter()
            .find(|t| t.incoming == incoming && t.recipient_id.as_deref() == Some(id))
            .unwrap()
            .ack
    };
    for (_, id, _) in sent {
        let r = super::test_bfa::utils::transfer_of(&b, id);
        assert_eq!(r.status, TransferStatus::WaitingCounterparty);
        assert_eq!(ack(&b, id, true), None);
        assert_eq!(ack(&a, id, false), None);
    }
    assert!(
        sends
            .iter()
            .all(|t| t.status == TransferStatus::WaitingCounterparty)
    );

    // refresh with no mining: the receiver sees the broadcast on its second refresh
    for receiver in [true, false, true] {
        let (w, on) = if receiver {
            (&mut b, &b_on)
        } else {
            (&mut a, &a_on)
        };
        w.full_sync(on.clone()).await.unwrap();
        w.refresh(on.clone(), None, vec![], false).await.unwrap();
    }
    for (asset_id, id, amount) in sent {
        let r = super::test_bfa::utils::transfer_of(&b, id);
        assert_eq!(r.status, TransferStatus::WaitingConfirmations);
        assert_eq!(r.kind, TransferKind::ReceiveBlind);
        assert_eq!(r.requested_assignment, Some(Assignment::Any));
        assert_eq!(r.assignments, vec![Assignment::Fungible(amount)]);
        assert!(r.change_utxos.is_empty());
        let s = sender_transfers(&a)
            .into_iter()
            .find(|t| t.recipient_id.as_deref() == Some(id.as_str()))
            .unwrap();
        assert_eq!(s.status, TransferStatus::WaitingConfirmations);
        assert_eq!(s.requested_assignment, Some(Assignment::Fungible(amount)));
        assert_eq!(ack(&a, id, false), Some(true));
        assert_eq!(
            b.get_asset_balance(asset_id.to_string()).unwrap(),
            balance(0, amount, 0)
        );
    }
    let assets = b.list_assets(vec![]).unwrap();
    let (nias, cfas) = (assets.nia.unwrap(), assets.cfa.unwrap());
    assert_eq!((nias.len(), cfas.len()), (1, 1));
    assert_eq!(nias[0].asset_id, nia);
    assert_eq!(nias[0].ticker, TICKER);
    assert_eq!(nias[0].name, NAME);
    assert_eq!(cfas[0].asset_id, cfa);
    assert_eq!(cfas[0].name, "NAME2");
    assert_eq!(cfas[0].details.as_deref(), Some(DETAILS));
    assert_eq!(cfas[0].precision, 0);
    assert_eq!(cfas[0].media, None);

    settle_both(&mut a, &a_on, &mut b, &b_on).await;
    for (asset_id, id, amount) in sent {
        assert_eq!(
            super::test_bfa::utils::transfer_of(&b, id).status,
            TransferStatus::Settled
        );
        assert_eq!(
            b.get_asset_balance(asset_id.to_string()).unwrap(),
            balance(amount, amount, amount)
        );
    }
    let sends = sender_transfers(&a);
    assert!(sends.iter().all(|t| t.status == TransferStatus::Settled));
    let unspents = a.list_unspents(None, true, true).await.unwrap();
    assert!(
        unspents
            .iter()
            .any(|u| sends[0].change_utxos.contains(&u.utxo.outpoint))
    );
    assert_eq!(
        a.get_asset_balance(nia).unwrap(),
        balance(AMOUNT - 66, AMOUNT - 66, AMOUNT - 66)
    );
    assert_eq!(
        a.get_asset_balance(cfa).unwrap(),
        balance(AMOUNT * 2 - 33, AMOUNT * 2 - 33, AMOUNT * 2 - 33)
    );
}

// a send of one asset moves the UDA and the CFA on the same UTXO intact
#[wasm_bindgen_test]
async fn extra_cfa_uda_move_intact() {
    let (mut a, a_on) = funded_wallet(uda_cfa_data(), 1).await;
    let (mut b, b_on) = funded_wallet(uda_cfa_data(), 3).await;
    let nia = a
        .issue_asset_nia(s("NIA"), s(NAME), 0, vec![1000])
        .unwrap()
        .asset_id;
    let cfa = a
        .issue_asset_cfa(s(NAME), None, 0, vec![1000], None)
        .unwrap()
        .asset_id;
    let uda = a
        .issue_asset_uda(s(TICKER), s(NAME), None, 0, None, vec![])
        .unwrap()
        .asset_id;
    let start = outpoints_of(&mut a, &nia).await;
    assert_eq!(start.len(), 1);
    assert_eq!(outpoints_of(&mut a, &cfa).await, start);
    assert_eq!(outpoints_of(&mut a, &uda).await, start);
    super::test_bfa::add_utxos(&mut a, &a_on, 2, None).await;

    let txid = send(&mut a, &a_on, &mut b, &b_on, &nia, Assignment::Fungible(1)).await;
    // only the NIA is user-driven, the extra assets go from input to change
    let batch = transfer_by(&a, &txid).batch_transfer_idx;
    let ats: Vec<_> = a
        .database
        .iter_asset_transfers()
        .unwrap()
        .into_iter()
        .filter(|at| at.batch_transfer_idx == batch)
        .collect();
    assert_eq!(ats.len(), 3);
    let colorings = a.database.iter_colorings().unwrap();
    for (asset_id, user_driven, extra) in [
        (&nia, true, None),
        (&cfa, false, Some(Assignment::Fungible(1000))),
        (&uda, false, Some(Assignment::NonFungible)),
    ] {
        let at = ats
            .iter()
            .find(|at| at.asset_id.as_deref() == Some(asset_id.as_str()))
            .unwrap();
        assert_eq!(at.user_driven, user_driven);
        let Some(assignment) = extra else { continue };
        let found: Vec<_> = colorings
            .iter()
            .filter(|c| c.asset_transfer_idx == at.idx)
            .map(|c| (c.r#type, c.assignment.clone()))
            .collect();
        assert_eq!(found.len(), 2);
        for ty in [ColoringType::Input, ColoringType::Change] {
            assert!(found.contains(&(ty, assignment.clone())), "{found:?}");
        }
    }
    settle_both(&mut a, &a_on, &mut b, &b_on).await;
    let moved = outpoints_of(&mut a, &uda).await;
    assert_eq!(moved.len(), 1);
    assert_ne!(moved, start);
    assert_eq!(outpoints_of(&mut a, &cfa).await, moved);
    assert_eq!(
        cfa_change(&mut a, &cfa, &moved).await,
        Assignment::Fungible(1000)
    );
    assert_eq!(a.get_asset_balance(cfa).unwrap(), balance(1000, 1000, 1000));
    assert_eq!(a.get_asset_balance(uda.clone()).unwrap(), balance(1, 1, 1));

    send(&mut a, &a_on, &mut b, &b_on, &uda, Assignment::NonFungible).await;
    settle_both(&mut a, &a_on, &mut b, &b_on).await;
    assert_eq!(b.get_asset_balance(uda).unwrap(), balance(1, 1, 1));
}

/// Send a UDA from `s` to a fresh receiver that already holds the primary media. Make the second
/// proxy media call run `hook`, then refresh the receiver once.
async fn proxy_media_case(
    s: &mut Wallet,
    s_on: &crate::wallet::Online,
    uda: &str,
    hook: &str,
) -> (
    Wallet,
    crate::wallet::Online,
    String,
    crate::wallet::RefreshedTransfer,
) {
    use super::test_bfa::utils::{blind_rcv_enc, clear_rpc_hooks, rpc_hook, run_js, spy_rpc};
    let (mut r, r_on) = funded_wallet(wallet_data(vec![AssetSchema::Uda]), 3).await;
    r.file_details(b"pc-primary", "media").unwrap();
    // a cleartext receive lets the wrong bytes reach the digest check
    let rcv = blind_rcv_enc(
        &mut r,
        &r_on,
        None,
        Assignment::Any,
        default_rcv_expiration(),
        vec![transport_endpoint(PROXY_URL)],
        Some(crate::Encryption::Unsupported),
    )
    .await
    .unwrap();
    let rcpt = crate::wallet::Recipient {
        assignment: Assignment::NonFungible,
        ..recipient(&rcv.recipient_id, 1, None, PROXY_URL)
    };
    super::test_bfa::send_recipients(s, s_on, uda, vec![rcpt]).await;
    spy_rpc();
    clear_rpc_hooks();
    run_js("globalThis.__mediaGets = 0");
    rpc_hook(
        PROXY_URL,
        "media.get",
        &format!(
            "globalThis.__mediaGets += 1; if (globalThis.__mediaGets === 2) {{ {hook} }} return res;"
        ),
    );
    let mut res = r.refresh(r_on.clone(), None, vec![], false).await.unwrap();
    clear_rpc_hooks();
    let refreshed = res.remove(&rcv.batch_transfer_idx).unwrap();
    (r, r_on, rcv.recipient_id, refreshed)
}

// rgb-lib uda_with_media: terms media and token media reach each hop
#[wasm_bindgen_test]
async fn uda_with_terms_media() {
    use crate::database::memory_db::{ActiveValue, DbAssetActMod};
    let _reset = super::test_send::ResetMocks;
    let (mut a, a_on) = funded_wallet(uda_cfa_data(), 3).await;
    let (mut b, b_on) = funded_wallet(uda_cfa_data(), 3).await;
    let (mut c, c_on) = funded_wallet(uda_cfa_data(), 3).await;
    let (terms, _) = a.file_details(PNG, "media").unwrap();
    super::offline::MOCK_ISSUE_MEDIA.set(Some(terms));
    let uda = a
        .issue_asset_uda(s(TICKER), s(NAME), None, 0, Some(TEXT.to_vec()), vec![])
        .unwrap()
        .asset_id;
    let media_idx = a
        .get_or_insert_media(digest(PNG), "image/png".to_string())
        .unwrap();
    let mut asset: DbAssetActMod = a.database.check_asset_exists(uda.clone()).unwrap().into();
    asset.media_idx = ActiveValue::Set(Some(media_idx));
    a.database.update_asset(&mut asset).unwrap();

    hop_with_medias(&mut a, &a_on, &mut b, &b_on, &uda).await;
    hop_with_medias(&mut b, &b_on, &mut c, &c_on, &uda).await;
}

async fn hop_with_medias(
    sw: &mut Wallet,
    so: &crate::wallet::Online,
    rw: &mut Wallet,
    ro: &crate::wallet::Online,
    uda: &str,
) {
    let txid = send(sw, so, rw, ro, uda, Assignment::NonFungible).await;
    rw.refresh(ro.clone(), None, vec![], false).await.unwrap();
    let assets = rw.list_assets(vec![AssetSchema::Uda]).unwrap().uda.unwrap();
    assert_eq!(assets.len(), 1);
    let terms = assets[0].media.as_ref().unwrap();
    assert_eq!(terms.mime, "image/png");
    assert_eq!(rw.media.borrow().get(&terms.digest).unwrap(), PNG);
    let token = assets[0].token.as_ref().unwrap().media.as_ref().unwrap();
    assert_eq!(token.mime, "text/plain");
    assert_eq!(rw.media.borrow().get(&token.digest).unwrap(), TEXT);
    settle_both(sw, so, rw, ro).await;
    assert_eq!(transfer_by(sw, &txid).status, TransferStatus::Settled);
    assert_eq!(transfer_by(rw, &txid).status, TransferStatus::Settled);
}

// rgb-lib save_media_files: a failed proxy receive keeps no media it fetched
#[wasm_bindgen_test]
async fn proxy_media_cleanup() {
    use super::test_bfa::utils::transfer_of;
    let (mut s, s_on) = funded_wallet(wallet_data(vec![AssetSchema::Uda]), 5).await;
    let issue = |s: &Wallet| {
        s.issue_asset_uda(
            "UDA".into(),
            "Unique".into(),
            None,
            0,
            Some(b"pc-primary".to_vec()),
            vec![b"pc-att-1".to_vec(), b"pc-att-2".to_vec()],
        )
        .unwrap()
        .asset_id
    };
    let (u1, u2) = (issue(&s), issue(&s));
    let (p, a1, a2) = (
        digest(b"pc-primary"),
        digest(b"pc-att-1"),
        digest(b"pc-att-2"),
    );
    let check_clean = |r: &Wallet| {
        let media = r.media.borrow();
        assert!(media.contains_key(&p));
        assert!(!media.contains_key(&a1));
        assert!(!media.contains_key(&a2));
        drop(media);
        assert!(
            r.list_assets(vec![AssetSchema::Uda])
                .unwrap()
                .uda
                .unwrap()
                .is_empty()
        );
    };

    // the second media is missing
    let (r, _, rid, refreshed) = proxy_media_case(&mut s, &s_on, &u1, "res.result = null;").await;
    check_clean(&r);
    assert!(!stored_media(&r, &a1).await);
    assert_eq!(refreshed.updated_status, Some(TransferStatus::Failed));
    assert!(refreshed.failure.is_none());
    assert_eq!(transfer_of(&r, &rid).status, TransferStatus::Failed);

    // the second media is wrong
    let (mut r, r_on, rid, refreshed) =
        proxy_media_case(&mut s, &s_on, &u2, "res.result = btoa('wrong');").await;
    check_clean(&r);
    assert!(!stored_media(&r, &a1).await);
    assert_eq!(refreshed.failure, Some(Error::HashMismatch));
    assert!(refreshed.updated_status.is_none());
    assert_eq!(
        transfer_of(&r, &rid).status,
        TransferStatus::WaitingCounterparty
    );
    // a retry with the right media settles
    refresh(&mut r, &r_on).await;
    assert_eq!(
        transfer_of(&r, &rid).status,
        TransferStatus::WaitingConfirmations
    );
    settle_both(&mut s, &s_on, &mut r, &r_on).await;
    assert_eq!(transfer_of(&r, &rid).status, TransferStatus::Settled);
    let uda = r.list_assets(vec![AssetSchema::Uda]).unwrap().uda.unwrap();
    let token = uda[0].token.as_ref().unwrap();
    assert_eq!(token.media.as_ref().unwrap().digest, p);
    assert_eq!(token.attachments.len(), 2);
    assert_eq!(token.attachments[&0].digest, a1);
    assert_eq!(token.attachments[&1].digest, a2);
    let media = r.media.borrow();
    assert_eq!(media[&p], b"pc-primary");
    assert_eq!(media[&a1], b"pc-att-1");
    assert_eq!(media[&a2], b"pc-att-2");
}

// rgb-lib proxy_max_media: `max_media` counts the distinct digests of the token
#[wasm_bindgen_test]
async fn proxy_max_media_counts_digests() {
    use super::test_bfa::utils::{clear_rpc_hooks, rpc_count, rpc_hook, spy_rpc, transfer_of};
    let (mut s, s_on) = funded_wallet(wallet_data(vec![AssetSchema::Uda]), 3).await;
    let (mut r, r_on) = funded_wallet(wallet_data(vec![AssetSchema::Uda]), 3).await;
    // three references to two digests
    let uda = s
        .issue_asset_uda(
            "UDA".into(),
            "Unique".into(),
            None,
            0,
            Some(b"mm-p".to_vec()),
            vec![b"mm-a".to_vec(), b"mm-p".to_vec()],
        )
        .unwrap()
        .asset_id;
    let (p, a) = (digest(b"mm-p"), digest(b"mm-a"));
    let rid = invoice(&mut r, &r_on, Assignment::Any, &[PROXY_URL]).await;
    let rcpt = crate::wallet::Recipient {
        assignment: Assignment::NonFungible,
        ..recipient(&rid, 1, None, PROXY_URL)
    };
    let map = HashMap::from([(uda, vec![rcpt])]);
    spy_rpc();
    // send the same UDA with each limit of the proxy
    let mut send = async |max_media: u8| {
        clear_rpc_hooks();
        let js = format!("res.result.max_media = '{max_media}'; return res;");
        rpc_hook(PROXY_URL, "server.info", &js);
        let (on, map, exp) = (s_on.clone(), map.clone(), default_send_expiration());
        let proxy = Some(transport_endpoint(PROXY_URL));
        let res = s.send(on, map, false, 1, 1, exp, proxy).await;
        let posts = rpc_count("media.post");
        clear_rpc_hooks();
        (res, posts)
    };
    let (res, posts) = send(1).await;
    assert_eq!(res.unwrap_err(), Error::ProxyTooManyMedia);
    assert_eq!(posts, 0);
    // a refused send leaves the UDA spendable
    let (res, posts) = send(2).await;
    res.unwrap();
    assert_eq!(posts, 2);
    settle_both(&mut s, &s_on, &mut r, &r_on).await;
    assert_eq!(rpc_count("media.get"), 2);
    assert_eq!(transfer_of(&r, &rid).status, TransferStatus::Settled);
    let assets = r.list_assets(vec![AssetSchema::Uda]).unwrap().uda.unwrap();
    let token = assets[0].token.as_ref().unwrap();
    assert_eq!(token.media.as_ref().unwrap().digest, p);
    assert_eq!(token.attachments.len(), 2);
    assert_eq!(token.attachments[&0].digest, a);
    assert_eq!(token.attachments[&1].digest, p);
    let media = r.media.borrow();
    assert_eq!(media.len(), 2);
    assert_eq!(media[&p], b"mm-p");
    assert_eq!(media[&a], b"mm-a");
}

// rgb-lib out-of-band media tests: the given bytes match by content, in any order
#[wasm_bindgen_test]
async fn out_of_band_uda_cfa_media() {
    let (mut s, s_on) = funded_wallet(uda_cfa_data(), 4).await;
    let (mut r, r_on) = funded_wallet(uda_cfa_data(), 3).await;
    let issue_uda = |s: &Wallet| {
        s.issue_asset_uda(
            "UDA".into(),
            "Unique".into(),
            None,
            0,
            Some(b"ob-p".to_vec()),
            vec![b"ob-a1".to_vec(), b"ob-a2".to_vec()],
        )
        .unwrap()
        .asset_id
    };
    let (v1, v2) = (issue_uda(&s), issue_uda(&s));
    let c = s
        .issue_asset_cfa("C".into(), None, 0, vec![1000], Some(b"ob-c".to_vec()))
        .unwrap()
        .asset_id;
    let mut sends = vec![];
    for (asset_id, assignment) in [
        (&v1, Assignment::NonFungible),
        (&v2, Assignment::NonFungible),
        (&c, Assignment::Fungible(10)),
    ] {
        let rcv = super::test_bfa::utils::blind_rcv(
            &mut r,
            &r_on,
            None,
            Assignment::Any,
            default_rcv_expiration(),
            vec![],
        )
        .await
        .unwrap();
        let rcpt = crate::wallet::Recipient {
            assignment,
            transport_endpoints: vec![],
            ..recipient(&rcv.recipient_id, 1, None, PROXY_URL)
        };
        let txid = super::test_bfa::send_recipients(&mut s, &s_on, asset_id, vec![rcpt]).await;
        let bytes = s.get_send_consignment(asset_id, &txid).unwrap();
        sends.push((rcv.batch_transfer_idx, bytes));
    }
    let provide = async |r: &mut Wallet, i: usize, media: Vec<&[u8]>| {
        let (idx, bytes) = &sends[i];
        let media = media.into_iter().map(<[u8]>::to_vec).collect();
        let res = r
            .provide_out_of_band_consignment(r_on.clone(), bytes, media)
            .await
            .unwrap();
        res[idx].updated_status
    };

    // a missing attachment fails the receive and keeps no media
    let status = provide(&mut r, 0, vec![b"ob-p", b"ob-a1"]).await;
    assert_eq!(status, Some(TransferStatus::Failed));
    assert!(r.media.borrow().is_empty());
    assert!(
        r.list_assets(vec![AssetSchema::Uda])
            .unwrap()
            .uda
            .unwrap()
            .is_empty()
    );
    let status = provide(&mut r, 1, vec![b"ob-a2", b"junk", b"ob-a1", b"ob-p"]).await;
    assert_eq!(status, Some(TransferStatus::WaitingBroadcast));
    let status = provide(&mut r, 2, vec![b"junk", b"ob-c"]).await;
    assert_eq!(status, Some(TransferStatus::WaitingBroadcast));
    let udas = r.list_assets(vec![AssetSchema::Uda]).unwrap().uda.unwrap();
    assert_eq!(udas.len(), 1);
    assert_eq!(udas[0].asset_id, v2);
    let media = r.media.borrow();
    assert_eq!(media.len(), 4);
    for bytes in [&b"ob-p"[..], b"ob-a1", b"ob-a2", b"ob-c"] {
        assert_eq!(media[&digest(bytes)], bytes);
    }
    drop(media);
    let exported = r.export_contract(c).unwrap();
    assert_eq!(exported.media, vec![b"ob-c".to_vec()]);
}

// rgb-lib consistency_check_fail_media, on durable copies of a CFA wallet
#[wasm_bindgen_test]
async fn go_online_detects_missing_cfa_media() {
    use super::idb_store::{load_snapshot, save_snapshot};
    let (w, _) = funded_wallet(uda_cfa_data(), 2).await;
    w.issue_asset_cfa("C".into(), None, 0, vec![1000], Some(b"go-c".to_vec()))
        .unwrap();
    w.flush().await.unwrap();
    let fp = w.get_keys().master_fingerprint;
    let mut snap = load_snapshot(&w.idb_key()).await.unwrap().unwrap();
    let now = js_sys::Date::now() as u64;
    let open = async |n: u8, snap: &super::idb_store::WalletSnapshot| {
        let dir = format!("/tmp/go-media-{n}-{now}");
        let key = super::offline::idb_key_for(&std::path::PathBuf::from(&dir).join(&fp));
        save_snapshot(&key, snap, None).await.unwrap();
        let mut copy = Wallet::load(&dir, &fp, None).await.unwrap();
        (copy.go_online(go_online_options(false)).await, key)
    };
    let (res, _) = open(1, &snap).await;
    assert!(res.is_ok(), "{res:?}");
    let err = Error::Inconsistency {
        details: s("DB media do not match with the ones stored in media directory"),
    };
    snap.media.remove(&digest(b"go-c"));
    let (res, key) = open(2, &snap).await;
    assert_eq!(res.unwrap_err(), err);
    let snap = load_snapshot(&key).await.unwrap().unwrap();
    let (res, _) = open(3, &snap).await;
    assert_eq!(res.unwrap_err(), err);
}

// rgb-lib send_success with several recipients: the batch completes on the last ACK
#[wasm_bindgen_test]
async fn cfa_batch_completes_on_last_ack() {
    let (mut s, s_on) = funded_wallet(wallet_data(vec![AssetSchema::Cfa]), 3).await;
    let (mut r1, r1_on) = funded_wallet(wallet_data(vec![AssetSchema::Cfa]), 1).await;
    let (mut r2, r2_on) = funded_wallet(wallet_data(vec![AssetSchema::Cfa]), 1).await;
    let c = s
        .issue_asset_cfa("C".into(), None, 0, vec![1000], Some(b"bt-c".to_vec()))
        .unwrap()
        .asset_id;
    let mut rcpts = vec![];
    for (r, r_on) in [(&mut r1, &r1_on), (&mut r2, &r2_on)] {
        let rcv = blind_rcv(
            r,
            r_on,
            None,
            Assignment::Any,
            default_rcv_expiration(),
            vec![transport_endpoint(PROXY_URL)],
        )
        .await
        .unwrap();
        rcpts.push(crate::wallet::Recipient {
            assignment: Assignment::Fungible(10),
            ..recipient(&rcv.recipient_id, 10, None, PROXY_URL)
        });
    }
    let txid = super::test_bfa::send_recipients(&mut s, &s_on, &c, rcpts).await;
    refresh(&mut r1, &r1_on).await;
    refresh(&mut s, &s_on).await;
    assert_eq!(
        transfer_by(&s, &txid).status,
        TransferStatus::WaitingCounterparty
    );
    refresh(&mut r2, &r2_on).await;
    refresh(&mut s, &s_on).await;
    assert_eq!(
        transfer_by(&s, &txid).status,
        TransferStatus::WaitingConfirmations
    );
    settle_both(&mut s, &s_on, &mut r1, &r1_on).await;
    settle_both(&mut s, &s_on, &mut r2, &r2_on).await;
    assert_eq!(s.get_asset_balance(c.clone()).unwrap().settled, 980);
    for r in [&r1, &r2] {
        assert_eq!(r.get_asset_balance(c.clone()).unwrap().settled, 10);
        assert_eq!(r.media.borrow()[&digest(b"bt-c")], b"bt-c");
    }
}
