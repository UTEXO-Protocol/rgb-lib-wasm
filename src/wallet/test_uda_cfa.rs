use std::collections::{HashMap, HashSet};
use wasm_bindgen_test::*;

use super::offline::LocalAssetData;
use super::test_bfa::utils::{PROXY_URL, go_online_options, recipient, refresh};
use super::test_bfa::{funded_wallet, send, wallet_data};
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
