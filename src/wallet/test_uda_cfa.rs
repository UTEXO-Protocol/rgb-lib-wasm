use amplify::Wrapper;
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use wasm_bindgen_test::*;

use super::offline::LocalAssetData;
use super::test_bfa::utils::{
    PROXY_URL, blind_rcv, default_rcv_expiration, go_online_options, poll_until, recipient,
    refresh, transport_endpoint,
};
use super::test_bfa::{funded_wallet, send, wallet_data};
use super::test_import::{last_operation, media_digests, offline_issuer};
use super::test_send::{begin_map, invoice, issue};
use crate::encryption::sha256_digest;
use crate::wallet::{
    AssetFilter, EmbeddedMedia, Media, Outpoint, ProofOfReserves, SinglesigKeys, Token, TokenLight,
    TransferScope, Wallet,
};
use crate::{
    AssetSchema, Assignment, BitcoinNetwork, Error, SchemaId, TransferKind, TransferStatus,
    WitnessVersion, generate_keys,
};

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

// validate and import the contract into the stock, then write its rows
fn save_contract(w: &Wallet, bytes: &[u8], schema: AssetSchema) -> String {
    use crate::{ConsignmentExt, FileContent};
    use rgbstd::containers::Contract;
    use rgbstd::validation::ValidationConfig;
    let contract = Contract::load(bytes).unwrap();
    let config = ValidationConfig {
        chain_net: w.chain_net(),
        ..Default::default()
    };
    let valid = contract
        .validate(&schema.schema_rules(), &crate::DumbResolver, &config)
        .unwrap();
    let id = valid.contract_id();
    let timestamp = valid.genesis.timestamp;
    let mut runtime = w.rgb_runtime().unwrap();
    runtime
        .import_contract(valid, &crate::DumbResolver)
        .unwrap();
    let (token, media_idx, name, ticker, supply) = match schema {
        AssetSchema::Uda => {
            let data = runtime
                .contract_wrapper::<schemata::UniqueDigitalAsset>(id)
                .unwrap()
                .token_data();
            let token = Token::from_token_data(&data, w.get_media_dir());
            (Some(token), None, "NAME", Some("TICKER".to_string()), 1)
        }
        _ => {
            let terms = runtime
                .contract_wrapper::<schemata::CollectibleFungibleAsset>(id)
                .unwrap()
                .contract_terms();
            let m = Media::from_attachment(&terms.media.unwrap(), w.get_media_dir());
            let idx = w.get_or_insert_media(m.digest, m.mime).unwrap();
            (None, Some(idx), "NAME", None, AMOUNT * 2)
        }
    };
    drop(runtime);
    let data = LocalAssetData {
        name: name.to_string(),
        precision: 0,
        ticker,
        details: None,
        media_idx,
        initial_supply: supply,
        max_supply: None,
        known_circulating_supply: None,
        bridge_location: None,
        reject_list: None,
        linked_from_contract: None,
        token,
    };
    w.add_asset_to_db(id.to_string(), &schema, None, timestamp, data)
        .unwrap();
    id.to_string()
}

#[wasm_bindgen_test]
async fn queries_on_rgb_lib_contracts() {
    let (wd, keys) = wallet_data(vec![AssetSchema::Nia, AssetSchema::Uda, AssetSchema::Cfa]);
    let w = Wallet::new(wd, keys).await.unwrap();
    let uda_id = save_contract(&w, UDA_CONTRACT, AssetSchema::Uda);
    let cfa_id = save_contract(&w, CFA_CONTRACT, AssetSchema::Cfa);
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
    assert_eq!(token.reserves.unwrap().proof, vec![2, 4, 6, 10]);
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
